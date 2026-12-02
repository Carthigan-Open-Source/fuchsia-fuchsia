// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Download blob data from Google Cloud Storage (GCS).

use crate::exponential_backoff::default_backoff_strategy;
#[cfg(test)]
use crate::mock_https_client::{HttpsClient, new_https_client};
use crate::token_store::TokenStore;
use anyhow::{Context, Result, anyhow, bail};
use fuchsia_backoff::retry_or_last_error;
#[cfg(not(test))]
use fuchsia_hyper::{HttpsClient, new_https_client};
use http_body_util::BodyExt;
use hyper::header::CONTENT_LENGTH;
use hyper::{Request, Response, StatusCode};
use std::fs::{File, create_dir_all};
use std::io::Write;
use std::path::{Component, Path, PathBuf, is_separator};
use std::sync::Arc;
use url::Url;

pub type Body = crate::token_store::Body;
pub type ResponseBody = crate::token_store::ResponseBody;

/// A snapshot of the progress.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressState<'a> {
    /// Label for this layer of progress, e.g. current URL.
    pub name: &'a str,

    /// The current step of the progress.
    pub at: u64,

    /// The total steps.
    pub of: u64,

    /// The type of `at` and `of`, such as "steps", "files", "bytes".
    pub units: &'a str,
}
/// This types promote self-documenting code.
pub type OverallProgress<'a> = ProgressState<'a>;
pub type DirectoryProgress<'a> = ProgressState<'a>;
pub type FileProgress<'a> = ProgressState<'a>;

/// Allow the user an opportunity to cancel an operation.
#[derive(Debug, PartialEq)]
pub enum ProgressResponse {
    /// Keep going.
    Continue,

    /// The user (or high level code) asks that the operation halt. This isn't
    /// an error in itself. Simply stop (e.g. break from iteration) and return.
    Cancel,
}

pub type ProgressResult<E = anyhow::Error> = std::result::Result<ProgressResponse, E>;

/// Throttle an action to N times per second.
pub struct Throttle {
    prior_update: std::time::Instant,
    interval: std::time::Duration,
}

impl Throttle {
    /// `is_ready()` will return true after each `interval` amount of time.
    pub fn from_duration(interval: std::time::Duration) -> Self {
        let prior_update = std::time::Instant::now();
        let prior_update = prior_update.checked_sub(interval).expect("reasonable interval");
        // A std::time::Instant cannot be created at zero or epoch start, so
        // the interval is deducted twice to create an instant that will trigger
        // on the first call to is_ready().
        // See Rust issue std::time::Instant #40910.
        let prior_update = prior_update.checked_sub(interval).expect("reasonable interval");
        Throttle { prior_update, interval }
    }

    /// Determine whether enough time has elapsed.
    ///
    /// Returns true at most N times per second, where N is the value passed
    /// into `new()`.
    pub fn is_ready(&mut self) -> bool {
        let now = std::time::Instant::now();
        if now.duration_since(self.prior_update) >= self.interval {
            self.prior_update = now;
            return true;
        }
        return false;
    }
}

/// An https client capable of fetching objects from GCS.
#[derive(Clone, Debug)]
pub struct Client {
    /// Base client used for HTTP/S IO.
    https: HttpsClient,
    token_store: Arc<TokenStore>,
}

impl Client {
    /// An https client that uses a `token_store` to authenticate with GCS.
    ///
    /// This is sufficient for downloading public or private data blobs from
    /// GCS. Reuse a client (or clones of a single client) for best results.
    ///
    /// If more than one client is desired (to download in parallel, for
    /// example), clone an existing client. This will cause them to share
    /// access token information. It's preferable to share a single token_store
    /// to share the access token stored therein, to avoid unnecessary network
    /// traffic or repeatedly asking the user for access.
    ///
    /// The shared access token is thread/async safe to encourage cloning for
    /// shared instance. (Cloning the mutex to the token, not the token).
    pub fn initial() -> Result<Self> {
        Ok(Self { https: new_https_client(), token_store: Arc::new(TokenStore::new()?) })
    }

    /// Allow access to public and private (auth-required) GCS data.
    pub fn initial_with_urls(api_base: &str, storage_base: &str) -> Result<Self> {
        Ok(Self {
            https: new_https_client(),
            token_store: Arc::new(TokenStore::new_with_urls(api_base, storage_base)?),
        })
    }

    /// Set the access token for all clients cloned from this client.
    pub async fn set_access_token(&self, access: String) {
        self.token_store.set_access_token(access).await;
    }

    /// Similar to path::exists(), return true if the blob is available.
    pub async fn exists(&self, bucket: &str, prefix: &str) -> Result<bool> {
        self.token_store.exists(&self.https, bucket, prefix).await
    }

    /// Save content of matching objects (blob) from GCS to local location
    /// `output_dir`.
    pub async fn fetch_all<P, F>(
        &self,
        bucket: &str,
        prefix: &str,
        output_dir: P,
        progress: &F,
    ) -> Result<()>
    where
        P: AsRef<Path>,
        F: Fn(DirectoryProgress<'_>, FileProgress<'_>) -> ProgressResult,
    {
        let objects = self
            .token_store
            .list(&self.https, bucket, prefix, /*limit=*/ None)
            .await
            .context("listing with token store")?;
        let output_dir = output_dir.as_ref();
        let downloads: Vec<(String, PathBuf)> = objects
            .into_iter()
            .filter_map(|object| {
                let relative_path = object.strip_prefix(prefix)?;
                let resolved_path = resolve_output_path(output_dir, prefix, relative_path)
                    .with_context(|| {
                        format!("resolving output path for gs://{}/{}", bucket, object)
                    });
                Some(resolved_path.map(|output_path| (object, output_path)))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut count = 0;
        let total = downloads.len() as u64;
        for (object, output_path) in downloads {
            let start = std::time::Instant::now();
            if let Some(parent) = output_path.parent() {
                create_dir_all(&parent)
                    .with_context(|| format!("creating dir all for {:?}", parent))?;
            }
            let url = format!("gs://{}/", bucket);
            count += 1;
            let dir_progress = ProgressState { name: &url, at: count, of: total, units: "files" };
            self.fetch_with_progress(bucket, &object, &output_path, &|fetch_progress| {
                assert!(
                    fetch_progress.at <= fetch_progress.of,
                    "At {} of {}",
                    fetch_progress.at,
                    fetch_progress.of
                );
                progress(dir_progress.clone(), fetch_progress)
            })
            .await
            .context("write object")?;
            use std::io::{Seek, SeekFrom};
            let mut file = File::open(&output_path).context("open file")?;
            let file_size = file.seek(SeekFrom::End(0)).context("getting file size")?;
            log::debug!(
                "Wrote gs://{}/{} to {:?}, {} bytes in {} seconds.",
                bucket,
                object,
                output_path,
                file_size,
                start.elapsed().as_secs_f32()
            );
        }
        Ok(())
    }

    /// Save content of a stored object (blob) from GCS at location `output`,
    /// retrying in the case of common transient errors
    /// (eg: "connection reset by peer").
    ///
    /// Wraps call to `self.write` which wraps `self.stream()`.
    ///
    /// See https://cloud.google.com/storage/docs/retry-strategy.
    pub async fn fetch_with_progress<P, F>(
        &self,
        bucket: &str,
        object: &str,
        output: P,
        progress: &F,
    ) -> ProgressResult
    where
        P: AsRef<Path>,
        F: Fn(ProgressState<'_>) -> ProgressResult,
    {
        retry_or_last_error(default_backoff_strategy(), || async {
            let mut file = File::create(output.as_ref()).context("create file")?;
            self.write(bucket, object, &mut file, progress).await.context("write")
        })
        .await
        .context("write with retries")
    }

    /// As `fetch_with_progress()` without a progress callback.
    pub async fn fetch_without_progress<P>(
        &self,
        bucket: &str,
        object: &str,
        output: P,
    ) -> Result<()>
    where
        P: AsRef<Path>,
    {
        self.fetch_with_progress(bucket, object, output, &|_| Ok(ProgressResponse::Continue))
            .await?;
        Ok(())
    }

    /// Reads content of a stored object (blob) from GCS.
    pub async fn stream(&self, bucket: &str, object: &str) -> Result<Response<ResponseBody>> {
        self.token_store.download(&self.https, bucket, object).await
    }

    /// Write content of a stored object (blob) from GCS to writer.
    ///
    /// Callers are expected to handle transient network errors and retry the
    /// function call accordingly (eg: "connection reset by peer").
    ///
    /// Wraps call to `self.stream`.
    pub async fn write<W, F>(
        &self,
        bucket: &str,
        object: &str,
        writer: &mut W,
        progress: &F,
    ) -> ProgressResult
    where
        W: Write + Sync,
        F: Fn(FileProgress<'_>) -> ProgressResult,
    {
        let mut res = self
            .stream(bucket, object)
            .await
            .with_context(|| format!("gcs streaming from {:?} {:?}", bucket, object))?;
        if res.status() == StatusCode::OK {
            let mut at: u64 = 0;
            let mut of = if let Some(content_len) = res.headers().get(CONTENT_LENGTH) {
                content_len.to_str()?.parse::<u64>().context("parsing content length as u64")?
            } else if let Some(stored_len) = res.headers().get("x-goog-stored-content-length") {
                // The size of gzipped files is a guess.
                stored_len
                    .to_str()
                    .context("getting x-goog content length as str")?
                    .parse::<u64>()
                    .context("parsing x-goog content length as u64")?
                    * 3
            } else {
                0
            };
            // Throttle the progress UI updates to avoid burning CPU on changes
            // the user will have trouble seeing anyway. Without throttling,
            // around 20% of the execution time can be spent updating the
            // progress UI. The throttle makes the overhead negligible.
            let mut throttle = Throttle::from_duration(std::time::Duration::from_millis(500));
            while let Some(next) = res.frame().await {
                let frame = next.context("next frame")?;
                if let Ok(chunk) = frame.into_data() {
                    writer.write_all(&chunk).context("write chunk")?;
                    at += chunk.len() as u64;
                }
                if at > of {
                    of = at;
                }
                if throttle.is_ready() {
                    match progress(ProgressState { name: object, at, of, units: "bytes" })
                        .context("rendering progress")?
                    {
                        ProgressResponse::Cancel => return Ok(ProgressResponse::Cancel),
                        _ => (),
                    }
                }
            }
            return Ok(ProgressResponse::Continue);
        }
        bail!("Failed to fetch file, result status: {:?}", res.status());
    }

    /// List objects in `bucket` with matching `prefix`.
    pub async fn list(&self, bucket: &str, prefix: &str) -> Result<Vec<String>> {
        self.token_store.list(&self.https, bucket, prefix, /*limit=*/ None).await
    }

    /// Upload objects to `bucket` with `prefix`.
    pub async fn upload(
        &self,
        bucket: &str,
        object_name: &str,
        file_path: &PathBuf,
    ) -> Result<Url> {
        self.token_store.upload(&self.https, bucket, object_name, file_path).await
    }

    pub async fn send_request(&self, req: Request<Body>) -> Result<Response<ResponseBody>> {
        self.token_store.send_request(&self.https, req).await
    }
}

/// Resolve an object's `relative_path` (after stripping `prefix`) inside
/// `output_dir`, rejecting absolute paths, drive prefixes, trailing
/// separators, and `.` / `..` segments so writes stay contained within
/// `output_dir`.
fn resolve_output_path(output_dir: &Path, prefix: &str, relative_path: &str) -> Result<PathBuf> {
    if relative_path.is_empty() {
        // When `relative_path` is empty, `prefix` names a single file object
        // rather than a directory ending in a separator.
        let file_name = prefix
            .rsplit(is_separator)
            .next()
            .filter(|name| {
                !name.is_empty()
                    && Path::new(name).components().all(|c| matches!(c, Component::Normal(_)))
            })
            .ok_or_else(|| anyhow!("GCS prefix {:?} has no file name", prefix))?;
        return Ok(output_dir.join(file_name));
    }

    let raw_relative = relative_path;
    // Strip the single '/' separator left when `prefix` is a directory name
    // without a trailing separator (e.g. prefix = "dir", object = "dir/file.txt").
    // Leave extra leading slashes intact so the component check rejects them.
    let relative_path = if !prefix.is_empty() && !prefix.ends_with(is_separator) {
        relative_path.strip_prefix('/').unwrap_or(relative_path)
    } else {
        relative_path
    };

    // Path::components() drops non-leading "." (e.g. "a/." or "a/./b") and trailing
    // separators (e.g. directory placeholders like "sub/"), so check both explicitly.
    if relative_path.is_empty()
        || relative_path.ends_with(is_separator)
        || relative_path.split(is_separator).any(|seg| seg == ".")
        || !Path::new(relative_path).components().all(|c| matches!(c, Component::Normal(_)))
    {
        bail!("Unsafe GCS object relative path: {:?}", raw_relative);
    }

    Ok(output_dir.join(relative_path))
}

#[cfg(test)]
mod test {
    use super::*;
    use hyper::Method;
    use std::fs::read_to_string;

    #[fuchsia_async::run_singlethreaded(test)]
    async fn test_client_factory_no_auth() {
        let mut client = Client::initial().expect("creating client");
        let req = Request::builder()
            .method(Method::GET)
            .uri("https://storage.googleapis.com/for_testing_does_not_exist/face_test_object")
            .body(Body::default())
            .expect("Request::builder");
        let res404 = http::Response::builder()
            .status(http::StatusCode::NOT_FOUND)
            .body(Body::from("Not Found"));
        client.https.expect(req, res404);
        let res = client
            .stream("for_testing_does_not_exist", "face_test_object")
            .await
            .expect_err("stream should fail");
        assert!(format!("{:?}", res).contains("404"));
    }

    #[fuchsia_async::run_singlethreaded(test)]
    async fn test_client_clone() {
        let client_a = Client::initial().expect("creating client");
        client_a.set_access_token("fake_token".to_string()).await;
        let client_b = client_a.clone();
        let client_c = Client::initial().expect("creating client");
        assert_eq!("fake_token", *client_a.token_store.access_token.lock().await);
        assert_eq!("fake_token", *client_b.token_store.access_token.lock().await);
        assert_eq!("", *client_c.token_store.access_token.lock().await);
    }

    /// This test relies on a local file which is not present on test bots, so
    /// it is marked "ignore".
    /// This can be run with `fx test gcs_lib_test -- --ignored`.
    #[ignore]
    #[fuchsia_async::run_singlethreaded(test)]
    async fn test_client_with_auth() {
        let client = Client::initial().expect("creating client");

        // Try downloading something that doesn't exist.
        let res =
            client.stream("for_testing_does_not_exist", "fake_test_object").await.expect("stream");
        assert_eq!(res.status(), 404);

        // Fetch something that does exist.
        let out_dir = tempfile::tempdir().unwrap();
        let out_file = out_dir.path().join("downloaded");
        client
            .fetch_without_progress("fuchsia", "development/LATEST_LINUX", &out_file)
            .await
            .expect("fetch");
        assert!(out_file.exists());
        let fetched = read_to_string(out_file).expect("read out_file");
        assert!(!fetched.is_empty());

        // Write the same data.
        let mut written = Vec::new();
        client
            .write("fuchsia", "development/LATEST_LINUX", &mut written, &|_| {
                Ok(ProgressResponse::Continue)
            })
            .await
            .expect("write");
        // The data is expected to be small (less than a KiB). For a non-test
        // keeping the whole file in memory may be impractical.
        let written = String::from_utf8(written).expect("streamed string");
        assert!(!written.is_empty());

        // Compare the fetched and written data.
        assert_eq!(fetched, written);

        // Stream the same data.
        let res = client.stream("fuchsia", "development/LATEST_LINUX").await.expect("stream");
        assert_eq!(res.status(), 200);
        // The data is expected to be small (less than a KiB). For a non-test
        // keeping the whole file in memory may be impractical.
        let streamed_bytes = res.into_body().collect().await.expect("streamed bytes").to_bytes();
        let streamed = String::from_utf8(streamed_bytes.to_vec()).expect("streamed string");

        // Compare the fetched and streamed data.
        assert_eq!(fetched, streamed);
    }

    #[test]
    fn test_resolve_output_path_valid() {
        let out = Path::new("/tmp/out");
        assert_eq!(resolve_output_path(out, "dir", "/file.txt").unwrap(), out.join("file.txt"));
        assert_eq!(resolve_output_path(out, "dir/", "file.txt").unwrap(), out.join("file.txt"));
        assert_eq!(resolve_output_path(out, "", "sub/file.txt").unwrap(), out.join("sub/file.txt"));
        assert_eq!(resolve_output_path(out, "dir/file.txt", "").unwrap(), out.join("file.txt"));
    }

    #[test]
    fn test_resolve_output_path_rejects_unsafe() {
        let out = Path::new("/tmp/out");
        let invalid_cases = [
            ("dir", "//etc/passwd"),
            ("dir/", "/etc/passwd"),
            ("dir/", "//etc/passwd"),
            ("", "/etc/passwd"),
            ("", "//etc/passwd"),
            ("dir", "/"),
            ("dir", "//"),
            ("dir", "/sub/"),
            ("dir/", "sub/"),
            ("dir/", ""),
            ("dir", "/."),
            ("dir", "/a/."),
            ("dir", "/a/./b"),
            ("dir", "/../escape"),
            ("dir", "/a/../../escape"),
            ("", ""),
            (".", ""),
            ("..", ""),
            ("dir/.", ""),
            ("dir/..", ""),
            ("/", ""),
        ];
        for (prefix, relative_path) in invalid_cases {
            assert!(
                resolve_output_path(out, prefix, relative_path).is_err(),
                "expected error for prefix={prefix:?}, relative_path={relative_path:?}"
            );
        }

        #[cfg(target_os = "windows")]
        for (prefix, relative_path) in [
            ("dir", r"\evil.txt"),
            ("dir", r"/C:evil.txt"),
            ("dir", r"/C:\evil.txt"),
            ("dir", r"/..\evil.txt"),
            ("dir", r"/a\."),
            ("dir/C:evil.txt", ""),
            ("dir/C:", ""),
        ] {
            assert!(
                resolve_output_path(out, prefix, relative_path).is_err(),
                "expected Windows error for prefix={prefix:?}, relative_path={relative_path:?}"
            );
        }
    }

    fn expect_list(client: &mut Client, bucket: &str, prefix: &str, objects: &[&str]) {
        let query_prefix = prefix.strip_prefix('/').unwrap_or(prefix);
        let list_url = Url::parse_with_params(
            &format!("https://www.googleapis.com/storage/v1/b/{bucket}/o"),
            &[
                ("prefix", query_prefix),
                ("prettyPrint", "false"),
                ("fields", "nextPageToken,items/name"),
            ],
        )
        .expect("list url");
        let list_req = Request::builder()
            .method(Method::GET)
            .uri(list_url.to_string())
            .body(Body::default())
            .expect("list req");
        let body = serde_json::json!({
            "items": objects.iter().map(|name| serde_json::json!({ "name": name })).collect::<Vec<_>>()
        })
        .to_string();
        let list_res = http::Response::builder().status(StatusCode::OK).body(Body::from(body));
        client.https.expect(list_req, list_res);
    }

    fn expect_download(client: &mut Client, bucket: &str, object: &str, payload: &str) {
        let mut download_url = Url::parse("https://storage.googleapis.com").expect("storage base");
        {
            let object = object.strip_prefix('/').unwrap_or(object);
            let mut segments = download_url.path_segments_mut().expect("path segments");
            segments.pop_if_empty().push(bucket).extend(object.split('/'));
        }
        let req = Request::builder()
            .method(Method::GET)
            .uri(download_url.to_string())
            .body(Body::default())
            .expect("download req");
        let res =
            http::Response::builder().status(StatusCode::OK).body(Body::from(payload.to_string()));
        client.https.expect(req, res);
    }

    #[test]
    fn test_fetch_all_happy_path() {
        fuchsia_async::TestExecutor::new().run_singlethreaded(async {
            let mut client = Client::initial().expect("creating client");
            expect_list(&mut client, "bkt", "dir", &["dir/sub/ok.txt"]);
            expect_download(&mut client, "bkt", "dir/sub/ok.txt", "hello");

            let out_dir = tempfile::tempdir().expect("out_dir");
            client
                .fetch_all("bkt", "dir", out_dir.path(), &|_, _| Ok(ProgressResponse::Continue))
                .await
                .expect("fetch_all should succeed");

            let downloaded = out_dir.path().join("sub/ok.txt");
            assert_eq!(read_to_string(downloaded).expect("read"), "hello");
        });
    }

    #[test]
    fn test_fetch_all_rejects_absolute_path_escape() {
        fuchsia_async::TestExecutor::new().run_singlethreaded(async {
            let outside_dir = tempfile::tempdir().expect("outside_dir");
            let outside_target = outside_dir.path().join("pwned");
            let double_slash_with_prefix = format!("dir/{}/pwned", outside_dir.path().display());
            let double_slash_empty_prefix = format!("/{}/pwned", outside_dir.path().display());
            let single_slash_empty_prefix = format!("{}/pwned", outside_dir.path().display());

            for (prefix, malicious_object) in [
                ("dir", double_slash_with_prefix.as_str()),
                ("", double_slash_empty_prefix.as_str()),
                ("", single_slash_empty_prefix.as_str()),
            ] {
                let mut client = Client::initial().expect("creating client");
                expect_list(&mut client, "bkt", prefix, &[malicious_object]);
                let out_dir = tempfile::tempdir().expect("out_dir");
                let err = client
                    .fetch_all("bkt", prefix, out_dir.path(), &|_, _| {
                        Ok(ProgressResponse::Continue)
                    })
                    .await
                    .expect_err("fetch_all must reject absolute path");
                assert!(
                    format!("{err:?}").contains("Unsafe GCS object relative path"),
                    "unexpected error for prefix={prefix:?}, object={malicious_object:?}: {err:?}"
                );
                assert!(
                    !outside_target.exists(),
                    "must not write outside output_dir for {malicious_object:?}"
                );
            }
        });
    }

    #[test]
    fn test_fetch_all_rejects_mixed_listing_before_writes() {
        fuchsia_async::TestExecutor::new().run_singlethreaded(async {
            let mut client = Client::initial().expect("creating client");
            expect_list(&mut client, "bkt", "dir", &["dir/sub/good.txt", "dir//../escape"]);

            let out_dir = tempfile::tempdir().expect("out_dir");
            let err = client
                .fetch_all("bkt", "dir", out_dir.path(), &|_, _| Ok(ProgressResponse::Continue))
                .await
                .expect_err("fetch_all must reject mixed unsafe listing");
            assert!(format!("{err:?}").contains("Unsafe GCS object relative path"));
            assert!(!out_dir.path().join("sub").exists());
        });
    }
}
