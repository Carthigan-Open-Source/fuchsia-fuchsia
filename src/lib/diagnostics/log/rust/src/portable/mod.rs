// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be found in the LICENSE file.

use crate::{PublishOptions, Severity};
use fidl_fuchsia_diagnostics_types_common as fdiagnostics;
use fuchsia_sync::Mutex;
use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Write;
use std::marker::PhantomData;
use std::sync::{Arc, Once};
use std::time::SystemTime;
use thiserror::Error;

/// Tag derived from metadata.
///
/// Unlike tags, metatags are not represented as strings and instead must be resolved from event
/// metadata. This means that they may resolve to different text for different events.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Metatag {
    /// The location of a span or event.
    ///
    /// The target is typically a module path, but this can be configured by a particular span or
    /// event when it is constructed.
    Target,
}

/// Errors arising while forwarding a diagnostics stream to the environment.
#[derive(Debug, Error)]
pub enum PublishError {
    // Empty for future extensibility.
}

/// Options to configure a `Publisher`.
pub struct PublisherOptions<'t> {
    pub(crate) interest: fdiagnostics::Interest,
    pub(crate) metatags: HashSet<Metatag>,
    pub(crate) tags: &'t [&'t str],
    // Just for compatibility with the fuchsia struct which needs a lifetime.
    _lifetime: PhantomData<&'t ()>,
}

impl Default for PublisherOptions<'_> {
    fn default() -> Self {
        Self {
            interest: fdiagnostics::Interest::default(),
            metatags: HashSet::new(),
            tags: &[],
            _lifetime: PhantomData,
        }
    }
}

impl Default for PublishOptions<'static> {
    fn default() -> Self {
        Self {
            publisher: PublisherOptions::default(),
            install_panic_hook: true,
            panic_prefix: None,
        }
    }
}

thread_local! {
    /// How the logs of this thread are formatted, if a test has set that up. See
    /// `initialize_for_test`.
    static THREAD_FORMAT: RefCell<Option<Arc<FormatOpts>>> = const { RefCell::new(None) };
}

/// Initializes logging. This should be called only once.
pub fn initialize(opts: PublishOptions<'_>) -> Result<(), PublishError> {
    install(create_logger(&opts, std::io::stderr()), &opts);
    Ok(())
}

/// Makes `logger` the logger of the process, with the minimum severity of `opts`. Only the first
/// call has an effect.
fn install(logger: HostLogger<std::io::Stderr>, opts: &PublishOptions<'_>) {
    static START: Once = Once::new();
    START.call_once(|| {
        log::set_boxed_logger(Box::new(logger)).expect("set logger");
        log::set_max_level(minimum_severity(opts));
        if opts.install_panic_hook {
            crate::install_panic_hook(opts.panic_prefix);
        }
    });
}

fn minimum_severity(opts: &PublishOptions<'_>) -> log::LevelFilter {
    let severity: Severity =
        opts.publisher.interest.min_severity.unwrap_or(fdiagnostics::Severity::Info).into();
    severity.into()
}

/// Initializes logging for a test on host: the calling thread logs with the tags of `opts`.
///
/// The tests of a host test binary run in one process, each on its own threads, so the tags of
/// a test can't be those of the process's logger. The threads of executors created by the calling
/// thread log with the same tags if [`inherit_thread_format`] has been registered with the
/// executor library. All other threads log with the tags given to [`initialize`] or, if that was
/// not called, without tags.
///
/// The minimum severity remains that of the process. This sets it to that of `opts` if logging
/// had not been initialized, and otherwise only makes it more verbose: making it less verbose
/// would drop logs that another test has asked for.
///
/// Create a [`ThreadFormatScope`] first to have the thread's previous tags restored later.
#[doc(hidden)]
pub fn initialize_for_test(opts: PublishOptions<'_>) {
    static RAISE_MAX_LEVEL: Mutex<()> = Mutex::new(());

    install(create_logger(&PublishOptions::default(), std::io::stderr()), &opts);
    {
        let _guard = RAISE_MAX_LEVEL.lock();
        let severity = minimum_severity(&opts);
        if severity > log::max_level() {
            log::set_max_level(severity);
        }
    }
    set_thread_format(Some(Arc::new(FormatOpts::new(&opts))));
}

/// Returns a function that makes the thread it is called on log with the tags of the thread that
/// called `inherit_thread_format`. Returns `None` if the calling thread has no tags of its own.
///
/// Executors call this when they are created and call the returned function on each thread that
/// they create, which is how all of a test's threads get to log with the test's tags.
#[doc(hidden)]
pub fn inherit_thread_format() -> Option<Box<dyn Fn() + Send + Sync>> {
    let format = thread_format()?;
    Some(Box::new(move || set_thread_format(Some(Arc::clone(&format)))))
}

/// Restores, when dropped, the tags that the calling thread had when this was created.
#[doc(hidden)]
pub struct ThreadFormatScope {
    previous: Option<Arc<FormatOpts>>,
    // This must be dropped on the thread that created it.
    _not_send: PhantomData<*const ()>,
}

impl ThreadFormatScope {
    /// Remembers the calling thread's tags.
    pub fn new() -> Self {
        Self { previous: thread_format(), _not_send: PhantomData }
    }
}

impl Default for ThreadFormatScope {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ThreadFormatScope {
    fn drop(&mut self) {
        set_thread_format(self.previous.take());
    }
}

/// Returns how the logs of the calling thread are formatted, if a test has set that up.
fn thread_format() -> Option<Arc<FormatOpts>> {
    // `try_with` because this can be called while the thread's locals are being destroyed, for
    // example by a destructor that logs. The thread logs as the rest of the process by then.
    THREAD_FORMAT.try_with(|format| format.borrow().clone()).ok().flatten()
}

/// Sets how the logs of the calling thread are formatted.
fn set_thread_format(format: Option<Arc<FormatOpts>>) {
    // `try_with` for the same reason as in `thread_format`. There is nothing to set by then.
    let _ = THREAD_FORMAT.try_with(|current| current.replace(format));
}

pub(crate) struct HostLogger<W> {
    writable: Mutex<W>,
    format: FormatOpts,
}

impl<W: Write + Send + 'static> HostLogger<W> {
    /// Constructs a new `HostLogger` with a minimum severity configured.
    fn new(writer: W, format: FormatOpts) -> Self
    where
        W: Write + Send + 'static,
    {
        Self { writable: Mutex::new(writer), format }
    }
}

impl<W: Write + Send + 'static> log::Log for HostLogger<W> {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            // The threads of a test log with the tags of that test. See `initialize_for_test`.
            let thread_format = thread_format();
            let format = thread_format.as_deref().unwrap_or(&self.format);
            let mut writer = self.writable.lock();
            let _ =
                write!(writer, "{}", chrono::DateTime::<chrono::Local>::from(SystemTime::now()));
            let _ = write!(writer, " {} ", record.metadata().level());

            if !format.tags.is_empty() {
                let _ = write!(writer, "[{}] ", format.tags.join(", "));
            }

            if format.display_module_path {
                let _ = write!(writer, "{}: ", record.metadata().target());
            }

            let _ = write!(writer, "{}", record.args());
            let mut visitor = StringVisitor(&mut *writer);
            let _ = record.key_values().visit(&mut visitor);

            let _ = writeln!(writer);
        }
    }

    fn flush(&self) {
        let _ = self.writable.lock().flush();
    }
}

struct StringVisitor<'a, W>(&'a mut W);

impl<W: Write> log::kv::VisitSource<'_> for StringVisitor<'_, W> {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'_>,
        value: log::kv::Value<'_>,
    ) -> Result<(), log::kv::Error> {
        value.visit(StringValueVisitor { buf: self.0, key: key.as_str() })
    }
}

struct StringValueVisitor<'a, W> {
    buf: &'a mut W,
    key: &'a str,
}

impl<W: Write> log::kv::VisitValue<'_> for StringValueVisitor<'_, W> {
    fn visit_any(&mut self, value: log::kv::Value<'_>) -> Result<(), log::kv::Error> {
        write!(self.buf, " {}={}", self.key, value).expect("writing into strings does not fail");
        Ok(())
    }
}

/// Sets the global minimum log severity.
/// IMPORTANT: this function can panic if `initialize` wasn't called before.
pub fn set_minimum_severity(severity: impl Into<log::LevelFilter>) {
    log::set_max_level(severity.into());
}

fn create_logger<W>(opts: &PublishOptions<'_>, w: W) -> HostLogger<W>
where
    W: Write + Send + 'static,
{
    HostLogger::new(w, FormatOpts::new(opts))
}

/// Implements a compact formatter which also knows about tags.
struct FormatOpts {
    tags: Vec<String>,
    display_module_path: bool,
}

impl FormatOpts {
    fn new(opts: &PublishOptions<'_>) -> Self {
        Self {
            tags: opts.publisher.tags.iter().map(|s| s.to_string()).collect(),
            display_module_path: opts.publisher.metatags.contains(&Metatag::Target),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuchsia_sync::Mutex;
    use log::{error, info, warn};
    use regex::Regex;
    use std::io;
    use std::sync::{Arc, Barrier, LazyLock};

    struct MockWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for MockWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.lock().flush()
        }
    }

    static LOGGER: LazyLock<TestLogger> = LazyLock::new(|| {
        let this = TestLogger { inner: Arc::new(Mutex::new(None)) };
        log::set_boxed_logger(Box::new(this.clone())).expect("set logger");
        log::set_max_level(log::LevelFilter::Info);
        this
    });

    #[derive(Clone)]
    struct TestLogger {
        inner: Arc<Mutex<Option<HostLogger<MockWriter>>>>,
    }

    impl TestLogger {
        fn replace(&self, logger: HostLogger<MockWriter>) {
            LOGGER.inner.lock().replace(logger);
        }
    }

    impl log::Log for TestLogger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            let guard = self.inner.lock();
            guard.as_ref().unwrap().enabled(metadata)
        }

        fn log(&self, record: &log::Record<'_>) {
            let guard = self.inner.lock();
            guard.as_ref().unwrap().log(record);
        }

        fn flush(&self) {
            let guard = self.inner.lock();
            guard.as_ref().unwrap().flush();
        }
    }

    #[test]
    fn minimal_logging() {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let buf = buffer.clone();
        LOGGER.replace(create_logger(&PublishOptions::default(), MockWriter(buf.clone())));
        info!(key = 2; "this is a test");
        let buf = buffer.lock();
        let re = Regex::new(".+INFO this is a test key=2\n$").unwrap();
        let result = std::str::from_utf8(buf.as_slice()).unwrap();
        assert!(re.is_match(result), "got: {:?}", result);
    }

    #[test]
    fn supports_tags() {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let buf = buffer.clone();
        LOGGER.replace(create_logger(
            &PublishOptions::default().tags(&["hello", "fuchsia"]),
            MockWriter(buf.clone()),
        ));
        info!(key = 2; "this is a test");
        let buf = buffer.lock();
        let re = Regex::new(".+ INFO \\[hello, fuchsia\\] this is a test key=2\n$").unwrap();
        let result = std::str::from_utf8(buf.as_slice()).unwrap();
        assert!(re.is_match(result), "got: {:?}", result);
    }

    #[test]
    fn supports_module_path() {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let buf = buffer.clone();
        LOGGER.replace(create_logger(
            &PublishOptions::default().enable_metatag(Metatag::Target),
            MockWriter(buf.clone()),
        ));
        warn!(key = 2; "this is a test");
        let buf = buffer.lock();
        let re =
            Regex::new(".+WARN diagnostics_log_lib_test::portable::tests: this is a test key=2\n$")
                .unwrap();
        let result = std::str::from_utf8(buf.as_slice()).unwrap();
        assert!(re.is_match(result), "got: {:?}", result);
    }

    #[test]
    fn full_logging() {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let buf = buffer.clone();
        LOGGER.replace(create_logger(
            &PublishOptions::default().enable_metatag(Metatag::Target).tags(&["hello", "fuchsia"]),
            MockWriter(buf.clone()),
        ));

        error!(key = 2; "this is a test");
        let buf = buffer.lock();
        let re = Regex::new(concat!(
            ".+ERROR \\[hello, fuchsia\\] diagnostics_log_lib_test::portable::tests: ",
            "this is a test key=2\n$"
        ))
        .unwrap();
        let result = std::str::from_utf8(buf.as_slice()).unwrap();
        assert!(re.is_match(result), "got: {:?}", result);
    }

    /// Replaces the logger with one that has the options `opts`, and returns what it writes.
    fn replace_logger(opts: &PublishOptions<'_>) -> Arc<Mutex<Vec<u8>>> {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        LOGGER.replace(create_logger(opts, MockWriter(buffer.clone())));
        buffer
    }

    fn lines(buffer: &Mutex<Vec<u8>>) -> Vec<String> {
        std::str::from_utf8(buffer.lock().as_slice()).unwrap().lines().map(String::from).collect()
    }

    /// Makes the calling thread log with the tags of `opts`, as `initialize_for_test` does. The
    /// tests can't call that: it installs the logger of the process, and they have `LOGGER`.
    fn set_format(opts: &PublishOptions<'_>) -> ThreadFormatScope {
        let scope = ThreadFormatScope::new();
        set_thread_format(Some(Arc::new(FormatOpts::new(opts))));
        scope
    }

    #[test]
    fn threads_log_with_their_own_tags() {
        // The last thread is not given tags, so it logs with those of the logger.
        const NAMES: [&str; 3] = ["first", "second", "process"];
        const MESSAGES: usize = 100;
        let buffer = replace_logger(&PublishOptions::default().tags(&["process"]));
        let barrier = Barrier::new(NAMES.len());
        std::thread::scope(|s| {
            for name in NAMES {
                let barrier = &barrier;
                s.spawn(move || {
                    let _scope = (name != "process")
                        .then(|| set_format(&PublishOptions::default().tags(&[name])));
                    barrier.wait();
                    for _ in 0..MESSAGES {
                        info!("from {name}");
                    }
                });
            }
        });
        let lines = lines(&buffer);
        assert_eq!(lines.len(), NAMES.len() * MESSAGES);
        for name in NAMES {
            let expected = format!(" INFO [{name}] from {name}");
            let count = lines.iter().filter(|line| line.ends_with(&expected)).count();
            assert_eq!(count, MESSAGES, "{name}");
        }
    }

    #[test]
    fn scope_restores_previous_format() {
        let buffer = replace_logger(&PublishOptions::default());
        let outer = set_format(&PublishOptions::default().tags(&["outer"]));
        {
            let _inner = set_format(
                &PublishOptions::default().tags(&["inner"]).enable_metatag(Metatag::Target),
            );
            info!("in the inner scope");
        }
        info!("in the outer scope");
        drop(outer);
        info!("outside the scopes");

        let lines = lines(&buffer);
        assert_eq!(lines.len(), 3);
        assert!(
            lines[0].ends_with(concat!(
                " INFO [inner] diagnostics_log_lib_test::portable::tests: ",
                "in the inner scope"
            )),
            "{}",
            lines[0]
        );
        assert!(lines[1].ends_with(" INFO [outer] in the outer scope"), "{}", lines[1]);
        assert!(lines[2].ends_with(" INFO outside the scopes"), "{}", lines[2]);
    }

    #[test]
    fn other_threads_can_inherit_format() {
        assert!(inherit_thread_format().is_none());

        let buffer = replace_logger(&PublishOptions::default());
        let _scope = set_format(&PublishOptions::default().tags(&["parent"]));
        let inherit = inherit_thread_format().expect("this thread has tags");
        std::thread::spawn(move || {
            info!("before inheriting");
            inherit();
            info!("after inheriting");
        })
        .join()
        .unwrap();

        let lines = lines(&buffer);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with(" INFO before inheriting"), "{}", lines[0]);
        assert!(lines[1].ends_with(" INFO [parent] after inheriting"), "{}", lines[1]);
    }
}
