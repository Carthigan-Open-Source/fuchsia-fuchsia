// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon thread-exception death test harness for asserting hardware faults (such as page faults
//! when reading from protected/unmapped memory) or explicit panics without terminating the test
//! process.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use zx::{Task as _, WaitAsyncOpts};

const PORT_KEY_EXCEPTION: u64 = 1;
const PORT_KEY_TERMINATED: u64 = 2;

/// Stack size for the dedicated death-test thread (64 KiB instead of the 2 MiB default, avoiding
/// large cumulative address-space/memory overhead when a stress test faults ~100+ threads).
const DEATH_TEST_STACK_SIZE: usize = 64 * 1024;

/// Runs `statement` on a dedicated Zircon thread with a thread-level exception channel attached,
/// and asserts that `statement` either triggers a Zircon architectural exception (e.g.
/// `ZX_EXCP_FATAL_PAGE_FAULT`) or panics.
///
/// If an architectural exception occurs, the exception state is set to
/// `ZX_EXCEPTION_STATE_THREAD_EXIT` so only the helper thread terminates cleanly while the test
/// process continues running.
///
/// # Invariants & Caveats
/// - Fuchsia target binaries build with `-Cpanic=abort`, so a Rust `panic!()` inside `statement`
///   traps via `abort()` (`ud2`/`brk`) and is handled through `PORT_KEY_EXCEPTION` rather than
///   `std::panic::catch_unwind` (the `panicked` flag only triggers under `panic=unwind`).
/// - Exiting the helper thread via `ZX_EXCEPTION_STATE_THREAD_EXIT` bypasses all stack unwinding
///   and `Drop` implementations on that thread, leaking captured handles/`Arc` references and
///   leaving any acquired mutexes permanently locked. Callers must not acquire mutexes (such as
///   [`crate::serial_test_lock`]) or rely on destructors inside `statement`.
pub(crate) fn assert_death<F>(statement: F)
where
    F: FnOnce() + Send + 'static,
{
    assert!(
        run_death_check(statement),
        "expected statement to die via exception or panic, but it completed normally"
    );
}

#[cfg(not(any(feature = "variant_asan", feature = "variant_hwasan")))]
fn suppress_lsan_for_death_test() {}

#[cfg(any(feature = "variant_asan", feature = "variant_hwasan"))]
fn suppress_lsan_for_death_test() {
    unsafe extern "C" {
        fn __lsan_do_leak_check();
        fn __lsan_disable();
    }
    // `ZX_EXCEPTION_STATE_THREAD_EXIT` terminates the helper thread without running Rust or
    // pthread cleanup, intentionally leaking `std::thread` metadata, `__cxa_thread_atexit_impl`
    // nodes, and captured `Arc`s. Run the process leak check now (before spawning the death-test
    // thread) so real pre-existing leaks are still caught while the end-of-process leak check is
    // skipped.
    // SAFETY: Standard LeakSanitizer C interface symbols provided by the asan/hwasan runtime.
    unsafe {
        __lsan_do_leak_check();
        __lsan_disable();
    }
}

fn run_death_check<F>(statement: F) -> bool
where
    F: FnOnce() + Send + 'static,
{
    suppress_lsan_for_death_test();

    let port = zx::Port::create();
    let completed_normally = Arc::new(AtomicBool::new(false));
    let panicked = Arc::new(AtomicBool::new(false));
    let completed_for_thread = Arc::clone(&completed_normally);
    let panicked_for_thread = Arc::clone(&panicked);

    let (ready_tx, ready_rx) = mpsc::sync_channel::<(zx::Thread, zx::Channel)>(1);
    let (go_tx, go_rx) = mpsc::sync_channel::<()>(1);

    // Note: Do not join this `JoinHandle` unless `completed_normally` is `true`: if the thread
    // exits via `ZX_EXCEPTION_STATE_THREAD_EXIT` (or direct `zx_thread_exit`), the kernel
    // terminates the thread directly without running pthread exit handshakes (joining would hang,
    // so the pthread metadata leaks until process exit); instead we wait on `ZX_THREAD_TERMINATED`
    // via the duplicated `zx::Thread` handle on the main thread's `zx::Port`.
    let join_handle = std::thread::Builder::new()
        .name("sysmem-death-test".to_string())
        .stack_size(DEATH_TEST_STACK_SIZE)
        .spawn(move || {
            let (thread_dup, exc_channel) = fuchsia_runtime::with_thread_self(|thread| {
                let dup = thread
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .expect("duplicate death-test thread handle");
                let exc = thread
                    .create_exception_channel()
                    .expect("create death-test thread exception channel");
                (dup, exc)
            });

            ready_tx.send((thread_dup, exc_channel)).expect("send thread handles to main thread");
            drop(ready_tx);
            // Wait until the main thread has registered `wait_async` on both handles before
            // executing `statement`. Drop `go_rx` before running `statement` so the faulting
            // thread holds zero Zircon handles of its own when `ZX_EXCEPTION_STATE_THREAD_EXIT`
            // skips stack unwinding.
            go_rx.recv().expect("receive start signal from main thread");
            drop(go_rx);

            let did_panic =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(statement)).is_err();
            panicked_for_thread.store(did_panic, Ordering::SeqCst);
            completed_for_thread.store(true, Ordering::SeqCst);
        })
        .expect("spawn death-test thread");

    let (thread_handle, exc_channel) =
        ready_rx.recv().expect("receive thread handles from death-test thread");

    // Both `wait_async` registrations complete on the main thread's single `port` before
    // `go_tx.send(())`, so the faulting thread never holds a `zx::Port` handle.
    thread_handle
        .wait_async(
            &port,
            PORT_KEY_TERMINATED,
            zx::Signals::THREAD_TERMINATED,
            WaitAsyncOpts::empty(),
        )
        .expect("wait_async on death-test thread termination");
    exc_channel
        .wait_async(
            &port,
            PORT_KEY_EXCEPTION,
            zx::Signals::CHANNEL_READABLE,
            WaitAsyncOpts::empty(),
        )
        .expect("wait_async on death-test exception channel");

    go_tx.send(()).expect("signal death-test thread to start");

    let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("wait on death-test port");
    match packet.key() {
        PORT_KEY_EXCEPTION => {
            let mut msg = zx::MessageBuf::new();
            exc_channel.read(&mut msg).expect("read exception from exception channel");
            assert!(msg.n_handles() > 0, "exception channel message missing exception handle");
            let exception = zx::Exception::from(msg.take_handle(0).unwrap());
            exception
                .set_exception_state(&zx::sys::ZX_EXCEPTION_STATE_THREAD_EXIT)
                .expect("set ZX_EXCEPTION_STATE_THREAD_EXIT");
            // Dropping the exception handle resumes the kernel teardown path for the faulting
            // thread. `join_handle` is intentionally dropped without joining.
            drop(exception);
            thread_handle
                .wait_one(zx::Signals::THREAD_TERMINATED, zx::MonotonicInstant::INFINITE)
                .to_result()
                .expect("wait for faulting death-test thread to terminate");
            true
        }
        PORT_KEY_TERMINATED => {
            if completed_normally.load(Ordering::SeqCst) {
                // The thread returned normally from its closure (possibly after catching a panic
                // under `panic=unwind`), so joining it is safe and cleans up pthread resources.
                let _ = join_handle.join();
                panicked.load(Ordering::SeqCst)
            } else {
                // Thread terminated without returning from `statement` or delivering an exception
                // (e.g., direct `zx_thread_exit`). Intentionally drop `join_handle` without
                // joining.
                true
            }
        }
        other => panic!("unexpected port packet key: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assert_death_catches_page_fault() {
        let page_size = zx::system_get_page_size() as usize;
        let (child_vmar, addr) = fuchsia_runtime::vmar_root_self()
            .allocate(0, page_size, zx::VmarFlags::CAN_MAP_READ | zx::VmarFlags::CAN_MAP_WRITE)
            .expect("allocate child vmar");
        // No mapping exists at `addr`, so a volatile read triggers `ZX_EXCP_FATAL_PAGE_FAULT`.
        assert_death(move || {
            // SAFETY: Intentionally faulting on an unmapped child VMAR address inside a death test
            // that catches `ZX_EXCP_FATAL_PAGE_FAULT`.
            let _ = unsafe { std::ptr::read_volatile(addr as *const u8) };
        });
        // SAFETY: `child_vmar` has no live mappings or references after the death-test thread exits.
        unsafe { child_vmar.destroy() }.expect("destroy child vmar");
    }

    #[test]
    fn assert_death_catches_panic() {
        assert_death(|| panic!("intentional death test panic"));
    }

    #[test]
    fn assert_death_catches_abort() {
        assert_death(|| std::process::abort());
    }

    #[test]
    fn run_death_check_returns_false_on_normal_completion() {
        assert!(!run_death_check(|| {}));
    }
}
