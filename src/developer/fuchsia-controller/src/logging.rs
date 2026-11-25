// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use anyhow::{Context as _, Result};
use ffx_config::logging::{DisableableFilter, LOG_DIR, LOGGING_ID, target_levels_log};
use ffx_config::{ConfigError, ConfigLevel, EnvironmentContext};
use logging::{FfxLog, FfxLogSink, FormatOpts, LogSinkTrait, TargetsFilter};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fs::OpenOptions;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Once, RwLock};

static INIT_LOGGER: Once = Once::new();

pub static LOG_SINK: LazyLock<MultiFileLogger> = LazyLock::new(|| MultiFileLogger::new());

/// Sets up logging if it hasn't already been done. This function is a no-op afterwards.
pub fn init_logging(ctx: &EnvironmentContext) {
    INIT_LOGGER.call_once(move || {
        // For the time being this will always be set to debug despite what is in the config. The
        // first thing to set the log level here is going to win, which should be configurable on a
        // per-file basis if possible. For this first-pass implementation we just want any logs
        // available.
        let level = log::LevelFilter::Debug;
        let target_levels = target_levels_log(ctx);
        let format = FormatOpts::new(*LOGGING_ID);
        let toggle_filter = DisableableFilter;
        let targets_filter = TargetsFilter::new(target_levels);
        let logger = FfxLog::new(
            vec![Box::new(LOG_SINK.clone())],
            format,
            toggle_filter,
            level,
            targets_filter,
        );
        let _ = log::set_boxed_logger(Box::new(logger))
            .map(|()| log::set_max_level(log::LevelFilter::Trace));
    });
}

struct LogSinkSubscription {
    subscriber_count: u32,
    log_sink: Box<dyn LogSinkTrait>,
}

// TODO(b/419634189): Add this as a series of ID's to the logging formatter (currently using the
// same ID as the main ffx_config logging crate.
pub fn log_id(env_ctx: &EnvironmentContext) -> u64 {
    let ptr = env_ctx as *const EnvironmentContext;
    ptr as u64
}

impl LogSinkSubscription {
    fn new(log_sink: Box<dyn LogSinkTrait>, _env_ctx: &EnvironmentContext) -> Self {
        Self { subscriber_count: 1, log_sink }
    }

    fn subscribe(&mut self) -> u32 {
        self.subscriber_count += 1;
        self.subscriber_count
    }

    fn unsubscribe(&mut self) -> u32 {
        if self.subscriber_count > 0 {
            self.subscriber_count -= 1;
        }
        self.subscriber_count
    }
}

impl LogSinkTrait for LogSinkSubscription {
    fn write_record(&self, opts: &FormatOpts, record: &log::Record<'_>) {
        self.log_sink.write_record(opts, record)
    }

    fn flush(&self) {
        self.log_sink.flush()
    }
}

type LogSinkContainer = BTreeMap<PathBuf, LogSinkSubscription>;

#[derive(Clone)]
pub struct MultiFileLogger {
    sinks: Arc<RwLock<LogSinkContainer>>,
}

fn log_path_for_dir(mut dir: PathBuf) -> PathBuf {
    dir.push("fuchsia-controller");
    dir.set_extension("log");
    dir
}

fn strict_log_dir(ctx: &EnvironmentContext) -> Result<Option<PathBuf>> {
    match ctx.query(LOG_DIR).level(Some(ConfigLevel::Runtime)).build().get::<PathBuf>(ctx) {
        Ok(dir) if dir.as_os_str().is_empty() => {
            anyhow::bail!("A strict context requires a non-empty `{LOG_DIR}` path");
        }
        Ok(dir) => Ok(Some(dir)),
        Err(ConfigError::KeyNotFound | ConfigError::NoValueSet(_)) => Ok(None),
        Err(e) => anyhow::bail!("Invalid `{LOG_DIR}` in strict context config: {e}"),
    }
}

fn log_dir(ctx: &EnvironmentContext) -> Result<PathBuf> {
    ctx.get(LOG_DIR).map_err(Into::into)
}

impl MultiFileLogger {
    pub fn new() -> Self {
        Self { sinks: Arc::default() }
    }

    pub fn add_log_output(&self, ctx: &EnvironmentContext) -> Result<Option<PathBuf>> {
        // DO NOT RUN THIS AFTER GETTING THE LOCK.
        let log_dir = if ctx.is_strict() {
            match strict_log_dir(ctx)? {
                Some(l) => l,
                // In strict mode, omitting `log.dir` is expected when file logging is unused.
                None => return Ok(None),
            }
        } else {
            match log_dir(ctx) {
                Ok(l) if l.as_os_str().is_empty() => {
                    anyhow::bail!("`{LOG_DIR}` path must not be empty");
                }
                Ok(l) => l,
                // If no log dir has been set then no logging will happen.
                Err(e) => {
                    eprintln!(">>> WARNING <<< logging is not enabled for this context: {e:?}");
                    return Ok(None);
                }
            }
        };
        let log_path = log_path_for_dir(log_dir.clone());
        // The above code queries the config, which logs, so do not use the config after acquiring
        // the lock, else it will deadlock.
        let mut sinks = self.sinks.write().unwrap_or_else(|e| e.into_inner());
        match sinks.entry(log_path.clone()) {
            Entry::Vacant(e) => {
                std::fs::create_dir_all(&log_dir)?;
                let mut options = OpenOptions::new();
                options.append(true).create(true);
                #[cfg(unix)]
                options.custom_flags(libc::O_NOFOLLOW);
                let log_file = options.open(&log_path).context("opening log file")?;
                let logger_impl = FfxLogSink::new(Arc::new(Mutex::new(log_file))).boxed();
                let logger = LogSinkSubscription::new(logger_impl, ctx);
                e.insert(logger);
            }
            Entry::Occupied(mut e) => {
                e.get_mut().subscribe();
            }
        }
        Ok(Some(log_path))
    }

    pub fn remove_log_output(&self, log_path: &Path) -> Result<()> {
        let mut sinks = self.sinks.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = sinks.get_mut(log_path) else {
            return Err(anyhow::anyhow!(
                "Attempted to remove non-existent logger for path {}",
                log_path.display()
            ));
        };
        if entry.unsubscribe() == 0 {
            sinks.remove(log_path);
        }
        Ok(())
    }
}

impl LogSinkTrait for MultiFileLogger {
    fn write_record(&self, opts: &FormatOpts, record: &log::Record<'_>) {
        let sinks = self.sinks.read().unwrap_or_else(|e| e.into_inner());
        for (_, sink) in sinks.iter() {
            sink.write_record(opts, record)
        }
    }

    fn flush(&self) {
        let sinks = self.sinks.read().unwrap_or_else(|e| e.into_inner());
        for (_, sink) in sinks.iter() {
            sink.flush()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffx_config::ConfigMap;
    use ffx_config::environment::ExecutableKind;
    use tempfile;

    impl MultiFileLogger {
        pub(crate) fn contains_path(&self, log_path: &Path) -> bool {
            self.sinks.read().unwrap_or_else(|e| e.into_inner()).contains_key(log_path)
        }
    }

    struct NothingLogger;

    impl LogSinkTrait for NothingLogger {
        fn write_record(&self, _opts: &FormatOpts, _record: &log::Record<'_>) {}
        fn flush(&self) {}
    }

    #[test]
    fn test_subscriber_subscribe() {
        let ctx = EnvironmentContext::strict(ExecutableKind::Test, ConfigMap::new()).unwrap();
        let mut sub = LogSinkSubscription::new(Box::new(NothingLogger), &ctx);
        assert_eq!(sub.subscribe(), 2);
        assert_eq!(sub.unsubscribe(), 1);
        assert_eq!(sub.unsubscribe(), 0);
        assert_eq!(sub.unsubscribe(), 0);
    }

    #[test]
    fn test_file_logger() {
        let log_dir = tempfile::tempdir().unwrap();
        let mut config = ConfigMap::new();
        config.insert(
            "log".to_string(),
            serde_json::json!({"dir": log_dir.path().display().to_string()}),
        );
        let ctx = EnvironmentContext::strict(ExecutableKind::Test, config).unwrap();
        let logger = MultiFileLogger::new();
        let log_path = logger.add_log_output(&ctx).unwrap().unwrap();
        assert_eq!(logger.sinks.read().unwrap().keys().len(), 1);
        let mut expect = PathBuf::from(log_dir.path());
        expect.push("fuchsia-controller");
        expect.set_extension("log");
        assert_eq!(log_path, expect);
        assert_eq!(logger.sinks.read().unwrap().keys().next().unwrap(), &expect);
        // Adding to the same path shouldn't add additional elements, only additional subscribers.
        let dup_log_path = logger.add_log_output(&ctx).unwrap().unwrap();
        assert_eq!(dup_log_path, expect);
        assert_eq!(logger.sinks.read().unwrap().keys().len(), 1);
        assert_eq!(logger.sinks.read().unwrap().keys().next().unwrap(), &expect);

        let other_log_dir = tempfile::tempdir().unwrap();
        let mut config = ConfigMap::new();
        config.insert(
            "log".to_string(),
            serde_json::json!({"dir": other_log_dir.path().display().to_string()}),
        );
        let other_ctx = EnvironmentContext::strict(ExecutableKind::Test, config).unwrap();
        let other_log_path = logger.add_log_output(&other_ctx).unwrap().unwrap();
        let mut expect = PathBuf::from(other_log_dir.path());
        expect.push("fuchsia-controller");
        expect.set_extension("log");
        assert_eq!(other_log_path, expect);
        assert_eq!(logger.sinks.read().unwrap().keys().len(), 2);
        assert_eq!(logger.sinks.read().unwrap().get_key_value(&expect).unwrap().0, &expect);
        logger.remove_log_output(&other_log_path).unwrap();
        assert_eq!(logger.sinks.read().unwrap().keys().len(), 1);
        assert!(logger.remove_log_output(&other_log_path).is_err());
        // Multiple removals necessary as there are multiple subscribers.
        logger.remove_log_output(&log_path).unwrap();
        assert_eq!(logger.sinks.read().unwrap().keys().len(), 1);
        logger.remove_log_output(&log_path).unwrap();
        assert_eq!(logger.sinks.read().unwrap().keys().len(), 0);
    }

    #[test]
    fn test_strict_context_without_log_dir_is_noop() {
        let ctx = EnvironmentContext::strict(ExecutableKind::Test, ConfigMap::new()).unwrap();
        let logger = MultiFileLogger::new();
        assert!(logger.add_log_output(&ctx).unwrap().is_none());
        assert!(logger.sinks.read().unwrap().is_empty());
    }

    #[test]
    fn test_strict_context_rejects_invalid_log_dir() {
        for invalid in
            [serde_json::json!(""), serde_json::json!(123), serde_json::json!("$SHARED_DATA/logs")]
        {
            let mut config = ConfigMap::new();
            config.insert("log".to_string(), serde_json::json!({"dir": invalid}));
            let ctx = EnvironmentContext::strict(ExecutableKind::Test, config).unwrap();
            let logger = MultiFileLogger::new();
            let err = logger.add_log_output(&ctx).unwrap_err();
            assert!(err.to_string().contains(LOG_DIR), "{invalid}: {err}");
            assert!(logger.sinks.read().unwrap().is_empty());
        }
    }

    #[test]
    fn test_non_strict_context_rejects_empty_log_dir() {
        let isolate_dir = tempfile::tempdir().unwrap();
        let mut config = ConfigMap::new();
        config.insert("log".to_string(), serde_json::json!({"dir": ""}));
        let ctx = EnvironmentContext::isolated(
            ExecutableKind::Test,
            isolate_dir.path().to_path_buf(),
            Default::default(),
            config,
            None,
            None,
            false,
        )
        .unwrap();
        let logger = MultiFileLogger::new();
        let err = logger.add_log_output(&ctx).unwrap_err();
        assert!(err.to_string().contains(LOG_DIR), "{err}");
        assert!(logger.sinks.read().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_log_file_rejects_symlink() {
        let log_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let target_file = target_dir.path().join("outside.log");
        std::fs::write(&target_file, b"").unwrap();
        std::os::unix::fs::symlink(&target_file, log_dir.path().join("fuchsia-controller.log"))
            .unwrap();

        let mut config = ConfigMap::new();
        config.insert(
            "log".to_string(),
            serde_json::json!({"dir": log_dir.path().display().to_string()}),
        );
        let ctx = EnvironmentContext::strict(ExecutableKind::Test, config).unwrap();
        let logger = MultiFileLogger::new();
        assert!(logger.add_log_output(&ctx).is_err());
        assert!(logger.sinks.read().unwrap().is_empty());
    }
}
