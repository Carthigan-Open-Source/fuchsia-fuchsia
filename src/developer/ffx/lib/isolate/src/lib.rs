// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use ffx_config::{EnvironmentContext, SdkRoot};
use ffx_executor::{CommandOutput, FfxExecutor};
use sdk::FfxSdkConfig;
use serde::Serialize;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use thiserror::Error;

const FUCHSIA_DEVICE_ADDR_ENV: &str = "FUCHSIA_DEVICE_ADDR";

/// Where to search for ffx and subtools, based on either being part of an
/// ffx command (like `ffx self-test`) or being part of the build (using the
/// build root to find things in either the host tool or test data targets.
#[derive(Debug, Clone)]
pub enum SearchContext {
    Runtime { ffx_path: PathBuf, sdk_root: Option<SdkRoot>, subtool_search_paths: Vec<PathBuf> },
    Build { build_root: PathBuf },
}

impl SearchContext {
    fn sdk_config(&self) -> Option<FfxSdkConfig> {
        match self {
            SearchContext::Runtime { sdk_root: Some(sdk_root), .. } => Some(sdk_root.to_config()),
            SearchContext::Build { build_root } => {
                // TODO(392136182): Do not refer to hardcoded SDK paths. This support is being
                // removed.
                let root = Some(build_root.join("sdk/exported/core"));
                Some(FfxSdkConfig { root, manifest: None })
            }
            _ => None,
        }
    }
}

pub(crate) fn env_search_paths(search: &SearchContext) -> Vec<Cow<'_, Path>> {
    use SearchContext::*;
    match search {
        Runtime { subtool_search_paths, .. } => {
            subtool_search_paths.iter().map(|p| Cow::Borrowed(p.as_ref())).collect()
        }
        Build { build_root } => {
            // The build passes these search paths in so that when this is run from
            // a unit test we can find the path that ffx subtools exist at from
            // the build root.
            vec![
                Cow::Owned(build_root.join(std::env!("SUBTOOL_SEARCH_TEST_DATA"))),
                Cow::Owned(build_root.join(std::env!("SUBTOOL_SEARCH_HOST_TOOLS"))),
            ]
        }
    }
}

pub(crate) fn find_ffx(
    search: &SearchContext,
    search_paths: &[Cow<'_, Path>],
) -> std::result::Result<PathBuf, IsolateError> {
    use SearchContext::*;
    match search {
        Runtime { ffx_path, .. } => return Ok(ffx_path.to_owned()),
        Build { .. } => {
            for path in search_paths {
                let path = path.join("ffx");
                if path.exists() {
                    return Ok(path);
                }
            }
        }
    }
    Err(IsolateError::FfxNotFound(
        std::env::current_dir().map_err(IsolateError::Io)?,
        search_paths.iter().map(|p| p.to_path_buf()).collect(),
    ))
}

pub(crate) fn get_log_dir(log_dir_root: &TempDir) -> PathBuf {
    if let Ok(d) = std::env::var("FUCHSIA_TEST_OUTDIR") {
        // If multiple processes use the same dir as the parent, they will race
        // to write the same file. So instead let's always try to create a subdir
        // when in the infra environment.
        // To do so, we take the tail of the tmpdir (which Path calls
        // file_name() even when actually a directory), and add it
        // to the end of FUCHSIA_TEST_OUTDIR, to give the new subdirectory.
        // Because the tail of the tmpdir includes the "name", we'll be able
        // to associate the log directory with the isolated test.
        let mut pb = PathBuf::from(d);
        if let Some(tmptail) = log_dir_root.path().file_name() {
            pb.push(tmptail);
        }
        pb
    } else {
        log_dir_root.path().join("log")
    }
}

pub(crate) fn create_directories(
    log_dir: &PathBuf,
    log_dir_root: &TempDir,
) -> std::result::Result<(), IsolateError> {
    std::fs::create_dir_all(&log_dir).map_err(|e| IsolateError::CreateDir(log_dir.clone(), e))?;
    let metrics_path = log_dir_root.path().join("metrics_home/.fuchsia/metrics");
    std::fs::create_dir_all(&metrics_path)
        .map_err(|e| IsolateError::CreateDir(metrics_path.clone(), e))?;

    // Mark that analytics are disabled
    std::fs::write(metrics_path.join("analytics-status"), "0")
        .map_err(|e| IsolateError::WriteFile(metrics_path.join("analytics-status"), e))?;
    // Mark that the notice has been given
    std::fs::write(metrics_path.join("ffx"), "1")
        .map_err(|e| IsolateError::WriteFile(metrics_path.join("ffx"), e))?;
    Ok(())
}

/// Isolate provides an abstraction around an isolated configuration environment for `ffx`.
pub struct Isolate {
    tmpdir: TempDir,
    log_dir: PathBuf,
    env_ctx: ffx_config::EnvironmentContext,
}

#[derive(Error, Debug)]
pub enum IsolateError {
    #[error("Failed to get rerun prefix: {0}")]
    RerunPrefix(ffx_config::environment::ContextError),

    #[error("Failed to create isolated context: {0}")]
    IsolatedContext(#[from] ffx_config::environment::ContextError),

    #[error("ffx not found in search paths for isolation. cwd={0}, search_paths={1:?}")]
    FfxNotFound(std::path::PathBuf, Vec<std::path::PathBuf>),

    #[error("Failed to create directory {0}: {1}")]
    CreateDir(std::path::PathBuf, #[source] std::io::Error),

    #[error("Failed to write file {0}: {1}")]
    WriteFile(std::path::PathBuf, #[source] std::io::Error),

    #[error("Failed to serialize config: {0}")]
    SerializeConfig(#[from] serde_json::Error),

    #[error("Failed to get environment variable {0}: {1}")]
    EnvVar(String, #[source] std::env::VarError),

    #[error("Failed to get config: {0}")]
    Config(#[from] ffx_config::api::ConfigError),

    #[error("Failed to make path {0} absolute: {1}")]
    AbsolutePath(std::path::PathBuf, #[source] std::io::Error),

    #[error("Failed to execute ffx: {0}")]
    ExecuteFfx(#[from] ffx_executor::ExecutionError),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl FfxExecutor for Isolate {
    type Error = IsolateError;

    fn make_ffx_cmd(
        &self,
        args: &[&str],
    ) -> std::result::Result<std::process::Command, Self::Error> {
        let mut cmd = self.env_context().rerun_prefix()?;
        cmd.args(args);
        Ok(cmd)
    }
}

impl Isolate {
    /// Creates a new isolated environment for ffx to run in, including a
    /// user level configuration that isolates the ascendd socket into a temporary
    /// directory. If $FUCHSIA_TEST_OUTDIR is set, then it is used to specify the log
    /// directory. The isolated environment is torn down when the Isolate is
    /// dropped, which will remove all isolate files.
    ///
    /// Most of the time you'll want to use the appropriate convenience wrapper,
    /// [`Isolate::new_with_sdk`] or [`Isolate::new_in_test`].
    #[allow(clippy::unused_async)] // TODO(https://fxbug.dev/386387845)
    pub async fn new_with_search(
        name: &str,
        search: SearchContext,
        ssh_key: PathBuf,
        env_context: &EnvironmentContext,
    ) -> std::result::Result<Isolate, IsolateError> {
        let tmpdir = tempfile::Builder::new().prefix(name).tempdir().map_err(IsolateError::Io)?;
        let search_paths = env_search_paths(&search);

        let ffx_path = find_ffx(&search, &search_paths)?;

        let sdk_config = search.sdk_config();
        let log_dir = get_log_dir(&tmpdir);
        create_directories(&log_dir, &tmpdir)?;
        let mut log_config: Value = env_context
            .get::<Value, _>("log")
            .ok()
            .filter(|val| val.is_object())
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        if let Some(obj) = log_config.as_object_mut() {
            obj.insert("dir".to_string(), Value::String(log_dir.to_string_lossy().into_owned()));
            obj.insert("enabled".to_string(), Value::Bool(true));
        }

        let user_config = UserConfig::for_test(log_config, search_paths, sdk_config);
        let user_config_str = serde_json::to_string(&user_config)?;
        std::fs::write(tmpdir.path().join(".ffx_user_config.json"), user_config_str)
            .map_err(|e| IsolateError::WriteFile(tmpdir.path().join(".ffx_user_config.json"), e))?;

        let env_config_str = serde_json::to_string(&FfxEnvConfig::for_test(
            tmpdir.path().join(".ffx_user_config.json").to_string_lossy(),
        ))?;
        std::fs::write(tmpdir.path().join(".ffx_env"), env_config_str)
            .map_err(|e| IsolateError::WriteFile(tmpdir.path().join(".ffx_env"), e))?;

        let mut env_vars = HashMap::new();

        // Pass along all temp related variables, so as to avoid anything
        // falling back to writing into /tmp. In our CI environment /tmp is
        // extremely limited, whereas invocations of tests are provided
        // dedicated temporary areas.
        // We should propagate PATH to children, because it may contain
        // changes e.g. that point to vendored binaries.
        // Propagate SYMBOL_INDEX_INCLUDE and GCE_METADATA_HOST too, which
        // contains extra URLs and authentication info that are necessary for
        // symbolization.
        for (var, val) in std::env::vars() {
            if var.contains("TEMP")
                || var.contains("TMP")
                || var == "PATH"
                || var == "SYMBOL_INDEX_INCLUDE"
                || var == "GCE_METADATA_HOST"
            {
                let _ = env_vars.insert(var, val);
            }
        }

        let _ = env_vars.insert(
            "HOME".to_owned(),
            tmpdir.path().join("metrics_home").to_string_lossy().to_string(),
        );

        let _ = env_vars.insert(
            ffx_config::EnvironmentContext::FFX_BIN_ENV.to_owned(),
            ffx_path.to_string_lossy().to_string(),
        );

        // On developer systems, FUCHSIA_SSH_KEY is normally not set, and so ffx
        // looks up an ssh key via a $HOME heuristic, however that is broken by
        // isolation. ffx also however respects the FUCHSIA_SSH_KEY environment
        // variable natively, so, fetching the ssh key path from the config, and
        // then passing that expanded path along explicitly is sufficient to
        // ensure that the isolate has a viable key path.
        let _ =
            env_vars.insert("FUCHSIA_SSH_KEY".to_owned(), ssh_key.to_string_lossy().to_string());

        // Propagate FUCHSIA_DEVICE_ADDR so isolated ffx picks it up as its
        // default target via `target.default` (which accepts any `TargetAddr`,
        // such as an IP, `usb:cid:N`, `vsock:cid:N`, or `uart:...`), rather
        // than writing an IP-only manual target into config.
        if let Some(addr) = env_context
            .env_var(FUCHSIA_DEVICE_ADDR_ENV)
            .ok()
            .or_else(|| std::env::var(FUCHSIA_DEVICE_ADDR_ENV).ok())
            .filter(|addr| !addr.trim().is_empty())
        {
            let _ = env_vars.insert(FUCHSIA_DEVICE_ADDR_ENV.to_owned(), addr);
        }

        let env_ctx = ffx_config::EnvironmentContext::isolated(
            env_context.exe_kind(),
            tmpdir.path().to_owned(),
            env_vars,
            ffx_config::ConfigMap::new(),
            Some(tmpdir.path().join(".ffx_env")),
            None,
            env_context.has_no_environment(),
        )?;

        Ok(Isolate { tmpdir, log_dir, env_ctx })
    }

    /// Use this when building an isolation environment from within an ffx subtool
    /// or other situation where there's an sdk involved.
    pub async fn new_with_sdk(
        name: &str,
        ssh_key: PathBuf,
        context: &EnvironmentContext,
    ) -> std::result::Result<Self, IsolateError> {
        let ffx_path = context.rerun_bin().map_err(IsolateError::RerunPrefix)?;
        // Keep the path ffx was invoked through (do not resolve symlinks), so the isolated ffx
        // can still locate the SDK relative to it.
        let ffx_path = std::path::absolute(&ffx_path)
            .map_err(|e| IsolateError::AbsolutePath(ffx_path.clone(), e))?;

        let sdk_root = context.get_sdk_root().ok();
        let subtool_search_paths = context.get("ffx.subtool-search-paths").unwrap_or_default();

        Self::new_with_search(
            name,
            SearchContext::Runtime { ffx_path, sdk_root, subtool_search_paths },
            ssh_key,
            context,
        )
        .await
    }

    /// Use this when building an isolation environment from within a unit test
    /// in the fuchsia tree. This will make the isolated ffx look for subtools
    /// in the appropriate places in the build tree.
    ///
    /// Note: This function assumes the test is being run from the build root.
    /// If not, you can use [`Self::new_with_search`] to make it explicit.
    pub async fn new_in_test(
        name: &str,
        ssh_key: PathBuf,
        context: &EnvironmentContext,
    ) -> std::result::Result<Self, IsolateError> {
        let build_root = std::env::current_dir().map_err(IsolateError::Io)?;
        Self::new_with_search(name, SearchContext::Build { build_root }, ssh_key, context).await
    }

    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    pub fn dir(&self) -> &Path {
        self.tmpdir.path()
    }

    pub fn env_context(&self) -> &EnvironmentContext {
        &self.env_ctx
    }

    // TODO(396006570): Remove these functions once migrations have been done in external
    // users.
    pub async fn ffx_cmd(
        &self,
        args: &[&str],
    ) -> std::result::Result<std::process::Command, IsolateError> {
        std::future::ready(FfxExecutor::make_ffx_cmd(self, args)).await
    }

    pub async fn ffx(&self, args: &[&str]) -> std::result::Result<CommandOutput, IsolateError> {
        let cmd = FfxExecutor::make_ffx_cmd(self, args)?;
        FfxExecutor::exec_ffx(self, cmd).await.map_err(IsolateError::ExecuteFfx)
    }

    pub fn ffx_sync(&self, args: &[&str]) -> std::result::Result<CommandOutput, IsolateError> {
        let cmd = FfxExecutor::make_ffx_cmd(self, args)?;
        FfxExecutor::exec_ffx_sync(self, cmd).map_err(IsolateError::ExecuteFfx)
    }
}

#[derive(Serialize, Debug)]
struct UserConfig<'a> {
    log: Value,
    test: UserConfigTest,
    ffx: UserConfigFfx<'a>,
    sdk: Option<FfxSdkConfig>,
}

#[derive(Serialize, Debug)]
struct UserConfigFfx<'a> {
    #[serde(rename = "subtool-search-paths")]
    subtool_search_paths: Vec<Cow<'a, Path>>,
}

#[derive(Serialize, Debug)]
struct UserConfigTest {
    #[serde(rename(serialize = "is-isolated"))]
    is_isolated: bool,
}

impl<'a> UserConfig<'a> {
    fn for_test(
        log: Value,
        subtool_search_paths: Vec<Cow<'a, Path>>,
        sdk: Option<FfxSdkConfig>,
    ) -> Self {
        Self {
            log,
            test: UserConfigTest { is_isolated: true },
            ffx: UserConfigFfx { subtool_search_paths },
            sdk,
        }
    }
}

#[derive(Serialize, Debug)]
struct FfxEnvConfig<'a> {
    user: Cow<'a, str>,
    build: Option<&'static str>,
    global: Option<&'static str>,
}

impl<'a> FfxEnvConfig<'a> {
    fn for_test(user: Cow<'a, str>) -> Self {
        Self { user, build: None, global: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffx_config::ConfigMap;
    use ffx_config::keys::TARGET_DEFAULT_KEY;
    use serde_json::json;
    use std::ffi::OsStr;

    async fn create_test_isolate(
        name: &str,
        env_vars: HashMap<String, String>,
        config_map: ConfigMap,
    ) -> (Isolate, TempDir) {
        let parent_context = EnvironmentContext::isolated(
            ffx_config::environment::ExecutableKind::Test,
            std::env::current_dir().unwrap(),
            env_vars,
            config_map,
            None,
            None,
            false,
        )
        .unwrap();

        let tempdir = tempfile::TempDir::new().unwrap();
        let ssh_key = tempdir.path().join("ssh_key");
        std::fs::write(&ssh_key, "private-key-data").unwrap();

        let ffx_path = tempdir.path().join("ffx");
        let isolate = Isolate::new_with_search(
            name,
            SearchContext::Runtime { ffx_path, sdk_root: None, subtool_search_paths: vec![] },
            ssh_key,
            &parent_context,
        )
        .await
        .unwrap();

        (isolate, tempdir)
    }

    fn read_user_config(isolate: &Isolate) -> Value {
        let user_config_path = isolate.dir().join(".ffx_user_config.json");
        let user_config_str = std::fs::read_to_string(&user_config_path).unwrap();
        serde_json::from_str(&user_config_str).unwrap()
    }

    #[fuchsia::test]
    async fn test_log_config_propagation() {
        let mut config_map = ConfigMap::new();
        config_map.insert(
            "log".to_string(),
            json!({
                "level": "debug",
                "rotations": 42,
                "rotate_size": 12345,
            }),
        );

        let (isolate, _tempdir) =
            create_test_isolate("test_propagation", HashMap::new(), config_map).await;

        let user_config = read_user_config(&isolate);

        let log = user_config.get("log").unwrap();
        assert_eq!(log["enabled"], true);
        assert_eq!(log["level"], "debug");
        assert_eq!(log["rotations"], 42);
        assert_eq!(log["rotate_size"], 12345);
        assert_eq!(log["dir"], isolate.log_dir().to_str().unwrap());
    }

    #[fuchsia::test]
    async fn test_device_addr_propagation() {
        let addrs = [
            "192.168.1.1",
            "127.0.0.1:8022",
            "fe80::1",
            "[fe80::1%lo]:22",
            "usb:cid:42",
            "vsock:cid:3",
            "uart:/dev/ttyUSB0",
        ];

        for addr in addrs {
            let env_vars = HashMap::from([(FUCHSIA_DEVICE_ADDR_ENV.to_owned(), addr.to_owned())]);
            let (isolate, _tempdir) =
                create_test_isolate("test_device_addr", env_vars, ConfigMap::new()).await;

            let user_config = read_user_config(&isolate);
            assert!(
                user_config.get("targets").is_none(),
                "expected no manual targets in user config for {addr}, got: {user_config:?}"
            );

            assert_eq!(
                isolate.env_context().env_var(FUCHSIA_DEVICE_ADDR_ENV),
                Ok(addr.to_owned()),
                "expected {FUCHSIA_DEVICE_ADDR_ENV} in isolate env_context for {addr}"
            );

            assert_eq!(
                isolate
                    .env_context()
                    .get_optional::<Option<String>, _>(TARGET_DEFAULT_KEY)
                    .unwrap(),
                Some(addr.to_owned()),
                "expected {TARGET_DEFAULT_KEY} to resolve to {addr}"
            );

            let cmd = isolate.make_ffx_cmd(&[]).unwrap();
            let envs: Vec<_> = cmd.get_envs().collect();
            assert!(
                envs.contains(&(OsStr::new(FUCHSIA_DEVICE_ADDR_ENV), Some(OsStr::new(addr)))),
                "expected {FUCHSIA_DEVICE_ADDR_ENV}={addr} in child command env, got: {envs:?}"
            );
        }
    }

    #[fuchsia::test]
    async fn test_empty_device_addr_not_propagated() {
        for empty_addr in ["", "   "] {
            let env_vars =
                HashMap::from([(FUCHSIA_DEVICE_ADDR_ENV.to_owned(), empty_addr.to_owned())]);
            let (isolate, _tempdir) =
                create_test_isolate("test_empty_device_addr", env_vars, ConfigMap::new()).await;

            let user_config = read_user_config(&isolate);
            assert!(
                user_config.get("targets").is_none(),
                "expected no manual targets in user config, got: {user_config:?}"
            );

            assert_eq!(
                isolate.env_context().env_var(FUCHSIA_DEVICE_ADDR_ENV),
                Err(std::env::VarError::NotPresent),
            );

            let cmd = isolate.make_ffx_cmd(&[]).unwrap();
            assert!(
                !cmd.get_envs().any(|(k, _)| k == OsStr::new(FUCHSIA_DEVICE_ADDR_ENV)),
                "expected {FUCHSIA_DEVICE_ADDR_ENV} to be absent from child command env"
            );

            assert_eq!(
                isolate
                    .env_context()
                    .get_optional::<Option<String>, _>(TARGET_DEFAULT_KEY)
                    .unwrap(),
                None,
            );
        }
    }
}
