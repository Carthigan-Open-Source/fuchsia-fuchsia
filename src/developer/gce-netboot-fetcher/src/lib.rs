// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(target_os = "fuchsia")]
pub mod fuchsia_ops;
pub mod http;
pub mod metadata;
pub mod paver;

use crate::http::{
    ArtifactStorage, DEFAULT_METADATA_ADDR, HttpError, RetryPolicy, StreamConnector,
    download_verified_artifact, fetch_metadata_json,
};
use crate::metadata::{
    BootManifest, BootMode, MetadataError, parse_and_validate_manifest,
    validate_android_sparse_header,
};
use crate::paver::{PaverError, PaverOps, RebootOps, check_abr_loop_guard};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use thiserror::Error;

pub trait LogSink: Send + Sync {
    fn info(&self, msg: &str);
    fn error(&self, msg: &str);
}

/// Scrubs control characters and any accidental shell prompt (`"$ "`) before writing serial logs.
pub fn sanitize_log_line(raw: &str) -> String {
    let mut cleaned: String = raw.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    while cleaned.contains("$ ") {
        cleaned = cleaned.replace("$ ", "$_");
    }
    cleaned
}

#[derive(Debug, Default, Clone)]
pub struct SyslogSink;

impl LogSink for SyslogSink {
    fn info(&self, msg: &str) {
        log::info!("{}", sanitize_log_line(msg));
    }

    fn error(&self, msg: &str) {
        log::error!("{}", sanitize_log_line(msg));
    }
}

#[derive(Debug, Default, Clone)]
pub struct MemoryLogSink {
    lines: Arc<Mutex<Vec<String>>>,
}

impl MemoryLogSink {
    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().expect("log lock").clone()
    }

    pub fn joined(&self) -> String {
        self.lines().join("\n")
    }
}

impl LogSink for MemoryLogSink {
    fn info(&self, msg: &str) {
        self.lines.lock().expect("log lock").push(sanitize_log_line(msg));
    }

    fn error(&self, msg: &str) {
        self.lines.lock().expect("log lock").push(sanitize_log_line(msg));
    }
}

pub trait BlockingRunner: Send + Sync {
    fn run_blocking<F, R>(&self, f: F) -> impl Future<Output = R> + Send
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DirectBlockingRunner;

impl BlockingRunner for DirectBlockingRunner {
    async fn run_blocking<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        f()
    }
}

#[derive(Debug, Clone)]
pub struct FetcherConfig {
    pub metadata_addr: SocketAddr,
    pub retry: RetryPolicy,
}

impl Default for FetcherConfig {
    fn default() -> Self {
        Self { metadata_addr: DEFAULT_METADATA_ADDR, retry: RetryPolicy::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootOutcome {
    pub boot_nonce: String,
    pub mode: BootMode,
}

#[derive(Debug, Error)]
pub enum FetcherError {
    #[error(transparent)]
    Metadata(#[from] MetadataError),

    #[error(transparent)]
    Http(#[from] HttpError),

    #[error(transparent)]
    Paver(#[from] PaverError),
}

pub fn format_error_line(err: &FetcherError) -> String {
    sanitize_log_line(&format!("[gce-netboot] ERROR: {err}"))
}

pub async fn run_netboot<C, S, R, P, W, L>(
    config: &FetcherConfig,
    connector: &C,
    storage: &S,
    runner: &R,
    paver: &P,
    power: &W,
    log: &L,
) -> Result<BootOutcome, FetcherError>
where
    C: StreamConnector + Clone + 'static,
    S: ArtifactStorage + Clone + 'static,
    R: BlockingRunner,
    P: PaverOps<S::Buffer>,
    W: RebootOps,
    L: LogSink + Clone + 'static,
{
    match run_netboot_inner(config, connector, storage, runner, paver, power, log).await {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            log.error(&format_error_line(&err));
            Err(err)
        }
    }
}

async fn run_netboot_inner<C, S, R, P, W, L>(
    config: &FetcherConfig,
    connector: &C,
    storage: &S,
    runner: &R,
    paver: &P,
    power: &W,
    log: &L,
) -> Result<BootOutcome, FetcherError>
where
    C: StreamConnector + Clone + 'static,
    S: ArtifactStorage + Clone + 'static,
    R: BlockingRunner,
    P: PaverOps<S::Buffer>,
    W: RebootOps,
    L: LogSink + Clone + 'static,
{
    log.info("[gce-netboot] starting Stage-1 GCE netboot fetcher");

    // 1. Check ABR loop guard BEFORE touching network or Slot A.
    check_abr_loop_guard(paver, log).await?;

    // 2. Fetch and strictly parse fuchsia-boot v1 metadata from GCE metadata server.
    let metadata_json = {
        let connector = connector.clone();
        let metadata_addr = config.metadata_addr;
        let retry = config.retry.clone();
        let log = log.clone();
        runner
            .run_blocking(move || fetch_metadata_json(&connector, metadata_addr, &retry, &log))
            .await?
    };

    let manifest: BootManifest = parse_and_validate_manifest(&metadata_json)?;
    log.info(&format!(
        "[gce-netboot] manifest validated: version={}, mode={}, boot_nonce={}, zbi={} ({} bytes)",
        manifest.version, manifest.mode, manifest.boot_nonce, manifest.zbi.url, manifest.zbi.size
    ));

    // 3. Download and cryptographically verify ALL artifacts BEFORE mutating any disk partition.
    let zbi = {
        let connector = connector.clone();
        let storage = storage.clone();
        let spec = manifest.zbi.clone();
        let retry = config.retry.clone();
        let log = log.clone();
        log.info(&format!("[gce-netboot] fetching zbi ({} bytes) from {}", spec.size, spec.url));
        runner
            .run_blocking(move || {
                download_verified_artifact(&connector, &storage, &spec, "zbi", &retry, &log)
            })
            .await?
    };

    let vbmeta = match manifest.vbmeta {
        Some(ref vb_spec) => {
            let connector = connector.clone();
            let storage = storage.clone();
            let spec = vb_spec.clone();
            let retry = config.retry.clone();
            let log = log.clone();
            log.info(&format!(
                "[gce-netboot] fetching vbmeta ({} bytes) from {}",
                spec.size, spec.url
            ));
            Some(
                runner
                    .run_blocking(move || {
                        download_verified_artifact(
                            &connector, &storage, &spec, "vbmeta", &retry, &log,
                        )
                    })
                    .await?,
            )
        }
        None => None,
    };

    let fvm_sparse = match manifest.storage {
        Some(ref st_spec) => {
            let connector = connector.clone();
            let storage = storage.clone();
            let spec = st_spec.artifact.clone();
            let retry = config.retry.clone();
            let log = log.clone();
            log.info(&format!(
                "[gce-netboot] fetching storage ({}/{}, {} bytes) from {}",
                st_spec.partition, st_spec.format, spec.size, spec.url
            ));
            let art = runner
                .run_blocking(move || {
                    download_verified_artifact(&connector, &storage, &spec, "storage", &retry, &log)
                })
                .await?;
            validate_android_sparse_header(&art.header_prefix[..art.header_prefix_len])?;
            Some(art)
        }
        None => None,
    };

    // 4. Write all verified payloads into Slot A and (if present) FVM, then flush DataSink BEFORE SetConfigurationActive.
    log.info("[gce-netboot] writing Slot A ZBI");
    paver.write_zbi_a(zbi.buffer).await?;

    if let Some(vb) = vbmeta {
        log.info("[gce-netboot] writing Slot A vbmeta");
        paver.write_vbmeta_a(vb.buffer).await?;
    }

    if let Some(st) = fvm_sparse {
        log.info("[gce-netboot] writing sparse FVM volume");
        paver.write_sparse_fvm(st.buffer).await?;
    }

    paver.flush_data_sink().await?;

    // 5. Commit Slot A active and flush BootManager before handoff & reboot.
    log.info("[gce-netboot] setting Slot A active");
    paver.set_slot_a_active().await?;
    paver.flush_boot_manager().await?;

    // 6. Emit serial handoff sentinel immediately prior to reboot.
    log.info(&format!("[gce-netboot] HANDOFF {}", manifest.boot_nonce));
    power.reboot_zbi_swap().await?;

    Ok(BootOutcome { boot_nonce: manifest.boot_nonce, mode: manifest.mode })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::VecStorage;
    use crate::http::test_support::{CountingRejectConnector, spawn_scripted_http};
    use crate::metadata::{
        ANDROID_SPARSE_MAGIC, ArtifactSpec, MAX_VBMETA_BYTES, MAX_ZBI_BYTES, encode_lower_hex,
        parse_rfc1918_http_url, redact_url_str,
    };
    use crate::paver::{AbrConfig, AbrSlotState, AbrSlotStatus, AbrUnbootableReason};
    use sha2::{Digest, Sha256};
    use std::future::Future;
    use std::io::Write;
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    use std::thread;
    use std::time::Duration;

    fn block_on<F: Future>(fut: F) -> F::Output {
        fn raw_clone(_: *const ()) -> RawWaker {
            noop_raw_waker()
        }
        fn raw_noop(_: *const ()) {}
        static VTABLE: RawWakerVTable =
            RawWakerVTable::new(raw_clone, raw_noop, raw_noop, raw_noop);
        fn noop_raw_waker() -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        // SAFETY: VTABLE functions are stateless no-ops returning static zero-sized handles.
        let waker = unsafe { Waker::from_raw(noop_raw_waker()) };
        let mut cx = Context::from_waker(&waker);
        let mut pinned = std::pin::pin!(fut);
        loop {
            match Pin::as_mut(&mut pinned).poll(&mut cx) {
                Poll::Ready(val) => return val,
                Poll::Pending => thread::yield_now(),
            }
        }
    }

    fn sha256_hex(data: &[u8]) -> String {
        let digest: [u8; 32] = Sha256::digest(data).into();
        encode_lower_hex(&digest)
    }

    fn fast_retry(max_attempts: u32) -> RetryPolicy {
        RetryPolicy {
            max_attempts,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(2),
            connect_timeout: Duration::from_secs(2),
            io_timeout: Duration::from_secs(2),
        }
    }

    #[derive(Default)]
    struct MockPaverState {
        current_config: Option<AbrConfig>,
        last_set_active: Option<AbrConfig>,
        slot_a_state: Option<AbrSlotState>,
        events: Vec<String>,
        zbi: Option<Vec<u8>>,
        vbmeta: Option<Vec<u8>>,
        sparse_fvm: Option<Vec<u8>>,
        reboot_fail: bool,
    }

    impl MockPaverState {
        fn fresh(last_set_active: Option<AbrConfig>) -> Self {
            Self {
                current_config: Some(AbrConfig::Recovery),
                last_set_active,
                slot_a_state: Some(AbrSlotState {
                    status: AbrSlotStatus::Unbootable,
                    unbootable_reason: Some(AbrUnbootableReason::None),
                    boot_attempts: 0,
                }),
                ..Default::default()
            }
        }
    }

    #[derive(Clone)]
    struct MockPaver {
        state: Arc<Mutex<MockPaverState>>,
    }

    impl MockPaver {
        fn new(initial: MockPaverState) -> Self {
            Self { state: Arc::new(Mutex::new(initial)) }
        }
    }

    impl PaverOps<Vec<u8>> for MockPaver {
        async fn query_current_configuration(&self) -> Result<AbrConfig, PaverError> {
            self.state.lock().unwrap().current_config.ok_or_else(|| PaverError::Backend {
                op: "QueryCurrentConfiguration",
                detail: "NOT_SUPPORTED".to_owned(),
            })
        }

        async fn query_last_set_active(&self) -> Result<Option<AbrConfig>, PaverError> {
            Ok(self.state.lock().unwrap().last_set_active)
        }

        async fn query_slot_a_state(&self) -> Result<AbrSlotState, PaverError> {
            self.state.lock().unwrap().slot_a_state.ok_or_else(|| PaverError::Backend {
                op: "QueryConfigurationStatusAndBootAttempts",
                detail: "NOT_SUPPORTED".to_owned(),
            })
        }

        async fn write_zbi_a(&self, buffer: Vec<u8>) -> Result<(), PaverError> {
            let mut st = self.state.lock().unwrap();
            st.events.push("write_zbi_a".to_owned());
            st.zbi = Some(buffer);
            Ok(())
        }

        async fn write_vbmeta_a(&self, buffer: Vec<u8>) -> Result<(), PaverError> {
            let mut st = self.state.lock().unwrap();
            st.events.push("write_vbmeta_a".to_owned());
            st.vbmeta = Some(buffer);
            Ok(())
        }

        async fn write_sparse_fvm(&self, buffer: Vec<u8>) -> Result<(), PaverError> {
            let mut st = self.state.lock().unwrap();
            st.events.push("write_sparse_fvm".to_owned());
            st.sparse_fvm = Some(buffer);
            Ok(())
        }

        async fn flush_data_sink(&self) -> Result<(), PaverError> {
            self.state.lock().unwrap().events.push("flush_data_sink".to_owned());
            Ok(())
        }

        async fn set_slot_a_active(&self) -> Result<(), PaverError> {
            let mut st = self.state.lock().unwrap();
            st.events.push("set_slot_a_active".to_owned());
            st.last_set_active = Some(AbrConfig::A);
            Ok(())
        }

        async fn flush_boot_manager(&self) -> Result<(), PaverError> {
            self.state.lock().unwrap().events.push("flush_boot_manager".to_owned());
            Ok(())
        }
    }

    impl RebootOps for MockPaver {
        async fn reboot_zbi_swap(&self) -> Result<(), PaverError> {
            let mut st = self.state.lock().unwrap();
            if st.reboot_fail {
                return Err(PaverError::Backend {
                    op: "Admin.Shutdown",
                    detail: "INTERNAL".to_owned(),
                });
            }
            st.events.push("reboot".to_owned());
            Ok(())
        }
    }

    #[test]
    fn test_ssrf_url_validation() {
        // Valid RFC1918 ranges
        assert!(parse_rfc1918_http_url("http://10.0.0.1:8080/tok/zbi", "zbi").is_ok());
        assert!(parse_rfc1918_http_url("http://172.16.0.1:80/tok/zbi", "zbi").is_ok());
        assert!(parse_rfc1918_http_url("http://172.31.255.254:1/a", "zbi").is_ok());
        assert!(parse_rfc1918_http_url("http://192.168.1.50:9000/tok/zbi?v=1", "zbi").is_ok());

        // Invalid / SSRF targets
        for bad in [
            "http://169.254.169.254:80/computeMetadata/v1/",
            "http://169.254.0.1:8080/tok/zbi",
            "http://127.0.0.1:8080/tok/zbi",
            "http://127.1.2.3:8080/tok/zbi",
            "http://0.0.0.0:8080/tok/zbi",
            "http://100.64.0.1:8080/tok/zbi",
            "http://172.15.255.254:8080/tok/zbi",
            "http://172.32.0.1:8080/tok/zbi",
            "http://192.167.1.1:8080/tok/zbi",
            "http://8.8.8.8:80/tok/zbi",
            "https://10.0.0.1:8080/tok/zbi",
            "HTTP://10.0.0.1:8080/tok/zbi",
            "http://metadata.google.internal:80/tok/zbi",
            "http://[::1]:8080/tok/zbi",
            "http://user:pass@10.0.0.1:8080/tok/zbi",
            "http://10.0.0.1/tok/zbi",   // missing explicit port
            "http://10.0.0.1:0/tok/zbi", // port 0
            "http://10.0.0.1:8080/",     // empty path
            "http://10.0.0.1:8080/?x=1", // query-only empty path
            "http://10.0.0.1:8080/tok#frag",
        ] {
            let err = parse_rfc1918_http_url(bad, "zbi").expect_err(bad);
            assert!(
                !err.to_string().contains("pass") && !err.to_string().contains("tok"),
                "URL error must never leak raw URL token/credentials: {err}"
            );
        }
    }

    #[test]
    fn test_manifest_schema_validation_and_limits() {
        let valid_hash = "0".repeat(64);
        let base = |mode: &str, size: u64, storage: &str, extra: &str| {
            format!(
                r#"{{
                    "version": 1,
                    "mode": "{mode}",
                    "zbi": {{"url": "http://10.1.2.3:8080/sec/zbi", "sha256": "{valid_hash}", "size": {size}}},
                    {storage}
                    {extra}
                    "boot_nonce": "a1b2c3d4e5f60718"
                }}"#
            )
        };

        // Valid bringup without vbmeta or storage
        let m = parse_and_validate_manifest(&base("bringup", 1024, "", "")).unwrap();
        assert_eq!(m.mode, BootMode::Bringup);
        assert!(m.storage.is_none());

        // Missing storage in core mode rejected
        let err = parse_and_validate_manifest(&base("core", 1024, "", "")).unwrap_err();
        assert!(matches!(err, MetadataError::MissingStorageForCore));

        // Wrong storage partition/format rejected
        let bad_part = format!(
            r#""storage": {{"partition": "system", "format": "android_sparse", "url": "http://10.1.2.3:8080/sec/fvm", "sha256": "{valid_hash}", "size": 100}},"#
        );
        assert!(matches!(
            parse_and_validate_manifest(&base("core", 1024, &bad_part, "")).unwrap_err(),
            MetadataError::InvalidStorageMetadata { field: "partition", .. }
        ));

        let bad_fmt = format!(
            r#""storage": {{"partition": "fvm", "format": "raw", "url": "http://10.1.2.3:8080/sec/fvm", "sha256": "{valid_hash}", "size": 100}},"#
        );
        assert!(matches!(
            parse_and_validate_manifest(&base("core", 1024, &bad_fmt, "")).unwrap_err(),
            MetadataError::InvalidStorageMetadata { field: "format", .. }
        ));

        // Oversize ZBI rejected
        assert!(matches!(
            parse_and_validate_manifest(&base("bringup", MAX_ZBI_BYTES + 1, "", "")).unwrap_err(),
            MetadataError::InvalidArtifact { kind: "zbi", .. }
        ));

        // Oversize vbmeta rejected
        let bad_vbmeta = format!(
            r#""vbmeta": {{"url": "http://10.1.2.3:8080/sec/vb", "sha256": "{valid_hash}", "size": {}}},"#,
            MAX_VBMETA_BYTES + 1
        );
        assert!(matches!(
            parse_and_validate_manifest(&base("bringup", 1024, &bad_vbmeta, "")).unwrap_err(),
            MetadataError::InvalidArtifact { kind: "vbmeta", .. }
        ));

        // Unsupported version rejected
        let bad_ver = format!(
            r#"{{"version":2,"mode":"bringup","zbi":{{"url":"http://10.1.2.3:8080/s/z","sha256":"{valid_hash}","size":1}},"boot_nonce":"0011223344556677"}}"#
        );
        assert!(matches!(
            parse_and_validate_manifest(&bad_ver).unwrap_err(),
            MetadataError::UnsupportedVersion(2)
        ));

        // Any extra_cmdline is rejected fail-closed until ZBI cmdline injection is implemented.
        for cmd in [r#""extra_cmdline": "console.shell=false","#, r#""extra_cmdline": "","#] {
            assert!(matches!(
                parse_and_validate_manifest(&base("bringup", 1024, "", cmd)).unwrap_err(),
                MetadataError::InvalidExtraCmdline(_)
            ));
        }

        // Schema-invalid JSON scalar string must never leak secret token/URL into InvalidJson Display.
        let secret_tok = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let bad_schema = format!(
            r#"{{"version":1,"mode":"bringup","zbi":"http://10.0.0.5:8080/{secret_tok}/zbi","boot_nonce":"0011223344556677"}}"#
        );
        let err = parse_and_validate_manifest(&bad_schema).unwrap_err();
        assert!(matches!(err, MetadataError::InvalidJson { category: "data", .. }));
        let msg = err.to_string();
        assert!(!msg.contains(secret_tok), "secret token leaked in InvalidJson error: {msg}");
        assert!(!msg.contains("10.0.0.5"), "raw URL leaked in InvalidJson error: {msg}");
    }

    #[test]
    fn test_metadata_retries_404_and_invalid_flavor() {
        let log = MemoryLogSink::default();

        // 1. Retries transient 503 + truncated EOF, then succeeds on 3rd attempt.
        let zbi_hash = sha256_hex(b"zbi");
        let ok_json = format!(
            r#"{{"version":1,"mode":"bringup","zbi":{{"url":"http://10.0.0.2:8080/tok/z","sha256":"{zbi_hash}","size":3}},"boot_nonce":"0102030405060708"}}"#
        );
        let (connector, handle) = spawn_scripted_http(vec![
            Box::new(|path, mut s| {
                assert_eq!(path, "/computeMetadata/v1/instance/attributes/fuchsia-boot");
                let _ = s.write_all(b"HTTP/1.1 503 Unavailable\r\nMetadata-Flavor: Google\r\nContent-Length: 0\r\n\r\n");
            }),
            Box::new(|_, mut s| {
                drop(s.flush()); // immediate EOF -> retryable IO error
            }),
            Box::new(move |_, mut s| {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: {}\r\n\r\n{}",
                    ok_json.len(),
                    ok_json
                );
                let _ = s.write_all(resp.as_bytes());
            }),
        ]);
        let body =
            fetch_metadata_json(&connector, DEFAULT_METADATA_ADDR, &fast_retry(4), &log).unwrap();
        assert!(body.contains("0102030405060708"));
        handle.join();

        // 2. 404 fails immediately without consuming remaining retry budget.
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_c = attempts.clone();
        let (connector, handle) = spawn_scripted_http(vec![Box::new(move |_, mut s| {
            attempts_c.fetch_add(1, Ordering::SeqCst);
            let _ = s.write_all(
                b"HTTP/1.1 404 Not Found\r\nMetadata-Flavor: Google\r\nContent-Length: 0\r\n\r\n",
            );
        })]);
        let err = fetch_metadata_json(&connector, DEFAULT_METADATA_ADDR, &fast_retry(5), &log)
            .unwrap_err();
        assert!(matches!(err, HttpError::HttpStatus { status: 404, retryable: false }));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        handle.join();

        // 3. Invalid Metadata-Flavor on 200 rejected without retry.
        let (connector, handle) = spawn_scripted_http(vec![Box::new(|_, mut s| {
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nMetadata-Flavor: Evil\r\nContent-Length: 2\r\n\r\n{}",
            );
        })]);
        let err = fetch_metadata_json(&connector, DEFAULT_METADATA_ADDR, &fast_retry(3), &log)
            .unwrap_err();
        assert!(matches!(err, HttpError::InvalidMetadataFlavor));
        handle.join();
    }

    #[test]
    fn test_artifact_download_retry_and_chunked_encoding() {
        let log = MemoryLogSink::default();
        let payload = b"HELLO_ZBI_CHUNKED_PAYLOAD";
        let hash = sha256_hex(payload);
        let (connector, handle) = spawn_scripted_http(vec![
            // Attempt 1: truncated body triggers retry.
            Box::new(move |_, mut s| {
                let resp =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\nHELLO", payload.len());
                let _ = s.write_all(resp.as_bytes());
            }),
            // Attempt 2: chunked transfer encoding succeeds.
            Box::new(move |path, mut s| {
                assert_eq!(path, "/super-secret-path-999/zbi");
                let part1 = &payload[..10];
                let part2 = &payload[10..];
                let mut resp = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
                resp.extend_from_slice(format!("{:x}\r\n", part1.len()).as_bytes());
                resp.extend_from_slice(part1);
                resp.extend_from_slice(b"\r\n");
                resp.extend_from_slice(format!("{:x}\r\n", part2.len()).as_bytes());
                resp.extend_from_slice(part2);
                resp.extend_from_slice(b"\r\n0\r\n\r\n");
                let _ = s.write_all(&resp);
            }),
        ]);

        let spec = ArtifactSpec {
            url: parse_rfc1918_http_url("http://10.2.3.4:8083/super-secret-path-999/zbi", "zbi")
                .unwrap(),
            sha256: metadata::parse_sha256_hex(&hash, "zbi").unwrap().0,
            sha256_hex: hash,
            size: payload.len() as u64,
        };

        let downloaded =
            download_verified_artifact(&connector, &VecStorage, &spec, "zbi", &fast_retry(3), &log)
                .unwrap();

        assert_eq!(downloaded.buffer.as_slice(), payload);
        assert!(!log.joined().contains("super-secret-path-999"));
        handle.join();
    }

    #[test]
    fn test_abr_loop_guard_scenarios() {
        let log = MemoryLogSink::default();

        // Allowed: last_set_active == Recovery + slot A Unbootable(None)
        let ok_recovery = MockPaver::new(MockPaverState::fresh(Some(AbrConfig::Recovery)));
        block_on(check_abr_loop_guard(&ok_recovery, &log)).unwrap();

        // Allowed: make-fuchsia-vol --abr-boot r writes [0,0], where libabr returns A + Unbootable(None)
        let ok_libabr_00 = MockPaver::new(MockPaverState::fresh(Some(AbrConfig::A)));
        block_on(check_abr_loop_guard(&ok_libabr_00, &log)).unwrap();

        // Allowed: [0, 1] sentinel (last_set_active == B)
        let ok_b_sentinel = MockPaver::new(MockPaverState::fresh(Some(AbrConfig::B)));
        block_on(check_abr_loop_guard(&ok_b_sentinel, &log)).unwrap();

        // Blocked: currently booted into A (not Recovery)
        let mut wrong_cur = MockPaverState::fresh(Some(AbrConfig::A));
        wrong_cur.current_config = Some(AbrConfig::A);
        let err = block_on(check_abr_loop_guard(&MockPaver::new(wrong_cur), &log)).unwrap_err();
        assert!(matches!(err, PaverError::NotBootedInRecovery(AbrConfig::A)));

        // Blocked: Slot A Pending
        let mut pending = MockPaverState::fresh(Some(AbrConfig::A));
        pending.slot_a_state.as_mut().unwrap().status = AbrSlotStatus::Pending;
        assert!(matches!(
            block_on(check_abr_loop_guard(&MockPaver::new(pending), &log)).unwrap_err(),
            PaverError::LoopGuardTriggered(_)
        ));

        // Blocked: Slot A Healthy
        let mut healthy = MockPaverState::fresh(Some(AbrConfig::A));
        healthy.slot_a_state.as_mut().unwrap().status = AbrSlotStatus::Healthy;
        assert!(matches!(
            block_on(check_abr_loop_guard(&MockPaver::new(healthy), &log)).unwrap_err(),
            PaverError::LoopGuardTriggered(_)
        ));

        // Blocked: Unbootable with omitted unbootable_reason (None) must fail closed in run_netboot with zero HTTP calls
        let mut missing_reason = MockPaverState::fresh(Some(AbrConfig::A));
        missing_reason.slot_a_state.as_mut().unwrap().unbootable_reason = None;
        let missing_paver = MockPaver::new(missing_reason);
        let reject_connector = CountingRejectConnector::default();
        let err = block_on(run_netboot(
            &FetcherConfig { metadata_addr: DEFAULT_METADATA_ADDR, retry: fast_retry(2) },
            &reject_connector,
            &VecStorage,
            &DirectBlockingRunner,
            &missing_paver,
            &missing_paver,
            &log,
        ))
        .unwrap_err();
        assert!(matches!(err, FetcherError::Paver(PaverError::LoopGuardTriggered(_))));
        assert_eq!(reject_connector.calls(), 0);
        assert!(missing_paver.state.lock().unwrap().events.is_empty());

        // Blocked: NoMoreTries / VerificationFailure / OsRequested after Stage-2 failure
        for reason in [
            AbrUnbootableReason::NoMoreTries,
            AbrUnbootableReason::VerificationFailure,
            AbrUnbootableReason::OsRequested,
        ] {
            let mut failed = MockPaverState::fresh(Some(AbrConfig::A));
            failed.slot_a_state.as_mut().unwrap().unbootable_reason = Some(reason);
            assert!(matches!(
                block_on(check_abr_loop_guard(&MockPaver::new(failed), &log)).unwrap_err(),
                PaverError::LoopGuardTriggered(_)
            ));
        }
    }

    #[test]
    fn test_end_to_end_core_handoff_redaction_and_error_behavior() {
        // 1. Core flow success with sparse volume + log redaction + HANDOFF <nonce> before reboot
        let zbi_bytes = b"STAGE2_CORE_ZBI".to_vec();
        let vbmeta_bytes = b"STAGE2_CORE_VBMETA".to_vec();
        let mut sparse_bytes = ANDROID_SPARSE_MAGIC.to_vec();
        sparse_bytes.extend_from_slice(&[0xab; 40]);

        let secret = "ultra_secret_token_xyz_12345";
        let manifest_json = format!(
            r#"{{
                "version": 1,
                "mode": "core",
                "zbi": {{"url": "http://192.168.10.2:8085/{secret}/zircon_a.zbi", "sha256": "{}", "size": {}}},
                "vbmeta": {{"url": "http://192.168.10.2:8085/{secret}/vbmeta", "sha256": "{}", "size": {}}},
                "storage": {{"partition": "fvm", "format": "android_sparse", "url": "http://192.168.10.2:8085/{secret}/fxfs.sparse.blk", "sha256": "{}", "size": {}}},
                "boot_nonce": "cafebabe00112233"
            }}"#,
            sha256_hex(&zbi_bytes),
            zbi_bytes.len(),
            sha256_hex(&vbmeta_bytes),
            vbmeta_bytes.len(),
            sha256_hex(&sparse_bytes),
            sparse_bytes.len(),
        );

        let (connector, handle) = spawn_scripted_http(vec![
            Box::new(move |_, mut s| {
                let r = format!(
                    "HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: {}\r\n\r\n{}",
                    manifest_json.len(),
                    manifest_json
                );
                let _ = s.write_all(r.as_bytes());
            }),
            {
                let z = zbi_bytes.clone();
                Box::new(move |_, mut s| {
                    let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", z.len());
                    let _ = s.write_all(h.as_bytes());
                    let _ = s.write_all(&z);
                })
            },
            {
                let v = vbmeta_bytes.clone();
                Box::new(move |_, mut s| {
                    let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", v.len());
                    let _ = s.write_all(h.as_bytes());
                    let _ = s.write_all(&v);
                })
            },
            {
                let f = sparse_bytes.clone();
                Box::new(move |_, mut s| {
                    let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", f.len());
                    let _ = s.write_all(h.as_bytes());
                    let _ = s.write_all(&f);
                })
            },
        ]);

        let meta_addr: SocketAddr = "169.254.169.254:80".parse().unwrap();
        let config = FetcherConfig { metadata_addr: meta_addr, retry: fast_retry(2) };
        let paver = MockPaver::new(MockPaverState::fresh(Some(AbrConfig::A)));
        let log = MemoryLogSink::default();

        let outcome = block_on(run_netboot(
            &config,
            &connector,
            &VecStorage,
            &DirectBlockingRunner,
            &paver,
            &paver,
            &log,
        ))
        .unwrap();

        assert_eq!(outcome.boot_nonce, "cafebabe00112233");
        assert_eq!(outcome.mode, BootMode::Core);

        let st = paver.state.lock().unwrap();
        assert_eq!(st.zbi.as_deref(), Some(zbi_bytes.as_slice()));
        assert_eq!(st.vbmeta.as_deref(), Some(vbmeta_bytes.as_slice()));
        assert_eq!(st.sparse_fvm.as_deref(), Some(sparse_bytes.as_slice()));
        assert_eq!(
            st.events,
            vec![
                "write_zbi_a",
                "write_vbmeta_a",
                "write_sparse_fvm",
                "flush_data_sink",
                "set_slot_a_active",
                "flush_boot_manager",
                "reboot",
            ]
        );
        drop(st);
        handle.join();

        let logged = log.joined();
        assert!(logged.contains("[gce-netboot] HANDOFF cafebabe00112233"));
        assert!(!logged.contains(secret));
        assert!(!logged.contains("$ "));
        assert_eq!(
            redact_url_str("http://192.168.10.2:8085/my-secret/path.bin"),
            "http://192.168.10.2:8085/<redacted>"
        );

        // 2. Corrupted storage (non-sparse header with valid SHA) fails before writing Slot A, emits ERROR, no reboot.
        let not_sparse = vec![0x00u8; 64];
        let bad_manifest = format!(
            r#"{{
                "version": 1,
                "mode": "core",
                "zbi": {{"url": "http://192.168.10.2:8085/{secret}/zbi", "sha256": "{}", "size": {}}},
                "storage": {{"partition": "fvm", "format": "android_sparse", "url": "http://192.168.10.2:8085/{secret}/bad_fvm", "sha256": "{}", "size": {}}},
                "boot_nonce": "0000111122223333"
            }}"#,
            sha256_hex(&zbi_bytes),
            zbi_bytes.len(),
            sha256_hex(&not_sparse),
            not_sparse.len(),
        );
        let (connector2, handle2) = spawn_scripted_http(vec![
            Box::new(move |_, mut s| {
                let r = format!(
                    "HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: {}\r\n\r\n{}",
                    bad_manifest.len(),
                    bad_manifest
                );
                let _ = s.write_all(r.as_bytes());
            }),
            Box::new(move |_, mut s| {
                let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", zbi_bytes.len());
                let _ = s.write_all(h.as_bytes());
                let _ = s.write_all(&zbi_bytes);
            }),
            Box::new(move |_, mut s| {
                let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", not_sparse.len());
                let _ = s.write_all(h.as_bytes());
                let _ = s.write_all(&not_sparse);
            }),
        ]);
        let paver2 = MockPaver::new(MockPaverState::fresh(Some(AbrConfig::A)));
        let log2 = MemoryLogSink::default();

        let err = block_on(run_netboot(
            &config,
            &connector2,
            &VecStorage,
            &DirectBlockingRunner,
            &paver2,
            &paver2,
            &log2,
        ))
        .unwrap_err();
        assert!(matches!(err, FetcherError::Metadata(MetadataError::InvalidAndroidSparseHeader)));
        assert!(paver2.state.lock().unwrap().events.is_empty());
        assert!(log2.joined().contains("[gce-netboot] ERROR:"));
        assert!(!log2.joined().contains(secret));
        assert!(!log2.joined().contains("$ "));
        handle2.join();

        // 3. Prompt sanitizer removes "$ " completely
        assert_eq!(sanitize_log_line("foo $ bar\nbaz$ \r"), "foo $_bar baz$_ ");
        assert!(!sanitize_log_line("$ $ $ ").contains("$ "));
    }

    #[test]
    fn test_bringup_mode_without_vbmeta_or_storage() {
        let zbi_bytes = b"BRINGUP_ZBI".to_vec();
        let secret = "bringup_token_777";
        let manifest_json = format!(
            r#"{{
                "version": 1,
                "mode": "bringup",
                "zbi": {{"url": "http://172.16.4.2:9000/{secret}/zbi", "sha256": "{}", "size": {}}},
                "boot_nonce": "1122334455667788"
            }}"#,
            sha256_hex(&zbi_bytes),
            zbi_bytes.len(),
        );
        let zbi_clone = zbi_bytes.clone();
        let (connector, handle) = spawn_scripted_http(vec![
            Box::new(move |_, mut s| {
                let r = format!(
                    "HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: {}\r\n\r\n{}",
                    manifest_json.len(),
                    manifest_json
                );
                let _ = s.write_all(r.as_bytes());
            }),
            Box::new(move |_, mut s| {
                let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", zbi_clone.len());
                let _ = s.write_all(h.as_bytes());
                let _ = s.write_all(&zbi_clone);
            }),
        ]);

        let config = FetcherConfig { metadata_addr: DEFAULT_METADATA_ADDR, retry: fast_retry(2) };
        let paver = MockPaver::new(MockPaverState::fresh(Some(AbrConfig::Recovery)));
        let log = MemoryLogSink::default();

        let outcome = block_on(run_netboot(
            &config,
            &connector,
            &VecStorage,
            &DirectBlockingRunner,
            &paver,
            &paver,
            &log,
        ))
        .unwrap();

        assert_eq!(outcome.mode, BootMode::Bringup);
        assert_eq!(outcome.boot_nonce, "1122334455667788");
        let st = paver.state.lock().unwrap();
        assert_eq!(st.zbi.as_deref(), Some(zbi_bytes.as_slice()));
        assert!(st.vbmeta.is_none());
        assert!(st.sparse_fvm.is_none());
        assert_eq!(
            st.events,
            vec![
                "write_zbi_a",
                "flush_data_sink",
                "set_slot_a_active",
                "flush_boot_manager",
                "reboot"
            ]
        );
        assert!(log.joined().contains("[gce-netboot] HANDOFF 1122334455667788"));
        assert!(!log.joined().contains(secret));
        handle.join();
    }

    #[test]
    fn test_host_sha256_mismatch_fails_closed() {
        let zbi_bytes = b"CORRUPT_ZBI".to_vec();
        let secret = "sha_secret_987654";
        let manifest_json = format!(
            r#"{{
                "version": 1,
                "mode": "bringup",
                "zbi": {{"url": "http://10.9.8.7:8080/{secret}/zbi", "sha256": "{}", "size": {}}},
                "boot_nonce": "abcdef0123456789"
            }}"#,
            "f".repeat(64),
            zbi_bytes.len(),
        );
        let (connector, handle) = spawn_scripted_http(vec![
            Box::new(move |_, mut s| {
                let r = format!(
                    "HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: {}\r\n\r\n{}",
                    manifest_json.len(),
                    manifest_json
                );
                let _ = s.write_all(r.as_bytes());
            }),
            Box::new(move |_, mut s| {
                let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", zbi_bytes.len());
                let _ = s.write_all(h.as_bytes());
                let _ = s.write_all(&zbi_bytes);
            }),
        ]);

        let config = FetcherConfig { metadata_addr: DEFAULT_METADATA_ADDR, retry: fast_retry(2) };
        let paver = MockPaver::new(MockPaverState::fresh(Some(AbrConfig::A)));
        let log = MemoryLogSink::default();

        let err = block_on(run_netboot(
            &config,
            &connector,
            &VecStorage,
            &DirectBlockingRunner,
            &paver,
            &paver,
            &log,
        ))
        .unwrap_err();
        assert!(matches!(err, FetcherError::Http(HttpError::Sha256Mismatch { .. })));
        let st = paver.state.lock().unwrap();
        assert!(st.events.is_empty());
        assert!(st.zbi.is_none());
        let logged = log.joined();
        assert!(logged.contains("[gce-netboot] ERROR:"));
        assert!(!logged.contains(secret));
        handle.join();
    }

    #[test]
    fn test_http_size_mismatch_and_oversized_limits() {
        let log = MemoryLogSink::default();

        // 1. Artifact Content-Length mismatch fails without reading wrong payload.
        let payload = b"123456";
        let hash = sha256_hex(payload);
        let (connector, handle) = spawn_scripted_http(vec![Box::new(|_, mut s| {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 999\r\n\r\n");
        })]);
        let spec = ArtifactSpec {
            url: parse_rfc1918_http_url("http://10.0.0.9:8080/tok/art", "zbi").unwrap(),
            sha256: metadata::parse_sha256_hex(&hash, "zbi").unwrap().0,
            sha256_hex: hash,
            size: payload.len() as u64,
        };
        let err =
            download_verified_artifact(&connector, &VecStorage, &spec, "zbi", &fast_retry(2), &log)
                .unwrap_err();
        assert!(matches!(err, HttpError::SizeMismatch { expected: 6, actual: 999, .. }));
        handle.join();

        // 2. Metadata body exceeding MAX_METADATA_BODY_BYTES fails cleanly.
        let (connector, handle) = spawn_scripted_http(vec![Box::new(|_, mut s| {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: {}\r\n\r\n",
                http::MAX_METADATA_BODY_BYTES + 1
            );
            let _ = s.write_all(resp.as_bytes());
        })]);
        let err = fetch_metadata_json(&connector, DEFAULT_METADATA_ADDR, &fast_retry(2), &log)
            .unwrap_err();
        assert!(matches!(err, HttpError::BodyTooLarge { .. }));
        handle.join();
    }

    #[test]
    fn test_short_complete_chunked_body_fails_with_size_mismatch_without_retry() {
        let log = MemoryLogSink::default();
        let expected = b"1234567890";
        let hash = sha256_hex(expected);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_c = attempts.clone();
        let (connector, handle) = spawn_scripted_http(vec![Box::new(move |_, mut s| {
            attempts_c.fetch_add(1, Ordering::SeqCst);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
            );
        })]);
        let spec = ArtifactSpec {
            url: parse_rfc1918_http_url("http://10.0.0.9:8080/secret-tok/chunked", "zbi").unwrap(),
            sha256: metadata::parse_sha256_hex(&hash, "zbi").unwrap().0,
            sha256_hex: hash,
            size: expected.len() as u64,
        };
        let err =
            download_verified_artifact(&connector, &VecStorage, &spec, "zbi", &fast_retry(4), &log)
                .unwrap_err();
        assert!(matches!(err, HttpError::SizeMismatch { expected: 10, actual: 3, .. }));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(!log.joined().contains("secret-tok"));
        handle.join();
    }

    #[test]
    fn test_invalid_json_schema_redacts_url_token_in_run_netboot_logs() {
        let secret_tok = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let bad_manifest = format!(
            r#"{{"version":1,"mode":"bringup","zbi":"http://10.0.0.5:8080/{secret_tok}/zbi","boot_nonce":"0011223344556677"}}"#
        );
        let (connector, handle) = spawn_scripted_http(vec![Box::new(move |_, mut s| {
            let r = format!(
                "HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: {}\r\n\r\n{}",
                bad_manifest.len(),
                bad_manifest
            );
            let _ = s.write_all(r.as_bytes());
        })]);

        let config = FetcherConfig { metadata_addr: DEFAULT_METADATA_ADDR, retry: fast_retry(2) };
        let paver = MockPaver::new(MockPaverState::fresh(Some(AbrConfig::A)));
        let log = MemoryLogSink::default();

        let err = block_on(run_netboot(
            &config,
            &connector,
            &VecStorage,
            &DirectBlockingRunner,
            &paver,
            &paver,
            &log,
        ))
        .unwrap_err();

        assert!(matches!(err, FetcherError::Metadata(MetadataError::InvalidJson { .. })));
        let st = paver.state.lock().unwrap();
        assert!(st.events.is_empty());
        let logged = log.joined();
        assert!(logged.contains("[gce-netboot] ERROR: invalid fuchsia-boot JSON"));
        assert!(!logged.contains(secret_tok));
        assert!(!logged.contains("10.0.0.5"));
        handle.join();
    }
}
