// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared helpers for the `sysmem-test-v1` and `sysmem-test-v2` black-box integration suites.

mod death;
mod secure_vmo_read_tester;

use fidl_fuchsia_sysinfo as fsysinfo;
use fuchsia_component::client::connect_to_protocol_sync;
use fuchsia_sync::{Mutex, MutexGuard};
use std::sync::LazyLock;

pub use secure_vmo_read_tester::SecureVmoReadTester;

/// Timing and failure mode for `attach_token_succeeds_v{1,2}` tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachTiming {
    AfterAllocation,
    BeforeAllocation,
    BeforeAllocationFailEarly,
}

/// Descriptor for a single test function in a standalone `bootfs_test` binary.
///
/// Bringup `runtests` invokes `/boot/test/sysmem-v{1,2}` directly without `rust_test_runner`.
/// Under `-Cpanic=abort -Zpanic_abort_tests`, a `rustc_test` binary enters `libtest`'s
/// `RunStrategy::SpawnPrimary` and attempts to spawn concurrent child processes from `/boot`,
/// which both bypasses in-process serialization and fails with `ZX_ERR_ACCESS_DENIED` under
/// `runtests -o` (where `/boot` is mounted without `kPermExecutable`). Compiling the bootfs
/// binaries with `rustc_binary` and running [`run_bootfs_test_suite`] executes all tests
/// sequentially in-process with zero child process spawning.
#[derive(Clone, Copy, Debug)]
pub struct BootfsTest {
    pub name: &'static str,
    pub run: fn(),
    pub ignored: bool,
}

/// Builds a `&'static [BootfsTest]` slice from a list of `pub(crate) fn` test identifiers
/// (with optional `test_fn[ignored]` marker for `#[ignore]` tests).
#[macro_export]
macro_rules! bootfs_tests {
    (@ignored) => {
        false
    };
    (@ignored ignored) => {
        true
    };
    ($($test_fn:ident $([$ignored:ident])?),* $(,)?) => {
        &[
            $(
                $crate::BootfsTest {
                    name: stringify!($test_fn),
                    run: $test_fn,
                    ignored: $crate::bootfs_tests!(@ignored $($ignored)?),
                },
            )*
        ]
    };
}

static CURRENT_TEST_NAME: Mutex<Option<&'static str>> = Mutex::new(None);

struct CurrentTestNameGuard {
    prev: Option<&'static str>,
}

impl CurrentTestNameGuard {
    fn set(name: &'static str) -> Self {
        let prev = std::mem::replace(&mut *CURRENT_TEST_NAME.lock(), Some(name));
        Self { prev }
    }
}

impl Drop for CurrentTestNameGuard {
    fn drop(&mut self) {
        *CURRENT_TEST_NAME.lock() = self.prev;
    }
}

/// Runs `suites` sequentially in-process for a standalone `bootfs_test` binary, honoring optional
/// CLI filter substrings (`std::env::args().skip(1)`) without spawning child processes.
pub fn run_bootfs_test_suite(suite_name: &str, suites: &[&[BootfsTest]]) {
    let args: Vec<String> =
        if cfg!(test) { Vec::new() } else { std::env::args().skip(1).collect() };
    run_bootfs_test_suite_with_args(suite_name, suites, &args);
}

fn run_bootfs_test_suite_with_args(suite_name: &str, suites: &[&[BootfsTest]], args: &[String]) {
    let mut filters: Vec<&str> = Vec::new();
    let mut include_ignored = false;
    let mut after_double_dash = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if after_double_dash {
            filters.push(arg.as_str());
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
        } else if arg == "--ignored" || arg == "--include-ignored" {
            include_ignored = true;
        } else if let Some(pat) =
            arg.strip_prefix("--test-filter=").or_else(|| arg.strip_prefix("--gtest_filter="))
        {
            filters.push(pat);
        } else if arg == "--test-filter" || arg == "--gtest_filter" {
            if let Some(pat) = iter.next() {
                filters.push(pat.as_str());
            }
        } else if !arg.starts_with('-') {
            filters.push(arg.as_str());
        }
    }

    let suite_start = zx::MonotonicInstant::get();
    println!("[==========] Running {suite_name}");
    let mut passed = 0usize;
    let mut skipped = 0usize;
    for suite in suites {
        for test in *suite {
            if !filters.is_empty() && !filters.iter().any(|f| test.name.contains(f)) {
                continue;
            }
            if test.ignored && !include_ignored {
                println!("[  SKIPPED ] {}", test.name);
                skipped += 1;
                continue;
            }
            println!("[ RUN      ] {}", test.name);
            let test_start = zx::MonotonicInstant::get();
            {
                let _name_guard = CurrentTestNameGuard::set(test.name);
                (test.run)();
            }
            let elapsed_ms = (zx::MonotonicInstant::get() - test_start).into_millis();
            println!("[       OK ] {} ({elapsed_ms} ms)", test.name);
            passed += 1;
        }
    }
    let suite_ms = (zx::MonotonicInstant::get() - suite_start).into_millis();
    println!(
        "[==========] {passed} passed, {skipped} skipped ({suite_ms} ms total) in {suite_name}"
    );
}

/// Serializes integration test execution within a single test binary process.
///
/// The sysmem integration tests connect to the real platform `/bootstrap/sysmem` component and
/// exercise shared global resources (such as contiguous/protected memory pool recycling and large
/// allocation watermarks). Packaged test components set `test_specs = { parallel = 1 }` in
/// `BUILD.gn`, and holding this lock ensures in-process multi-test runs also execute tests
/// serially without contending on global sysmem pools.
static SERIAL_TEST_MUTEX: Mutex<()> = Mutex::new(());

/// Acquires the process-wide integration test serialization lock.
///
/// Callers must hold this guard on the test thread and must never acquire it inside
/// `death::assert_death`, because a thread terminated via `ZX_EXCEPTION_STATE_THREAD_EXIT` skips
/// destructors and would permanently leak the mutex.
pub fn serial_test_lock() -> MutexGuard<'static, ()> {
    SERIAL_TEST_MUTEX.lock()
}

/// Returns the current test name (truncated to at most 64 UTF-8 bytes) to send to sysmem via
/// `SetDebugClientInfo` to identify the client.
///
/// Under [`run_bootfs_test_suite`], `CURRENT_TEST_NAME` holds the active `BootfsTest` name. Under
/// Fuchsia's `rust_test_runner` with `-Zpanic_abort_tests`, the runner launches one subprocess per
/// test via `__RUST_TEST_INVOKE` on the `"main"` thread. Under direct `libtest` execution, each
/// test runs on a thread named after the test.
pub fn current_test_name() -> String {
    let bootfs_name =
        (*CURRENT_TEST_NAME.lock()).filter(|name| !name.is_empty()).map(str::to_string);
    let raw = bootfs_name
        .or_else(|| std::env::var("__RUST_TEST_INVOKE").ok().filter(|name| !name.is_empty()))
        .or_else(|| {
            std::thread::current()
                .name()
                .filter(|name| !name.is_empty() && *name != "main")
                .map(str::to_string)
        })
        .or_else(|| std::env::args().skip(1).find(|arg| !arg.starts_with('-')))
        .unwrap_or_else(|| "sysmem-test".to_string());
    if raw.len() <= 64 {
        raw
    } else {
        let mut end = 64;
        while !raw.is_char_boundary(end) {
            end -= 1;
        }
        raw[..end].to_string()
    }
}

/// Returns the related kernel object ID (peer koid) of `handle`.
pub fn get_related_koid(handle: zx::HandleRef<'_>) -> zx::Koid {
    handle.basic_info().expect("get_related_koid basic_info failed").related_koid
}

/// Queries and caches the board name from `fuchsia.sysinfo/SysInfo`.
fn get_board_name() -> &'static str {
    static BOARD_NAME: LazyLock<String> = LazyLock::new(|| {
        let sysinfo = connect_to_protocol_sync::<fsysinfo::SysInfoMarker>()
            .expect("connect to fuchsia.sysinfo.SysInfo");
        let (status, name) = sysinfo
            .get_board_name(zx::MonotonicInstant::INFINITE)
            .expect("SysInfo.GetBoardName FIDL call");
        zx::Status::ok(status).expect("SysInfo.GetBoardName status");
        let name = name.expect("SysInfo.GetBoardName missing name");
        println!("\nFound board {name}");
        name
    });
    BOARD_NAME.as_str()
}

fn is_board_astro() -> bool {
    get_board_name() == "astro"
}

fn is_board_sherlock() -> bool {
    get_board_name() == "sherlock"
}

fn is_board_luis() -> bool {
    get_board_name() == "luis"
}

fn is_board_nelson() -> bool {
    get_board_name() == "nelson"
}

pub fn is_board_with_amlogic_secure() -> bool {
    is_board_astro() || is_board_sherlock() || is_board_luis() || is_board_nelson()
}

pub fn is_board_with_amlogic_secure_vdec() -> bool {
    is_board_with_amlogic_secure()
}

pub fn nanosleep_duration(duration: zx::MonotonicDuration) {
    zx::MonotonicInstant::after(duration).sleep();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static ALPHA_CALLS: AtomicUsize = AtomicUsize::new(0);
    static BETA_CALLS: AtomicUsize = AtomicUsize::new(0);
    static IGNORED_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn sample_alpha_test() {
        assert_eq!(current_test_name(), "sample_alpha_test");
        ALPHA_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    fn sample_beta_test() {
        assert_eq!(current_test_name(), "sample_beta_test");
        BETA_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    fn sample_ignored_test() {
        assert_eq!(current_test_name(), "sample_ignored_test");
        IGNORED_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    const SAMPLE_SUITE_A: &[BootfsTest] = bootfs_tests![sample_alpha_test];
    const SAMPLE_SUITE_B: &[BootfsTest] =
        bootfs_tests![sample_beta_test, sample_ignored_test[ignored]];

    #[test]
    fn bootfs_runner_executes_tests_sets_name_and_skips_ignored() {
        let _lock = serial_test_lock();
        ALPHA_CALLS.store(0, Ordering::SeqCst);
        BETA_CALLS.store(0, Ordering::SeqCst);
        IGNORED_CALLS.store(0, Ordering::SeqCst);

        let outer_name = current_test_name();
        run_bootfs_test_suite("sample-bootfs-suite", &[SAMPLE_SUITE_A, SAMPLE_SUITE_B]);
        assert_eq!(current_test_name(), outer_name);
        assert_eq!(ALPHA_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(BETA_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(IGNORED_CALLS.load(Ordering::SeqCst), 0);

        // Verify substring filtering and `--ignored` handling.
        run_bootfs_test_suite_with_args(
            "sample-bootfs-suite",
            &[SAMPLE_SUITE_A, SAMPLE_SUITE_B],
            &["--nocapture".to_string(), "beta".to_string()],
        );
        assert_eq!(ALPHA_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(BETA_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(IGNORED_CALLS.load(Ordering::SeqCst), 0);

        run_bootfs_test_suite_with_args(
            "sample-bootfs-suite",
            &[SAMPLE_SUITE_A, SAMPLE_SUITE_B],
            &["--ignored".to_string(), "ignored".to_string()],
        );
        assert_eq!(ALPHA_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(BETA_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(IGNORED_CALLS.load(Ordering::SeqCst), 1);

        // Verify `--include-ignored` runs both normal and ignored tests.
        run_bootfs_test_suite_with_args(
            "sample-bootfs-suite",
            &[SAMPLE_SUITE_A, SAMPLE_SUITE_B],
            &["--include-ignored".to_string()],
        );
        assert_eq!(ALPHA_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(BETA_CALLS.load(Ordering::SeqCst), 3);
        assert_eq!(IGNORED_CALLS.load(Ordering::SeqCst), 2);

        // Verify `--test-filter=<pat>` and `--gtest_filter=<pat>`.
        run_bootfs_test_suite_with_args(
            "sample-bootfs-suite",
            &[SAMPLE_SUITE_A, SAMPLE_SUITE_B],
            &["--test-filter=alpha".to_string()],
        );
        assert_eq!(ALPHA_CALLS.load(Ordering::SeqCst), 3);
        assert_eq!(BETA_CALLS.load(Ordering::SeqCst), 3);
        assert_eq!(IGNORED_CALLS.load(Ordering::SeqCst), 2);

        run_bootfs_test_suite_with_args(
            "sample-bootfs-suite",
            &[SAMPLE_SUITE_A, SAMPLE_SUITE_B],
            &["--gtest_filter=beta".to_string()],
        );
        assert_eq!(ALPHA_CALLS.load(Ordering::SeqCst), 3);
        assert_eq!(BETA_CALLS.load(Ordering::SeqCst), 4);
        assert_eq!(IGNORED_CALLS.load(Ordering::SeqCst), 2);

        // Verify two-argument `--test-filter <pat>` and `--gtest_filter <pat>`.
        run_bootfs_test_suite_with_args(
            "sample-bootfs-suite",
            &[SAMPLE_SUITE_A, SAMPLE_SUITE_B],
            &["--test-filter".to_string(), "alpha".to_string()],
        );
        assert_eq!(ALPHA_CALLS.load(Ordering::SeqCst), 4);
        assert_eq!(BETA_CALLS.load(Ordering::SeqCst), 4);
        assert_eq!(IGNORED_CALLS.load(Ordering::SeqCst), 2);

        run_bootfs_test_suite_with_args(
            "sample-bootfs-suite",
            &[SAMPLE_SUITE_A, SAMPLE_SUITE_B],
            &["--gtest_filter".to_string(), "beta".to_string()],
        );
        assert_eq!(ALPHA_CALLS.load(Ordering::SeqCst), 4);
        assert_eq!(BETA_CALLS.load(Ordering::SeqCst), 5);
        assert_eq!(IGNORED_CALLS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn bootfs_runner_double_dash_treats_flag_like_arg_as_filter() {
        let _lock = serial_test_lock();
        static NON_IGNORED_FLAG_CALLS: AtomicUsize = AtomicUsize::new(0);
        static IGNORED_FLAG_CALLS: AtomicUsize = AtomicUsize::new(0);
        NON_IGNORED_FLAG_CALLS.store(0, Ordering::SeqCst);
        IGNORED_FLAG_CALLS.store(0, Ordering::SeqCst);

        fn non_ignored_flag_test() {
            NON_IGNORED_FLAG_CALLS.fetch_add(1, Ordering::SeqCst);
        }
        fn ignored_flag_test() {
            IGNORED_FLAG_CALLS.fetch_add(1, Ordering::SeqCst);
        }

        const FLAG_SUITE: &[BootfsTest] = &[
            BootfsTest {
                name: "test_with_--ignored_flag",
                run: non_ignored_flag_test,
                ignored: false,
            },
            BootfsTest {
                name: "ignored_with_--ignored_flag",
                run: ignored_flag_test,
                ignored: true,
            },
        ];

        // After `--`, `"--ignored"` must act as a literal filter, not `include_ignored = true`.
        run_bootfs_test_suite_with_args(
            "flag-filter-suite",
            &[SAMPLE_SUITE_A, FLAG_SUITE],
            &["--".to_string(), "--ignored".to_string()],
        );
        assert_eq!(NON_IGNORED_FLAG_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(IGNORED_FLAG_CALLS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn current_test_name_visible_on_scoped_worker_threads() {
        let _lock = serial_test_lock();
        let _guard = CurrentTestNameGuard::set("scoped_worker_test");
        std::thread::scope(|s| {
            let worker_name = s.spawn(current_test_name).join().expect("worker join");
            assert_eq!(worker_name, "scoped_worker_test");
        });
    }

    #[test]
    fn current_test_name_truncates_at_utf8_boundary_within_64_bytes() {
        let _lock = serial_test_lock();

        // 63 ASCII 'a' bytes + 2-byte 'é' (65 bytes total) -> truncated to 63 bytes.
        const NAME_TWO_BYTE: &str =
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaé";
        assert_eq!(NAME_TWO_BYTE.len(), 65);
        {
            let _guard = CurrentTestNameGuard::set(NAME_TWO_BYTE);
            let truncated = current_test_name();
            assert_eq!(truncated.len(), 63);
            assert_eq!(truncated, &NAME_TWO_BYTE[..63]);
        }

        // 62 ASCII 'a' bytes + 3-byte '€' (65 bytes total) -> truncated to 62 bytes.
        const NAME_THREE_BYTE: &str =
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa€";
        assert_eq!(NAME_THREE_BYTE.len(), 65);
        {
            let _guard = CurrentTestNameGuard::set(NAME_THREE_BYTE);
            let truncated = current_test_name();
            assert_eq!(truncated.len(), 62);
            assert_eq!(truncated, &NAME_THREE_BYTE[..62]);
        }
    }
}
