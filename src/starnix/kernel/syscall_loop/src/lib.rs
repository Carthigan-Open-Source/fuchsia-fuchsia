// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

use anyhow::{Error, format_err};
use extended_pstate::ExtendedPstatePointer;
use starnix_core::arch::execution::new_syscall;
use starnix_core::signals::{SignalInfo, dequeue_signal, force_signal, prepare_to_restart_syscall};
use starnix_core::task::{CurrentTask, ExceptionResult, ExitStatus, SeccompStateValue, TaskFlags};
use starnix_logging::{
    CATEGORY_STARNIX, NAME_HANDLE_EXCEPTION, NAME_RESTRICTED_KICK, NAME_RUN_TASK, log_error,
    log_syscall, log_trace, log_warn, set_current_task_info,
};
use starnix_registers::RestrictedState;

use starnix_syscalls::SyscallResult;
use starnix_syscalls::decls::{Syscall, SyscallDecl};
use starnix_uapi::errno;
use starnix_uapi::errors::Errno;
use starnix_uapi::signals::{SIGKILL, SIGSEGV};
use zerocopy::FromZeros;

mod crash_reporter;
mod table;

pub use crash_reporter::init_crash_reporter;

pub fn enter(current_task: &mut CurrentTask) -> ExitStatus {
    // Zircon will populate this report on restricted exception exits. Initialize it to all zero
    // since we're just reserving storage.
    let mut exception_report = zx::sys::zx_exception_report_t::new_zeroed();
    match RestrictedState::bind_and_map(
        &mut current_task.thread_state.registers,
        &mut exception_report,
    ) {
        Ok(restricted_state) => {
            match run_task(current_task, restricted_state.bound_state.as_ptr(), &exception_report) {
                Ok(ok) => ok,
                Err(error) => {
                    log_warn!("Died unexpectedly from {error:?}! treating as SIGKILL");
                    ExitStatus::Kill(SIGKILL)
                }
            }
        }
        Err(error) => {
            log_error!("failed to map mode state vmo, {error:?}! treating as SIGKILL");
            ExitStatus::Kill(SIGKILL)
        }
    }
}

unsafe extern "C" {
    /// Enters restricted mode in a loop, invoking `restricted_exit_callback_c` on each restricted
    /// exit until the callback returns `false` or `zx_restricted_enter` fails.
    ///
    /// # Safety
    ///
    /// * `options` must be a valid `zx_restricted_enter` options value.
    /// * `restricted_exit_callback_context` must point to a valid [`RestrictedEnterContext`] that
    ///   is exclusively accessed by the current thread and outlives this call.
    /// * `restricted_state` must point to the current thread's bound and mapped
    ///   `zx_restricted_state_t`, which must outlive this call.
    /// * `extended_pstate_ptr_ptr` must point to a valid [`ExtendedPstatePointer`] whose backing
    ///   storage matches the architectural mode selected by `restricted_state` and outlives this
    ///   call.
    // rustc doesn't like RestrictedEnterContext for FFI but we're just passing it back to
    // ourselves with extra steps.
    #[allow(improper_ctypes)]
    fn restricted_enter_loop(
        options: u32,
        restricted_exit_callback_context: *mut RestrictedEnterContext<'_>,
        restricted_state: *mut zx::sys::zx_restricted_state_t,
        extended_pstate_ptr_ptr: *mut ExtendedPstatePointer,
    ) -> zx::sys::zx_status_t;
}

const RESTRICTED_ENTER_OPTIONS: u32 = 0;

struct RestrictedEnterContext<'a> {
    current_task: &'a mut CurrentTask,
    error_context: Option<ErrorContext>,
    exit_status: Result<ExitStatus, Error>,
    exception_report_raw: *const zx::sys::zx_exception_report_t,
}

/// Runs the `current_task` to completion.
///
/// The high-level flow of this function looks as follows:
///
///   1. Write the restricted state for the current thread to set it up to enter into the restricted
///      (Linux) part of the address space.
///   2. Enter restricted mode.
///   3. Return from restricted mode, reading out the new state of the restricted mode execution.
///      This state contains the thread's restricted register state, which is used to determine
///      which system call to dispatch.
///   4. Dispatch the system call.
///   5. Handle pending signals.
///   6. Goto 1.
fn run_task(
    current_task: &mut CurrentTask,
    restricted_state_ptr: *mut zx::sys::zx_restricted_state_t,
    exception_report_raw: *const zx::sys::zx_exception_report_t,
) -> Result<ExitStatus, Error> {
    set_current_task_info(
        current_task.task.command(),
        current_task.task.thread_group().read().leader_command(),
        current_task.task.pid.id,
        current_task.tid.id,
    );

    fuchsia_trace::duration!(CATEGORY_STARNIX, NAME_RUN_TASK);

    // This tracks the last failing system call for debugging purposes.
    let error_context = None;

    // We need to check for exit once, before the task starts executing, in case
    // the task has already been sent a signal that will cause it to exit.
    if let Some(exit_status) = process_completed_restricted_exit(current_task, &error_context)? {
        return Ok(exit_status);
    }

    let mut restricted_enter_context = RestrictedEnterContext {
        current_task,
        error_context,
        exit_status: Err(errno!(ENOEXEC).into()),
        exception_report_raw,
    };

    loop {
        let mut extended_pstate_ptr =
            restricted_enter_context.current_task.thread_state.extended_pstate.as_ptr();
        // SAFETY:
        // * `RESTRICTED_ENTER_OPTIONS` is a valid `zx_restricted_enter` options value.
        // * `restricted_enter_context` is exclusively accessed by the current thread, outlives the
        //   call, and is passed as a raw pointer to avoid asserting an intermediate `&mut` borrow.
        // * `restricted_state_ptr` points to the current thread's bound and mapped
        //   `zx_restricted_state_t`, which outlives this function.
        // * `extended_pstate_ptr` is refreshed on each iteration from `current_task.thread_state`
        //   so its backing storage matches the architectural mode in `restricted_state_ptr`.
        let restricted_enter_status = zx::Status::ok(unsafe {
            restricted_enter_loop(
                RESTRICTED_ENTER_OPTIONS,
                &raw mut restricted_enter_context,
                restricted_state_ptr,
                &raw mut extended_pstate_ptr,
            )
        });
        match restricted_enter_status {
            Ok(()) => break,
            Err(zx::Status::BAD_STATE) => {
                // `zx_restricted_enter` returns `ZX_ERR_BAD_STATE` if the restricted register
                // state fails architectural pre-entry validation (e.g. an invalid user IP or flags).
                // Deliver a forced `SIGSEGV` (`SI_KERNEL`) and process the completed exit to
                // dispatch a signal handler or terminate the task.
                force_signal(
                    restricted_enter_context.current_task,
                    SignalInfo::forced(SIGSEGV),
                    /* restricted_exception = */ None,
                );
                if let Some(exit_status) = process_completed_restricted_exit(
                    restricted_enter_context.current_task,
                    &restricted_enter_context.error_context,
                )? {
                    return Ok(exit_status);
                }
            }
            Err(status) => {
                // If restricted_enter_loop failed, it means that we failed to satisfy
                // a prerequisite of zx_restricted_enter which should never happen.
                log_error!(
                    "restricted_enter_loop failed: {}, register state: {:?}",
                    status,
                    restricted_enter_context.current_task.thread_state.registers
                );
                break;
            }
        }
    }
    restricted_enter_context.exit_status
}

/// Entry point invoked from the architecture-specific `restricted_return_loop` assembly
/// trampoline upon each exit from restricted mode.
///
/// # Safety
///
/// * `context` must point to the valid [`RestrictedEnterContext`] passed to
///   `restricted_enter_loop` on the current thread.
/// * `extended_pstate_ptr_ptr` must point to the valid [`ExtendedPstatePointer`] passed to
///   `restricted_enter_loop` on the current thread.
#[allow(private_interfaces)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn restricted_exit_callback_c(
    context: *mut RestrictedEnterContext<'_>,
    reason_code: zx::sys::zx_restricted_reason_t,
    extended_pstate_ptr_ptr: *mut ExtendedPstatePointer,
) -> bool {
    #[cfg(test)]
    if let Some(hook) = test_exit_hook::TEST_EXIT_CALLBACK_HOOK.with(|slot| slot.get()) {
        // SAFETY: Only installed by unit tests in `tests` on the current thread with a context
        // pointer matching the installed hook.
        return unsafe { hook(context, reason_code, extended_pstate_ptr_ptr) };
    }

    // SAFETY:
    // `context` is a pointer to a `RestrictedEnterContext` that was passed to
    // `restricted_enter_loop`.
    //  `extended_pstate_ptr` is a pointer to the ExtendedPstatePointer instance
    //  that was passed to `restricted_enter_loop.`
    // Our restricted return assembly and Zircon together guarantee that this
    // thread has exclusive access to these variables.
    let (restricted_context, extended_pstate_ptr) =
        unsafe { (&mut *context, extended_pstate_ptr_ptr.as_mut_unchecked()) };
    restricted_exit_callback(
        reason_code,
        restricted_context.current_task,
        &mut restricted_context.error_context,
        &mut restricted_context.exit_status,
        extended_pstate_ptr,
        restricted_context.exception_report_raw,
    )
}

fn restricted_exit_callback(
    reason_code: zx::sys::zx_restricted_reason_t,
    current_task: &mut CurrentTask,
    error_context: &mut Option<ErrorContext>,
    exit_status: &mut Result<ExitStatus, Error>,
    extended_pstate_ptr: &mut ExtendedPstatePointer,
    exception_report_raw: *const zx::sys::zx_exception_report_t,
) -> bool {
    debug_assert_eq!(
        current_task.thread_state.restart_code, None,
        "restart_code should only ever be Some() in normal mode",
    );

    let ret = match process_restricted_exit(
        reason_code,
        current_task,
        error_context,
        exception_report_raw,
    ) {
        Ok(None) => {
            // Keep going!

            *extended_pstate_ptr = current_task.thread_state.extended_pstate.as_ptr();

            true
        }
        Ok(Some(completed_exit_status)) => {
            *exit_status = Ok(completed_exit_status);
            false
        }
        Err(error) => {
            *exit_status = Err(error);
            false
        }
    };

    debug_assert_eq!(
        current_task.thread_state.restart_code, None,
        "restart_code should only ever be Some() in normal mode",
    );

    ret
}

fn process_restricted_exit(
    reason_code: zx::sys::zx_restricted_reason_t,
    current_task: &mut CurrentTask,
    error_context: &mut Option<ErrorContext>,
    exception_report_raw: *const zx::sys::zx_exception_report_t,
) -> Result<Option<ExitStatus>, Error> {
    match reason_code {
        zx::sys::ZX_RESTRICTED_REASON_SYSCALL => {
            execute_syscall(current_task, error_context);
        }
        zx::sys::ZX_RESTRICTED_REASON_EXCEPTION => {
            if !current_task.is_exitted() {
                fuchsia_trace::duration!(CATEGORY_STARNIX, NAME_HANDLE_EXCEPTION);
                // SAFETY: `exception_report_raw` was written by Zircon during this restricted exit.
                let exception_report =
                    unsafe { zx::ExceptionReport::from_raw(*exception_report_raw) };
                let exception_result = current_task.process_exception(&exception_report);
                if matches!(
                    exception_report.ty,
                    zx::ExceptionType::PolicyError(zx::PolicyCode::SpinDetection { .. })
                ) {
                    // Zircon delivers this exception to Starnix and to nothing else, so ask
                    // crashsvc for a backtrace, as it prints for a spin detection outside of
                    // restricted mode. The unwinder follows the CFI of the restricted mode
                    // trampoline into the restricted mode frames, as far as the task's own
                    // unwind information allows. This call is kept as far up in the call
                    // stack as possible to avoid additional frames that are always the same.
                    debug::backtrace_request_current_thread();
                }
                process_completed_exception(current_task, exception_result, exception_report);
            }
        }
        zx::sys::ZX_RESTRICTED_REASON_KICK => {
            fuchsia_trace::instant!(
                CATEGORY_STARNIX,
                NAME_RESTRICTED_KICK,
                fuchsia_trace::Scope::Thread
            );
            // Fall through to the post-syscall / post-exception handling logic. We were likely
            // kicked because a signal is pending deliver or the task has exited. Spurious kicks are
            // also possible.
        }
        _ => {
            return Err(format_err!("Received unexpected restricted reason code: {}", reason_code));
        }
    }

    // Most restricted exits (e.g. syscalls that leave no signal, stop, exit or restart behind) give
    // `process_completed_restricted_exit` nothing to do: only run it if work may be pending.
    if !has_pending_exit_work(current_task) {
        return Ok(None);
    }

    if let Some(exit_status) = process_completed_restricted_exit(current_task, &error_context)? {
        return Ok(Some(exit_status));
    }

    Ok(None)
}

fn process_completed_exception(
    current_task: &mut CurrentTask,
    exception_result: ExceptionResult,
    restricted_exception: zx::ExceptionReport,
) {
    match exception_result {
        ExceptionResult::Handled => {}
        ExceptionResult::Signal(signal) => {
            force_signal(current_task, signal, Some(restricted_exception));
        }
    }
}

/// Contains context to track the most recently failing system call.
///
/// When a task exits with a non-zero exit code, this context is logged to help debugging which
/// system call may have triggered the failure.
#[derive(Debug)]
pub struct ErrorContext {
    /// The system call that failed.
    pub syscall: Syscall,

    /// The error that was returned for the system call.
    pub error: Errno,
}

/// Executes the syscall for `current_task`.
///
/// Stores an `ErrorContext` in `error_context` if the system call returned an error, and leaves it
/// unchanged otherwise, so that the most recent failure is preserved across successful syscalls.
///
/// `error_context` is an out-parameter rather than an `Option<ErrorContext>` return value because
/// of that preservation requirement: a returned `None` must not overwrite the previous
/// `ErrorContext`, so the return value cannot be constructed directly in `*error_context`. It would
/// instead go through a separate hidden return slot that is written on every syscall and copied
/// into `*error_context` on error. With the out-parameter, the common `Ok` path does not touch
/// `error_context` at all.
#[inline(never)] // Inlining this function breaks the CFI directives used to unwind into user code.
pub fn execute_syscall(current_task: &mut CurrentTask, error_context: &mut Option<ErrorContext>) {
    current_task.thread_state.registers.save_registers_for_restart();

    current_task.ptrace().on_syscall_enter();
    // A tracee killed (e.g., via `SIGKILL` or `PTRACE_KILL`) while stopped in `PTRACE_SYSCALL`
    // entry is marked `EXITED` and woken from `on_syscall_enter` without executing the syscall.
    if current_task.is_exitted() {
        return;
    }

    let syscall_decl =
        SyscallDecl::from_number(current_task.thread_state.registers.syscall_register());

    let _syscall_trace = starnix_core::task::begin_syscall_trace(syscall_decl);
    let syscall = new_syscall(syscall_decl, current_task);

    log_syscall!(current_task, "{syscall:?}");

    let _lockup_detector_guard = starnix_core::task::ThreadLockupDetector::track();
    let result: Result<SyscallResult, Errno> =
        if current_task.seccomp_filter_state.get() != SeccompStateValue::None {
            // Inlined fast path for seccomp, so that we don't incur the cost
            // of a method call when running the filters.
            if let Some(res) = current_task.run_seccomp_filters(&syscall) {
                res
            } else {
                table::dispatch_syscall(current_task, &syscall)
            }
        } else {
            table::dispatch_syscall(current_task, &syscall)
        };

    current_task.trigger_delayed_releaser();

    let is_error = match result {
        Ok(return_value) => {
            log_syscall!(current_task, "-> {:#x}", return_value.value());
            current_task.thread_state.registers.set_return_register(return_value.value());
            false
        }
        Err(errno) => {
            log_syscall!(current_task, "!-> {errno}");
            if errno.is_restartable() {
                current_task.thread_state.restart_code = Some(errno.code);
            }
            current_task.thread_state.registers.set_return_register(errno.return_value());
            *error_context = Some(ErrorContext { error: errno, syscall });
            true
        }
    };

    current_task.ptrace().on_syscall_exit(is_error);
}

/// Returns whether `process_completed_restricted_exit` may have work to do for `current_task`.
///
/// When this returns `false`, `process_completed_restricted_exit` would return `Ok(None)` without
/// any side effect, because each of its steps is guarded by the state checked here:
///
/// * `dequeue_signal` is skipped for exited tasks and otherwise returns early unless
///   `should_check_for_pending_signals()`, i.e. unless signals or kernel signals (e.g. freeze) are
///   pending for the task or its thread group, or a temporary signal mask is set. The latter also
///   guards restoring the temporary signal mask.
/// * `prepare_to_restart_syscall` does nothing without a `restart_code`.
/// * `exit_status()` is `None` unless the task is marked `EXITED`.
/// * `block_if_stopped()` does nothing unless the task or its thread group is stopping or stopped
///   (group stop or ptrace stop).
///
/// These are the same relaxed atomic loads that the full path performs, so this cannot observe a
/// state that the full path could not have observed. A change made concurrently by another thread
/// is handled at the next restricted exit, as when it lands just after the full path's checks.
#[inline(always)]
fn has_pending_exit_work(current_task: &CurrentTask) -> bool {
    current_task.thread_state.restart_code.is_some()
        || current_task.is_exitted()
        || current_task.should_check_for_pending_signals()
        || current_task.load_stopped().is_stopping_or_stopped()
        || current_task.thread_group().load_stopped().is_stopping_or_stopped()
}

/// Finishes `current_task` updates after a restricted mode exit such as a syscall, exception, or kick.
///
/// Returns an `ExitStatus` if the task is meant to exit.
///
/// `process_restricted_exit` skips this function when `has_pending_exit_work` returns `false`, so
/// any work added here must be guarded by state that `has_pending_exit_work` checks.
pub fn process_completed_restricted_exit(
    current_task: &mut CurrentTask,
    error_context: &Option<ErrorContext>,
) -> Result<Option<ExitStatus>, Errno> {
    let result;
    loop {
        // Checking for a signal might cause the task to exit, so check before processing exit
        {
            {
                if !current_task.is_exitted() {
                    dequeue_signal(current_task);
                }
                // The syscall may need to restart for a non-signal-related
                // reason. This call does nothing if we aren't restarting.
                prepare_to_restart_syscall(&mut current_task.thread_state, None);
            }
        }

        let exit_status = current_task.exit_status();
        if let Some(exit_status) = exit_status {
            log_trace!("exiting with status {:?}", exit_status);
            if let Some(error_context) = error_context {
                match exit_status {
                    ExitStatus::Exit(value) if value == 0 => {}
                    _ => {
                        log_trace!(
                            "last failing syscall before exit: {:?}, failed with {:?}",
                            error_context.syscall,
                            error_context.error
                        );
                    }
                };
            }

            result = Some(exit_status);
            break;
        } else {
            // Block a stopped process after it's had a chance to handle signals, since a signal might
            // cause it to stop.
            if current_task.block_if_stopped() {
                // If the task was stopped and has now woken up (e.g., via SIGCONT or PTRACE_CONT),
                // loop back to process any pending signals before returning to userspace.
                continue;
            }
            // Restore signal mask if necessary, before returning to userspace.
            if current_task.flags().contains(TaskFlags::TEMPORARY_SIGNAL_MASK) {
                current_task.write().restore_signal_mask();
                if current_task.should_check_for_pending_signals() {
                    continue;
                }
            }

            result = None;
            break;
        }
    }

    if let Some(ExitStatus::CoreDump(_)) = &result {
        let core_dump_signal = current_task.write().core_dump_signal.take();
        if let Some(signal_info) = core_dump_signal {
            // Avoid taking a backtrace if the signal was sent by the same task.
            if !signal_info.is_sent_by(&current_task.weak_task()) {
                // Request a backtrace before reporting the crash to increase chance of a backtrace
                // in logs. This call is kept as far up in the call stack as possible to avoid
                // additional frames that are always the same and not relevant to users.
                // TODO(https://fxbug.dev/356732164) collect a backtrace ourselves
                debug::backtrace_request_current_thread();
            }

            if let Some(crash_reporter) = crash_reporter::get_crash_reporter(current_task.kernel())
            {
                if let Some(pending_report) = crash_reporter.begin_crash_report(&current_task) {
                    crash_reporter.handle_core_dump(&current_task, &signal_info, pending_report);
                }
            } else {
                log_warn!("CrashReporter not initialized; skipping crash report");
            }
        }
    }
    return Ok(result);
}

#[cfg(test)]
mod core_dump_tests {
    use super::*;
    use fidl_fuchsia_feedback::{CrashReporterMarker, CrashReporterRequest};
    use futures::StreamExt;
    use starnix_core::signals::SignalDetail;
    use starnix_uapi::SI_KERNEL;

    fn trigger_core_dump_exit(current_task: &mut CurrentTask) {
        let signal_info = SignalInfo::with_sender(
            SIGSEGV,
            SI_KERNEL as i32,
            SignalDetail::None,
            Some(current_task.weak_task()),
        );
        {
            let mut task_state = current_task.write();
            task_state.core_dump_signal = Some(signal_info);
            task_state.set_exiting(ExitStatus::CoreDump(SIGSEGV));
        }

        let exit_status = process_completed_restricted_exit(current_task, &None)
            .expect("process_completed_restricted_exit should succeed");
        assert_eq!(exit_status, Some(ExitStatus::CoreDump(SIGSEGV)));
        assert!(current_task.read().core_dump_signal.is_none());
    }

    #[::fuchsia::test]
    async fn core_dump_without_init_crash_reporter_skips_reporting() {
        starnix_core::testing::spawn_kernel_and_run(async |current_task| {
            assert!(crash_reporter::get_crash_reporter(current_task.kernel()).is_none());
            trigger_core_dump_exit(current_task);
            assert!(crash_reporter::get_crash_reporter(current_task.kernel()).is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn core_dump_with_crash_reporter_files_report() {
        let (proxy, mut request_stream) =
            fidl::endpoints::create_proxy_and_stream::<CrashReporterMarker>();

        let kernel = starnix_core::testing::spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            init_crash_reporter(&kernel, Some(proxy));
            trigger_core_dump_exit(current_task);
            kernel
        })
        .await;

        // Drop the expando's proxy clone so the only remaining handle lives inside the in-flight
        // `crash-filing` future; once it completes, `request_stream` observes EOF cleanly.
        crash_reporter::remove_crash_reporter_for_test(&kernel);

        let request = request_stream
            .next()
            .await
            .expect("expected a FileReport request")
            .expect("FIDL request should succeed");
        let CrashReporterRequest::FileReport { report, responder } = request;
        assert_eq!(report.is_fatal, Some(true));
        let annotations = report.annotations.expect("report should include annotations");
        assert!(
            annotations.iter().any(|a| a.key == "linux.signal" && a.value == SIGSEGV.to_string()),
            "expected linux.signal={SIGSEGV} annotation, got {annotations:?}"
        );
        responder.send(Ok(&Default::default())).expect("send FileReport reply");

        // Wait for the `crash-filing` future on `kthreads` to finish and drop its proxy clone
        // before the test executor exits.
        assert!(request_stream.next().await.is_none());
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::test_exit_hook::ScopedExitCallbackHook;
    use super::*;
    use core::arch::asm;
    use extended_pstate::{
        ExtendedPstatePointer, ExtendedPstateState, restore_extended_pstate, save_extended_pstate,
    };
    use starnix_registers::{HeapRegs, RegisterState, RegisterStorageEnum};

    /// Seeds the hardware extended processor state from `seed_pstate_ptr`, invokes
    /// `restricted_enter_loop` with `options = u32::MAX` (so `.restricted_enter_loop_top`
    /// restores the extended processor state and `zx_restricted_enter` immediately returns
    /// `ZX_ERR_INVALID_ARGS`), and saves the resulting hardware extended processor state into
    /// `out_pstate_ptr`.
    ///
    /// # Safety
    ///
    /// * `seed_pstate_ptr` and `out_pstate_ptr` must point to valid `ExtendedPstatePointer`s
    ///   backed by 64-bit `ExtendedPstateState` storage.
    /// * `restricted_state` must point to a valid `zx_restricted_state_t`.
    /// * `in_pstate_ptr` must point to a valid `ExtendedPstatePointer`.
    unsafe fn call_restricted_enter_loop_and_save_pstate(
        seed_pstate_ptr: *mut ExtendedPstatePointer,
        restricted_state: *mut zx::sys::zx_restricted_state_t,
        in_pstate_ptr: *mut ExtendedPstatePointer,
        out_pstate_ptr: *mut ExtendedPstatePointer,
    ) -> zx::sys::zx_status_t {
        let status: zx::sys::zx_status_t;
        // SAFETY:
        // * `restore_extended_pstate`, `restricted_enter_loop`, and `save_extended_pstate` are
        //   invoked back-to-back in a single assembly block so compiler-generated code cannot
        //   clobber volatile SIMD/SVE registers between `restricted_enter_loop` and
        //   `save_extended_pstate`.
        // * `x20`..`x24` are callee-saved in AAPCS64 and preserved across all three calls.
        // * All caller-saved registers (`clobber_abi("C")`) and callee-saved SIMD registers
        //   (`v8`..`v15`, seeded by `restore_extended_pstate`) are declared clobbered, and
        //   `fpcr`/`fpsr` are reset to zero before returning.
        unsafe {
            asm!(
                "mov x0, x20",
                "bl {restore_fn}",
                "mov w0, #-1",
                "mov x1, xzr",
                "mov x2, x21",
                "mov x3, x22",
                "bl {enter_loop_fn}",
                "mov w24, w0",
                "mov x0, x23",
                "bl {save_fn}",
                "msr fpcr, xzr",
                "msr fpsr, xzr",
                restore_fn = sym restore_extended_pstate,
                enter_loop_fn = sym restricted_enter_loop,
                save_fn = sym save_extended_pstate,
                in("x20") seed_pstate_ptr,
                in("x21") restricted_state,
                in("x22") in_pstate_ptr,
                in("x23") out_pstate_ptr,
                out("w24") status,
                clobber_abi("C"),
                out("v8") _, out("v9") _, out("v10") _, out("v11") _,
                out("v12") _, out("v13") _, out("v14") _, out("v15") _,
            );
        }
        status
    }

    #[test]
    fn test_restricted_enter_loop_restores_aarch64_pstate() {
        let mut qregs64 = [0u128; 32];
        for (i, q) in qregs64.iter_mut().enumerate() {
            *q = ((i as u128 + 1) << 64) | (0x0102_0304_0506_0708_u128 + i as u128);
        }
        // Architecturally defined RW bits: FZ (bit 24) in FPCR; IOC | OFC | IXC (0x15) in FPSR.
        let fpcr64: u32 = 1 << 24;
        let fpsr64: u32 = 0x15;
        let mut pregs64 = [0u16; 16];
        for (i, p) in pregs64.iter_mut().enumerate() {
            *p = 0x5a00 | (i as u16 + 1);
        }
        let ffr64: u16 = 0x00ff;

        let mut state64 = ExtendedPstateState::default();
        state64.set_arm64_state(&qregs64, fpsr64, fpcr64);
        if state64.has_arm64_sve() {
            state64.set_arm64_sve_state(&pregs64, ffr64);
        }

        let mut zero_seed = ExtendedPstateState::default();
        let mut zero_seed_ptr = ExtendedPstatePointer { extended_pstate: &raw mut zero_seed };
        let mut in_pstate64_ptr = ExtendedPstatePointer { extended_pstate: &raw mut state64 };
        let mut saved_after_64 = ExtendedPstateState::default();
        let mut saved_after_64_ptr =
            ExtendedPstatePointer { extended_pstate: &raw mut saved_after_64 };

        let mut restricted_state = zx::sys::zx_restricted_state_t::default();
        restricted_state.cpsr = 0;

        // SAFETY: All pointers reference valid stack-allocated state.
        let status = unsafe {
            call_restricted_enter_loop_and_save_pstate(
                &raw mut zero_seed_ptr,
                &raw mut restricted_state,
                &raw mut in_pstate64_ptr,
                &raw mut saved_after_64_ptr,
            )
        };
        assert_eq!(status, zx::sys::ZX_ERR_INVALID_ARGS);
        let saved_q = saved_after_64.get_arm64_qregs();
        // Caller-saved Q0-Q7 and Q16-Q31 reflect the restored restricted-mode state.
        assert_eq!(&saved_q[..8], &qregs64[..8]);
        assert_eq!(&saved_q[16..], &qregs64[16..]);
        // Under AAPCS64, the low 64 bits (D8-D15) are callee-saved and must be restored from
        // `zero_seed` (0); bits [127:64] are caller-saved and unspecified.
        for i in 8..16 {
            assert_eq!(saved_q[i] as u64, 0, "d{i} was not preserved across restricted_enter_loop");
        }
        // Caller's FPCR is restored (0) and FPSR is reset to 0 so user flags cannot leak.
        assert_eq!(saved_after_64.get_arm64_fpcr(), 0);
        assert_eq!(saved_after_64.get_arm64_fpsr(), 0);
        if state64.has_arm64_sve() {
            assert_eq!(saved_after_64.get_arm64_p_regs(), &pregs64);
            assert_eq!(saved_after_64.get_arm64_ffr(), ffr64);
        }
    }

    #[test]
    fn test_restricted_enter_loop_preserves_aarch64_callee_saved_fp_state() {
        let mut caller_qregs = [0u128; 32];
        let mut user_qregs = [0u128; 32];
        for i in 0..32 {
            caller_qregs[i] =
                ((0x1000_u128 + i as u128) << 64) | (0x1122_3344_5566_7700_u128 + i as u128);
            user_qregs[i] =
                ((0x2000_u128 + i as u128) << 64) | (0x8899_aabb_ccdd_ee00_u128 + i as u128);
        }

        // Exercise both equal and unequal branches of check-before-write FPCR restoration.
        let fpcr_cases: [(u32, u32); 4] = [
            (0, 1 << 24),       // default caller FPCR vs user FZ
            (3 << 22, 0),       // caller RMode=RZ vs user default
            (1 << 24, 3 << 22), // distinct non-zero FPCR values
            (3 << 22, 3 << 22), // matching non-zero FPCR values
        ];

        for (caller_fpcr, user_fpcr) in fpcr_cases {
            let mut caller_seed = ExtendedPstateState::default();
            caller_seed.set_arm64_state(&caller_qregs, 0x08, caller_fpcr);
            let mut caller_seed_ptr =
                ExtendedPstatePointer { extended_pstate: &raw mut caller_seed };

            let mut user_state = ExtendedPstateState::default();
            user_state.set_arm64_state(&user_qregs, 0x15, user_fpcr);
            let mut user_pstate_ptr =
                ExtendedPstatePointer { extended_pstate: &raw mut user_state };

            let mut saved_after = ExtendedPstateState::default();
            let mut saved_after_ptr =
                ExtendedPstatePointer { extended_pstate: &raw mut saved_after };

            let mut restricted_state = zx::sys::zx_restricted_state_t::default();
            restricted_state.cpsr = 0;

            // SAFETY: All pointers reference valid stack-allocated state.
            let status = unsafe {
                call_restricted_enter_loop_and_save_pstate(
                    &raw mut caller_seed_ptr,
                    &raw mut restricted_state,
                    &raw mut user_pstate_ptr,
                    &raw mut saved_after_ptr,
                )
            };
            assert_eq!(status, zx::sys::ZX_ERR_INVALID_ARGS);

            let saved_q = saved_after.get_arm64_qregs();
            assert_eq!(&saved_q[..8], &user_qregs[..8]);
            assert_eq!(&saved_q[16..], &user_qregs[16..]);
            // Under AAPCS64, only the low 64 bits (D8-D15) are callee-saved; bits [127:64] are
            // caller-saved and intentionally left unconstrained.
            for i in 8..16 {
                assert_eq!(
                    saved_q[i] as u64, caller_qregs[i] as u64,
                    "d{i} was not preserved across restricted_enter_loop"
                );
            }
            assert_eq!(
                saved_after.get_arm64_fpcr(),
                caller_fpcr,
                "caller FPCR mismatch for case ({caller_fpcr:#x}, {user_fpcr:#x})"
            );
            assert_eq!(saved_after.get_arm64_fpsr(), 0, "user FPSR flags leaked to caller");
        }
    }

    #[test]
    fn test_restricted_enter_loop_aarch64_direct_call_obeys_aapcs64() {
        let mut user_qregs = [0u128; 32];
        for (i, q) in user_qregs.iter_mut().enumerate() {
            *q = 0xdead_beef_cafe_babe_u128 ^ (i as u128);
        }
        let mut user_state = ExtendedPstateState::default();
        user_state.set_arm64_state(&user_qregs, 0x15, (1 << 24) | (3 << 22));
        let mut user_pstate_ptr = ExtendedPstatePointer { extended_pstate: &raw mut user_state };
        let mut restricted_state = zx::sys::zx_restricted_state_t::default();

        // `test_restricted_enter_loop_preserves_aarch64_callee_saved_fp_state` tests `d8`-`d15`
        // deterministically via assembly; this test verifies `FPCR`/`FPSR` preservation and reset
        // across a regular Rust `extern "C"` call to `restricted_enter_loop`.
        //
        // SAFETY: `options = u32::MAX` causes `zx_restricted_enter` to return
        // `ZX_ERR_INVALID_ARGS` immediately after `restore_extended_pstate`, without dereferencing
        // the null callback context.
        let status = unsafe {
            restricted_enter_loop(
                u32::MAX,
                std::ptr::null_mut(),
                &raw mut restricted_state,
                &raw mut user_pstate_ptr,
            )
        };
        assert_eq!(status, zx::sys::ZX_ERR_INVALID_ARGS);

        let observed_fpcr: u64;
        let observed_fpsr: u64;
        // SAFETY: Reading FPCR and FPSR has no side effects.
        unsafe {
            asm!(
                "mrs {fpcr}, fpcr",
                "mrs {fpsr}, fpsr",
                fpcr = out(reg) observed_fpcr,
                fpsr = out(reg) observed_fpsr,
                options(nomem, nostack, preserves_flags),
            );
        }
        assert_eq!(observed_fpcr, 0);
        assert_eq!(observed_fpsr, 0);
    }

    /// Exercises `restricted_return_loop`'s `FPCR`/`FPSR` reset and `.restricted_enter_loop_ret`'s
    /// caller `d8`-`d15`/`FPCR` restoration across a real restricted-mode entry/exit cycle.
    #[test]
    fn test_restricted_return_loop_resets_fpcr_and_fpsr() {
        #[repr(C)]
        struct CallbackObserved {
            called: bool,
            reason_code: zx::sys::zx_restricted_reason_t,
            fpcr: u64,
            fpsr: u64,
        }

        unsafe fn capture_hw_fp_state(
            context: *mut RestrictedEnterContext<'_>,
            reason_code: zx::sys::zx_restricted_reason_t,
            _extended_pstate_ptr: *mut ExtendedPstatePointer,
        ) -> bool {
            // SAFETY: The test passes `&raw mut callback_observed` as the opaque `context` pointer.
            let observed = unsafe { &mut *context.cast::<CallbackObserved>() };
            observed.called = true;
            observed.reason_code = reason_code;
            // SAFETY: Reading FPCR and FPSR has no side effects. Clearing both afterwards ensures
            // clean AAPCS64 state before returning to `.restricted_enter_loop_ret` even if a
            // regression left either non-zero.
            unsafe {
                asm!(
                    "mrs {fpcr}, fpcr",
                    "mrs {fpsr}, fpsr",
                    "msr fpcr, xzr",
                    "msr fpsr, xzr",
                    fpcr = out(reg) observed.fpcr,
                    fpsr = out(reg) observed.fpsr,
                    options(nomem, nostack, preserves_flags),
                );
            }
            false
        }

        let _hook = ScopedExitCallbackHook::install(capture_hw_fp_state);

        let mut exception_report = zx::sys::zx_exception_report_t::new_zeroed();
        let mut registers = RegisterState {
            real_registers: RegisterStorageEnum::Heap(HeapRegs::default()),
            orig_x0: 0,
        };
        // A canonical unmapped user address passes Zircon's pre-entry validation and immediately
        // faults back to `restricted_return_loop` with `ZX_RESTRICTED_REASON_EXCEPTION`, preserving
        // the exact FP/SIMD state loaded by `restore_extended_pstate`.
        registers.pc = 0x1000;
        registers.cpsr = 0;
        let restricted_state = RestrictedState::bind_and_map(&mut registers, &mut exception_report)
            .expect("RestrictedState::bind_and_map");

        let mut caller_qregs = [0u128; 32];
        let mut user_qregs = [0u128; 32];
        for i in 0..32 {
            caller_qregs[i] =
                ((0x1000_u128 + i as u128) << 64) | (0x1122_3344_5566_7700_u128 + i as u128);
            user_qregs[i] =
                ((0x2000_u128 + i as u128) << 64) | (0x8899_aabb_ccdd_ee00_u128 + i as u128);
        }

        let cases: [(&str, u32, u32, u32); 4] = [
            ("default caller and default user FPCR/FPSR", 0, 0, 0),
            ("default caller vs user FZ and sticky FPSR", 0, 1 << 24, 0x15),
            (
                "caller RMode=RZ vs distinct user FPCR and sticky FPSR",
                3 << 22,
                (1 << 24) | (3 << 22),
                0x15,
            ),
            ("caller RMode=RZ vs default user FPCR and sticky FPSR", 3 << 22, 0, 0x08),
        ];

        for (label, caller_fpcr, user_fpcr, user_fpsr) in cases {
            registers.pc = 0x1000;
            registers.cpsr = 0;

            let mut caller_seed = ExtendedPstateState::default();
            caller_seed.set_arm64_state(&caller_qregs, 0x08, caller_fpcr);
            let mut caller_seed_ptr =
                ExtendedPstatePointer { extended_pstate: &raw mut caller_seed };

            let mut user_state = ExtendedPstateState::default();
            user_state.set_arm64_state(&user_qregs, user_fpsr, user_fpcr);
            let mut user_pstate_ptr =
                ExtendedPstatePointer { extended_pstate: &raw mut user_state };

            let mut saved_after = ExtendedPstateState::default();
            let mut saved_after_ptr =
                ExtendedPstatePointer { extended_pstate: &raw mut saved_after };

            let mut callback_observed = CallbackObserved {
                called: false,
                reason_code: u64::MAX,
                fpcr: u64::MAX,
                fpsr: u64::MAX,
            };
            let status_raw: usize;

            // SAFETY:
            // * `restore_extended_pstate`, `restricted_enter_loop`, and `save_extended_pstate` run
            //   back-to-back in one assembly block so compiler-generated code cannot clobber
            //   `d8`-`d15` or `fpcr`/`fpsr` between calls.
            // * `x20`..`x24` are callee-saved in AAPCS64 and preserved across all three calls.
            // * `restricted_state` is bound and mapped for this thread; `ScopedExitCallbackHook`
            //   intercepts `restricted_exit_callback_c` with `callback_observed` and returns
            //   `false` on the first restricted exit.
            // * Callee-saved SIMD registers (`v8`..`v15`, seeded by `restore_extended_pstate`) are
            //   declared clobbered, and `fpcr`/`fpsr` are reset to zero before leaving the block.
            unsafe {
                asm!(
                    "mov x0, x20",
                    "bl {restore_fn}",
                    "mov w0, #{enter_options}",
                    "mov x1, x24",
                    "mov x2, x21",
                    "mov x3, x22",
                    "bl {enter_loop_fn}",
                    "mov w24, w0",
                    "mov x0, x23",
                    "bl {save_fn}",
                    "msr fpcr, xzr",
                    "msr fpsr, xzr",
                    restore_fn = sym restore_extended_pstate,
                    enter_loop_fn = sym restricted_enter_loop,
                    save_fn = sym save_extended_pstate,
                    enter_options = const RESTRICTED_ENTER_OPTIONS,
                    in("x20") &raw mut caller_seed_ptr,
                    in("x21") restricted_state.bound_state.as_ptr(),
                    in("x22") &raw mut user_pstate_ptr,
                    in("x23") &raw mut saved_after_ptr,
                    inout("x24") (&raw mut callback_observed as usize) => status_raw,
                    clobber_abi("C"),
                    out("v8") _, out("v9") _, out("v10") _, out("v11") _,
                    out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                );
            }

            let status = status_raw as zx::sys::zx_status_t;
            assert_eq!(status, zx::sys::ZX_OK, "{label}: restricted_enter_loop failed");
            assert!(
                callback_observed.called,
                "{label}: restricted_exit_callback_c was not invoked"
            );
            assert_eq!(
                callback_observed.reason_code,
                zx::sys::ZX_RESTRICTED_REASON_EXCEPTION,
                "{label}: unexpected restricted exit reason"
            );
            assert_eq!(callback_observed.fpcr, 0, "{label}: FPCR was not reset before callback");
            assert_eq!(callback_observed.fpsr, 0, "{label}: FPSR was not reset before callback");

            // Confirm `save_extended_pstate` captured the user's FPCR/FPSR before resets ran.
            assert_eq!(user_state.get_arm64_fpcr(), user_fpcr, "{label}: saved user FPCR mismatch");
            assert_eq!(user_state.get_arm64_fpsr(), user_fpsr, "{label}: saved user FPSR mismatch");

            // Confirm caller's callee-saved d8-d15 and FPCR were restored and FPSR was cleared.
            let saved_q = saved_after.get_arm64_qregs();
            for i in 8..16 {
                assert_eq!(
                    saved_q[i] as u64, caller_qregs[i] as u64,
                    "{label}: d{i} was not preserved across restricted_return_loop"
                );
            }
            assert_eq!(saved_after.get_arm64_fpcr(), caller_fpcr, "{label}: caller FPCR mismatch");
            assert_eq!(saved_after.get_arm64_fpsr(), 0, "{label}: FPSR leaked to caller");
        }
    }
}

#[cfg(test)]
mod test_exit_hook {
    use super::*;
    use std::cell::Cell;

    pub(super) type TestExitCallbackHook = unsafe fn(
        *mut RestrictedEnterContext<'_>,
        zx::sys::zx_restricted_reason_t,
        *mut ExtendedPstatePointer,
    ) -> bool;

    thread_local! {
        pub(super) static TEST_EXIT_CALLBACK_HOOK: Cell<Option<TestExitCallbackHook>> =
            const { Cell::new(None) };
    }

    pub(super) struct ScopedExitCallbackHook;

    impl ScopedExitCallbackHook {
        pub(super) fn install(hook: TestExitCallbackHook) -> Self {
            TEST_EXIT_CALLBACK_HOOK.with(|slot| slot.set(Some(hook)));
            Self
        }
    }

    impl Drop for ScopedExitCallbackHook {
        fn drop(&mut self) {
            TEST_EXIT_CALLBACK_HOOK.with(|slot| slot.set(None));
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::test_exit_hook::ScopedExitCallbackHook;
    use super::*;
    use core::arch::asm;
    use extended_pstate::x86_64::Strategy;
    use extended_pstate::{ExtendedPstatePointer, ExtendedPstateState};
    use starnix_registers::{HeapRegs, RegisterState, RegisterStorageEnum};

    fn make_x64_user_pstate(
        strategy: Strategy,
        mxcsr: u32,
        fcw: u16,
        fsw: u16,
        ftw: u8,
        xmm0: u128,
    ) -> ExtendedPstateState {
        let mut state = ExtendedPstateState::with_strategy(strategy);
        let mut area = state.get_x64_xsave_area();
        area[0..2].copy_from_slice(&fcw.to_le_bytes());
        area[2..4].copy_from_slice(&fsw.to_le_bytes());
        area[4] = ftw;
        area[24..28].copy_from_slice(&mxcsr.to_le_bytes());
        area[160..176].copy_from_slice(&xmm0.to_le_bytes());
        // Leave XSTATE_BV[0] clear when x87 is in its architectural initial configuration so
        // `XRSTOR` keeps `XINUSE[0] == 0` and `XSAVEOPT`/`XSAVE` exercises the clean-x87 fast
        // path; set both x87 (bit 0) and SSE (bit 1) otherwise (ignored by `FXRSTOR`).
        let x87_is_clean = fcw == 0x037f && fsw == 0 && ftw == 0;
        let xstate_bv: u64 = if x87_is_clean { 0x2 } else { 0x3 };
        area[512..520].copy_from_slice(&xstate_bv.to_le_bytes());
        state.set_x64_xsave_area(area);
        state
    }

    #[test]
    fn test_restricted_enter_loop_preserves_x86_64_fp_control() {
        #[repr(C)]
        struct ObservedX64State {
            caller_mxcsr: u32,
            default_mxcsr: u32,
            after_mxcsr: u32,
            caller_fcw: u16,
            after_fcw: u16,
            after_fsw: u16,
            _pad: u16,
            after_fenv: [u8; 28],
            after_xmm0: u128,
        }

        const USER_XMM0: u128 = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
        // User state with unmasked MXCSR=0, unmasked FCW=0, pending x87 exception FSW=0x3801,
        // and non-empty x87 tag word (all 8 x87 registers valid / MMX state).
        let mut user_state = make_x64_user_pstate(
            *extended_pstate::x86_64::PREFERRED_STRATEGY,
            0,
            0,
            0x3801,
            0xff,
            USER_XMM0,
        );
        let mut user_pstate_ptr = ExtendedPstatePointer { extended_pstate: &raw mut user_state };
        let mut restricted_state = zx::sys::zx_restricted_state_t::default();

        // Both default (RNE) and custom (RTZ) caller control words have reserved FCW bit 6 set.
        let caller_cases: [(u32, u16); 2] = [
            (0x1f80, 0x037f), // SysV AMD64 defaults
            (0x7f80, 0x0f7f), // RTZ rounding mode in both MXCSR and FCW
        ];

        for (caller_mxcsr, caller_fcw) in caller_cases {
            let mut observed = ObservedX64State {
                caller_mxcsr,
                default_mxcsr: 0x1f80,
                after_mxcsr: u32::MAX,
                caller_fcw,
                after_fcw: u16::MAX,
                after_fsw: u16::MAX,
                _pad: 0,
                after_fenv: [0u8; 28],
                after_xmm0: 0,
            };
            let status_raw: usize;

            // SAFETY:
            // * `%rsp` is adjusted past the 128-byte SysV red zone and 16-byte aligned before
            //   calling `restricted_enter_loop`, and restored from `%r15` afterwards.
            // * `options = u32::MAX` causes `zx_restricted_enter` to return `ZX_ERR_INVALID_ARGS`
            //   immediately after `restore_extended_pstate` without dereferencing the null context.
            // * Default x87/SSE control state (`fninit`, `MXCSR=0x1f80`) is restored before leaving
            //   the assembly block.
            unsafe {
                asm!(
                    "mov r15, rsp",
                    "sub rsp, 128",
                    "and rsp, -16",
                    "ldmxcsr [r14 + {off_caller_mxcsr}]",
                    "fldcw [r14 + {off_caller_fcw}]",
                    "mov edi, -1",
                    "xor esi, esi",
                    "mov rdx, r12",
                    "mov rcx, r13",
                    "call {enter_loop_fn}",
                    "mov r12d, eax",
                    "stmxcsr [r14 + {off_after_mxcsr}]",
                    "fnstcw [r14 + {off_after_fcw}]",
                    "fnstsw [r14 + {off_after_fsw}]",
                    "fnstenv [r14 + {off_after_fenv}]",
                    "movdqu [r14 + {off_after_xmm0}], xmm0",
                    "fninit",
                    "ldmxcsr [r14 + {off_default_mxcsr}]",
                    "mov rsp, r15",
                    enter_loop_fn = sym restricted_enter_loop,
                    off_caller_mxcsr = const std::mem::offset_of!(ObservedX64State, caller_mxcsr),
                    off_default_mxcsr = const std::mem::offset_of!(ObservedX64State, default_mxcsr),
                    off_after_mxcsr = const std::mem::offset_of!(ObservedX64State, after_mxcsr),
                    off_caller_fcw = const std::mem::offset_of!(ObservedX64State, caller_fcw),
                    off_after_fcw = const std::mem::offset_of!(ObservedX64State, after_fcw),
                    off_after_fsw = const std::mem::offset_of!(ObservedX64State, after_fsw),
                    off_after_fenv = const std::mem::offset_of!(ObservedX64State, after_fenv),
                    off_after_xmm0 = const std::mem::offset_of!(ObservedX64State, after_xmm0),
                    inout("r12") (&raw mut restricted_state as usize) => status_raw,
                    in("r13") &raw mut user_pstate_ptr,
                    in("r14") &raw mut observed,
                    out("r15") _,
                    clobber_abi("C"),
                );
            }

            let status = status_raw as zx::sys::zx_status_t;
            assert_eq!(status, zx::sys::ZX_ERR_INVALID_ARGS);
            assert_eq!(observed.after_mxcsr, caller_mxcsr);
            assert_eq!(observed.after_fcw, caller_fcw);
            assert_eq!(observed.after_fsw, 0);
            let after_ftw = u16::from_le_bytes([observed.after_fenv[8], observed.after_fenv[9]]);
            assert_eq!(after_ftw, 0xffff, "x87 stack should be empty after restricted_enter_loop");
            assert_eq!(
                observed.after_xmm0, USER_XMM0,
                "restore_extended_pstate did not run before zx_restricted_enter"
            );
        }
    }

    #[test]
    fn test_restricted_enter_loop_x86_64_unmasked_user_mxcsr_does_not_leak() {
        let mut user_state = make_x64_user_pstate(
            *extended_pstate::x86_64::PREFERRED_STRATEGY,
            0,
            0,
            0x3801,
            0xff,
            0,
        );
        let mut user_pstate_ptr = ExtendedPstatePointer { extended_pstate: &raw mut user_state };
        let mut restricted_state = zx::sys::zx_restricted_state_t::default();

        // SAFETY: `options = u32::MAX` causes `zx_restricted_enter` to return
        // `ZX_ERR_INVALID_ARGS` immediately without dereferencing the null callback context.
        let status = unsafe {
            restricted_enter_loop(
                u32::MAX,
                std::ptr::null_mut(),
                &raw mut restricted_state,
                &raw mut user_pstate_ptr,
            )
        };
        assert_eq!(status, zx::sys::ZX_ERR_INVALID_ARGS);

        // An inexact f64 division would immediately trap with #XM if user MXCSR=0 leaked.
        let quotient = std::hint::black_box(1.0_f64) / std::hint::black_box(3.0_f64);
        assert!((quotient - (1.0 / 3.0)).abs() < 1e-12);
    }

    /// Exercises `restricted_return_loop`'s x87 and `MXCSR` reset paths directly via a real
    /// restricted-mode entry/exit cycle across both `PREFERRED_STRATEGY` (`XSTATE_BV[0]`) and
    /// `Strategy::FXSave` (`.Lcheck_fxsave_x87`), covering clean x87 and all three dirty/non-default
    /// x87 conditions (`fcw`, `fsw`, and `ftw`).
    #[test]
    fn test_restricted_return_loop_resets_x87_and_mxcsr() {
        #[repr(C)]
        struct CallbackObserved {
            called: bool,
            reason_code: zx::sys::zx_restricted_reason_t,
            mxcsr: u32,
            fcw: u16,
            fsw: u16,
            fenv: [u8; 28],
        }

        unsafe fn capture_hw_fp_state(
            context: *mut RestrictedEnterContext<'_>,
            reason_code: zx::sys::zx_restricted_reason_t,
            _extended_pstate_ptr: *mut ExtendedPstatePointer,
        ) -> bool {
            // SAFETY: The test passes `&raw mut observed` as the opaque `context` pointer.
            let observed = unsafe { &mut *context.cast::<CallbackObserved>() };
            observed.called = true;
            observed.reason_code = reason_code;
            // SAFETY: Reading MXCSR/FCW/FSW/FENV via `stmxcsr`/`fnstcw`/`fnstsw`/`fnstenv` does
            // not trap on pending exceptions, and `fninit` cleans up `fnstenv`'s masking side
            // effect before returning `false` to `.restricted_enter_loop_ret`.
            unsafe {
                asm!(
                    "stmxcsr [rax + {off_mxcsr}]",
                    "fnstcw [rax + {off_fcw}]",
                    "fnstsw [rax + {off_fsw}]",
                    "fnstenv [rax + {off_fenv}]",
                    "fninit",
                    in("rax") observed as *mut CallbackObserved,
                    off_mxcsr = const std::mem::offset_of!(CallbackObserved, mxcsr),
                    off_fcw = const std::mem::offset_of!(CallbackObserved, fcw),
                    off_fsw = const std::mem::offset_of!(CallbackObserved, fsw),
                    off_fenv = const std::mem::offset_of!(CallbackObserved, fenv),
                    options(nostack),
                );
            }
            false
        }

        let _hook = ScopedExitCallbackHook::install(capture_hw_fp_state);

        let mut exception_report = zx::sys::zx_exception_report_t::new_zeroed();
        let mut registers = RegisterState {
            real_registers: RegisterStorageEnum::Heap(HeapRegs::default()),
            orig_rax: 0,
        };
        // A canonical unmapped user address passes Zircon's pre-entry validation and immediately
        // faults back to `restricted_return_loop` with `ZX_RESTRICTED_REASON_EXCEPTION`, preserving
        // the exact FP/x87 state loaded by `restore_extended_pstate`.
        registers.ip = 0x1000;
        let restricted_state = RestrictedState::bind_and_map(&mut registers, &mut exception_report)
            .expect("RestrictedState::bind_and_map");

        let preferred = *extended_pstate::x86_64::PREFERRED_STRATEGY;
        let mut strategies = vec![preferred];
        if preferred != Strategy::FXSave {
            strategies.push(Strategy::FXSave);
        }

        let cases: [(&str, u32, u16, u16, u8); 4] = [
            ("clean x87 and default MXCSR", 0x1f80, 0x037f, 0x0000, 0x00),
            ("unmasked MXCSR and unmasked FCW", 0x0000, 0x0000, 0x0000, 0x00),
            ("default FCW with pending FSW exception", 0x1f80, 0x037f, 0x0001, 0x00),
            ("default FCW/FSW with non-empty FTW", 0x1f80, 0x037f, 0x0000, 0x01),
        ];

        for strategy in strategies {
            for (label, user_mxcsr, user_fcw, user_fsw, user_ftw) in cases {
                registers.ip = 0x1000;
                registers.flags = 0;

                let mut user_state =
                    make_x64_user_pstate(strategy, user_mxcsr, user_fcw, user_fsw, user_ftw, 0);
                let mut user_pstate_ptr =
                    ExtendedPstatePointer { extended_pstate: &raw mut user_state };
                let mut observed = CallbackObserved {
                    called: false,
                    reason_code: u64::MAX,
                    mxcsr: u32::MAX,
                    fcw: u16::MAX,
                    fsw: u16::MAX,
                    fenv: [0u8; 28],
                };

                // SAFETY:
                // * `restricted_state` is bound and mapped for this thread and outlives this call.
                // * `ScopedExitCallbackHook` intercepts `restricted_exit_callback_c` with the
                //   matching `CallbackObserved` pointer and returns `false` on the first exit.
                // * `user_pstate_ptr` points to valid `ExtendedPstateState` storage for `strategy`.
                let status = unsafe {
                    restricted_enter_loop(
                        RESTRICTED_ENTER_OPTIONS,
                        (&raw mut observed).cast::<RestrictedEnterContext<'_>>(),
                        restricted_state.bound_state.as_ptr(),
                        &raw mut user_pstate_ptr,
                    )
                };
                assert_eq!(
                    status,
                    zx::sys::ZX_OK,
                    "{strategy:?} / {label}: restricted_enter_loop failed"
                );
                assert!(
                    observed.called,
                    "{strategy:?} / {label}: restricted_exit_callback_c was not invoked"
                );
                assert_eq!(
                    observed.reason_code,
                    zx::sys::ZX_RESTRICTED_REASON_EXCEPTION,
                    "{strategy:?} / {label}: unexpected restricted exit reason"
                );
                assert_eq!(
                    observed.mxcsr, 0x1f80,
                    "{strategy:?} / {label}: MXCSR was not reset before callback"
                );
                assert_eq!(
                    observed.fcw, 0x037f,
                    "{strategy:?} / {label}: x87 FCW was not reset before callback"
                );
                assert_eq!(
                    observed.fsw, 0,
                    "{strategy:?} / {label}: x87 FSW was not cleared before callback"
                );
                let observed_ftw = u16::from_le_bytes([observed.fenv[8], observed.fenv[9]]);
                assert_eq!(
                    observed_ftw, 0xffff,
                    "{strategy:?} / {label}: x87 FTW was not empty before callback"
                );

                // Confirm `save_extended_pstate` captured the user's state before resets ran.
                let saved_area = user_state.get_x64_xsave_area();
                let saved_mxcsr = u32::from_le_bytes([
                    saved_area[24],
                    saved_area[25],
                    saved_area[26],
                    saved_area[27],
                ]);
                assert_eq!(
                    saved_mxcsr, user_mxcsr,
                    "{strategy:?} / {label}: saved user MXCSR mismatch"
                );
                let x87_is_clean = user_fcw == 0x037f && user_fsw == 0 && user_ftw == 0;
                // Under XSAVE/XSAVEOPT, non-initial x87 state must set XSTATE_BV[0] = 1 (clean x87
                // sets 0 on hardware, though emulators such as QEMU TCG may conservatively set 1).
                if strategy != Strategy::FXSave && !x87_is_clean {
                    let saved_xstate_bv =
                        u64::from_le_bytes(saved_area[512..520].try_into().unwrap());
                    assert_eq!(
                        saved_xstate_bv & 1,
                        1,
                        "{strategy:?} / {label}: dirty x87 did not set XSTATE_BV[0]"
                    );
                }
                let saved_fcw = u16::from_le_bytes([saved_area[0], saved_area[1]]);
                let saved_fsw = u16::from_le_bytes([saved_area[2], saved_area[3]]);
                let saved_ftw = saved_area[4];
                assert_eq!(
                    saved_fcw & 0x003f,
                    user_fcw & 0x003f,
                    "{strategy:?} / {label}: saved user FCW exception masks mismatch"
                );
                assert_eq!(saved_fsw, user_fsw, "{strategy:?} / {label}: saved user FSW mismatch");
                assert_eq!(saved_ftw, user_ftw, "{strategy:?} / {label}: saved user FTW mismatch");
            }
        }
    }
}

#[cfg(all(test, target_arch = "riscv64"))]
mod tests {
    use super::test_exit_hook::ScopedExitCallbackHook;
    use super::*;
    use core::arch::asm;
    use extended_pstate::{ExtendedPstatePointer, ExtendedPstateState};
    use starnix_registers::{HeapRegs, RegisterState, RegisterStorageEnum};

    #[repr(C)]
    struct ObservedRiscvState {
        caller_fs: [u64; 12],
        after_fs: [u64; 12],
        after_f0: u64,
        after_vstart: u64,
        caller_fcsr: u32,
        after_fcsr: u32,
    }

    /// Invokes `restricted_enter_loop` with `fs0`..`fs11` and `fcsr` seeded to
    /// `caller_fs`/`caller_fcsr`, captures the post-call register state, and resets both
    /// `vstart` and `fcsr` to `0` before returning to Rust.
    ///
    /// # Safety
    /// The caller must satisfy `restricted_enter_loop`'s preconditions for
    /// `(enter_options, callback_context, restricted_state, user_pstate_ptr)` (either an
    /// invalid `enter_options` causing `zx_restricted_enter` to fail immediately without
    /// dereferencing `callback_context`, or a bound `restricted_state` paired with an active
    /// `ScopedExitCallbackHook` compatible with `callback_context`).
    unsafe fn call_restricted_enter_loop_with_fp_state(
        enter_options: u32,
        callback_context: *mut RestrictedEnterContext<'_>,
        restricted_state: *mut zx::sys::zx_restricted_state_t,
        user_pstate_ptr: *mut ExtendedPstatePointer,
        caller_fs: [u64; 12],
        caller_fcsr: u32,
    ) -> (zx::sys::zx_status_t, ObservedRiscvState) {
        let mut observed = ObservedRiscvState {
            caller_fs,
            after_fs: [0u64; 12],
            after_f0: 0,
            after_vstart: u64::MAX,
            caller_fcsr,
            after_fcsr: u32::MAX,
        };
        let status_raw: usize;

        // SAFETY:
        // * `s2`..`s6` are callee-saved in LP64D and preserved across `restricted_enter_loop`.
        // * The caller guarantees `(enter_options, callback_context, restricted_state,
        //   user_pstate_ptr)` satisfy `restricted_enter_loop`'s preconditions.
        // * Callee-saved FP registers seeded by this block (`f8`, `f9`, `f18`..`f27`) are
        //   declared clobbered, and both `vstart` and `fcsr` are reset to 0 before leaving
        //   the assembly block.
        unsafe {
            asm!(
                "fld  fs0, {off_caller_fs} +  0*8(s4)",
                "fld  fs1, {off_caller_fs} +  1*8(s4)",
                "fld  fs2, {off_caller_fs} +  2*8(s4)",
                "fld  fs3, {off_caller_fs} +  3*8(s4)",
                "fld  fs4, {off_caller_fs} +  4*8(s4)",
                "fld  fs5, {off_caller_fs} +  5*8(s4)",
                "fld  fs6, {off_caller_fs} +  6*8(s4)",
                "fld  fs7, {off_caller_fs} +  7*8(s4)",
                "fld  fs8, {off_caller_fs} +  8*8(s4)",
                "fld  fs9, {off_caller_fs} +  9*8(s4)",
                "fld fs10, {off_caller_fs} + 10*8(s4)",
                "fld fs11, {off_caller_fs} + 11*8(s4)",
                "lw t0, {off_caller_fcsr}(s4)",
                "fscsr t0",
                "sext.w a0, s6",
                "mv a1, s5",
                "mv a2, s2",
                "mv a3, s3",
                "call {enter_loop_fn}",
                "mv s5, a0",
                "fsd  fs0, {off_after_fs} +  0*8(s4)",
                "fsd  fs1, {off_after_fs} +  1*8(s4)",
                "fsd  fs2, {off_after_fs} +  2*8(s4)",
                "fsd  fs3, {off_after_fs} +  3*8(s4)",
                "fsd  fs4, {off_after_fs} +  4*8(s4)",
                "fsd  fs5, {off_after_fs} +  5*8(s4)",
                "fsd  fs6, {off_after_fs} +  6*8(s4)",
                "fsd  fs7, {off_after_fs} +  7*8(s4)",
                "fsd  fs8, {off_after_fs} +  8*8(s4)",
                "fsd  fs9, {off_after_fs} +  9*8(s4)",
                "fsd fs10, {off_after_fs} + 10*8(s4)",
                "fsd fs11, {off_after_fs} + 11*8(s4)",
                "fsd f0, {off_after_f0}(s4)",
                "csrr t0, vstart",
                "sd t0, {off_after_vstart}(s4)",
                "frcsr t0",
                "sw t0, {off_after_fcsr}(s4)",
                "csrw vstart, zero",
                "fscsr zero",
                enter_loop_fn = sym restricted_enter_loop,
                off_caller_fs = const std::mem::offset_of!(ObservedRiscvState, caller_fs),
                off_after_fs = const std::mem::offset_of!(ObservedRiscvState, after_fs),
                off_after_f0 = const std::mem::offset_of!(ObservedRiscvState, after_f0),
                off_after_vstart = const std::mem::offset_of!(ObservedRiscvState, after_vstart),
                off_caller_fcsr = const std::mem::offset_of!(ObservedRiscvState, caller_fcsr),
                off_after_fcsr = const std::mem::offset_of!(ObservedRiscvState, after_fcsr),
                in("s2") restricted_state,
                in("s3") user_pstate_ptr,
                in("s4") &raw mut observed,
                inout("s5") (callback_context as usize) => status_raw,
                in("s6") enter_options,
                clobber_abi("C"),
                out("f8") _, out("f9") _,
                out("f18") _, out("f19") _, out("f20") _, out("f21") _,
                out("f22") _, out("f23") _, out("f24") _, out("f25") _,
                out("f26") _, out("f27") _,
            );
        }

        (status_raw as zx::sys::zx_status_t, observed)
    }

    #[test]
    fn test_restricted_enter_loop_preserves_riscv64_callee_saved_fp_state() {
        let mut caller_fs = [0u64; 12];
        for (i, reg) in caller_fs.iter_mut().enumerate() {
            *reg = 0x1122_3344_5566_7700 + i as u64;
        }

        // Exercise both equal and unequal branches of check-before-write fcsr restoration.
        let fcsr_cases: [(u32, u32); 4] = [
            (0x00, 0x25), // default caller fcsr vs user RTZ + accrued flags
            (0x20, 0x00), // caller RTZ vs user default
            (0x40, 0x6f), // caller RDN vs user RUP + accrued flags
            (0x20, 0x20), // matching non-zero fcsr values
        ];

        for (caller_fcsr, user_fcsr) in fcsr_cases {
            let mut user_state = ExtendedPstateState::default();
            let user_rv = user_state.get_riscv64_state_mut();
            for (i, reg) in user_rv.fp_registers.iter_mut().enumerate() {
                *reg = 0x8899_aabb_ccdd_ee00 + i as u64;
            }
            user_rv.fcsr = user_fcsr;
            // Seed a non-zero restricted-mode `vstart` so `restore_extended_pstate` loads it
            // before `zx_restricted_enter` fails, verifying `.restricted_enter_loop_ret` resets
            // `vstart` to 0 per the RVV ABI.
            user_rv.vcsrs.vstart = 3;
            let expected_f0 = user_rv.fp_registers[0];

            let mut user_pstate_ptr =
                ExtendedPstatePointer { extended_pstate: &raw mut user_state };
            let mut restricted_state = zx::sys::zx_restricted_state_t::default();

            // SAFETY: `options = u32::MAX` causes `zx_restricted_enter` to return
            // `ZX_ERR_INVALID_ARGS` immediately after `restore_extended_pstate` without
            // dereferencing the null callback context.
            let (status, observed) = unsafe {
                call_restricted_enter_loop_with_fp_state(
                    u32::MAX,
                    std::ptr::null_mut(),
                    &raw mut restricted_state,
                    &raw mut user_pstate_ptr,
                    caller_fs,
                    caller_fcsr,
                )
            };

            assert_eq!(status, zx::sys::ZX_ERR_INVALID_ARGS);
            assert_eq!(observed.after_fs, caller_fs);
            assert_eq!(
                observed.after_fcsr, caller_fcsr,
                "caller fcsr mismatch for case ({caller_fcsr:#x}, {user_fcsr:#x})"
            );
            assert_eq!(observed.after_vstart, 0, "user vstart leaked to caller");
            assert_eq!(
                observed.after_f0, expected_f0,
                "restore_extended_pstate did not run before zx_restricted_enter"
            );
        }
    }

    /// Exercises `restricted_return_loop`'s `fcsr` reset (and `save_extended_pstate`'s `vstart`
    /// zeroing) plus `.restricted_enter_loop_ret`'s caller `fs0`-`fs11`/`fcsr` restoration across
    /// a real restricted-mode entry/exit cycle.
    #[test]
    fn test_restricted_return_loop_resets_fcsr_and_vstart() {
        #[repr(C)]
        struct CallbackObserved {
            called: bool,
            reason_code: zx::sys::zx_restricted_reason_t,
            fcsr: u32,
            vstart: u64,
        }

        unsafe fn capture_hw_fp_state(
            context: *mut RestrictedEnterContext<'_>,
            reason_code: zx::sys::zx_restricted_reason_t,
            _extended_pstate_ptr: *mut ExtendedPstatePointer,
        ) -> bool {
            // SAFETY: The test passes `&raw mut callback_observed` as the opaque `context` pointer.
            let observed = unsafe { &mut *context.cast::<CallbackObserved>() };
            observed.called = true;
            observed.reason_code = reason_code;
            // SAFETY: Reading `fcsr` and `vstart` has no side effects. Clearing both afterwards
            // ensures clean ABI state before returning to `.restricted_enter_loop_ret` even if a
            // regression left either non-zero.
            unsafe {
                asm!(
                    "frcsr {fcsr}",
                    "csrr {vstart}, vstart",
                    "csrw vstart, zero",
                    "fscsr zero",
                    fcsr = out(reg) observed.fcsr,
                    vstart = out(reg) observed.vstart,
                    options(nomem, nostack),
                );
            }
            false
        }

        let _hook = ScopedExitCallbackHook::install(capture_hw_fp_state);

        let mut exception_report = zx::sys::zx_exception_report_t::new_zeroed();
        let mut registers = RegisterState {
            real_registers: RegisterStorageEnum::Heap(HeapRegs::default()),
            orig_a0: 0,
        };
        // A canonical unmapped user address passes Zircon's pre-entry validation and immediately
        // faults back to `restricted_return_loop` with `ZX_RESTRICTED_REASON_EXCEPTION`, preserving
        // the exact FP/vector state loaded by `restore_extended_pstate`.
        registers.pc = 0x1000;
        let restricted_state = RestrictedState::bind_and_map(&mut registers, &mut exception_report)
            .expect("RestrictedState::bind_and_map");

        let mut caller_fs = [0u64; 12];
        for (i, reg) in caller_fs.iter_mut().enumerate() {
            *reg = 0x1122_3344_5566_7700 + i as u64;
        }

        let cases: [(&str, u32, u32, u64); 4] = [
            ("default caller and default user fcsr", 0x00, 0x00, 0),
            ("default caller vs user RTZ+flags and non-zero vstart", 0x00, 0x25, 3),
            ("caller RTZ vs distinct user RUP+flags and non-zero vstart", 0x20, 0x6f, 2),
            ("caller RTZ vs default user fcsr and non-zero vstart", 0x20, 0x00, 1),
        ];

        for (label, caller_fcsr, user_fcsr, user_vstart) in cases {
            registers.pc = 0x1000;

            let mut user_state = ExtendedPstateState::default();
            let user_rv = user_state.get_riscv64_state_mut();
            for (i, reg) in user_rv.fp_registers.iter_mut().enumerate() {
                *reg = 0x8899_aabb_ccdd_ee00 + i as u64;
            }
            user_rv.fcsr = user_fcsr;
            user_rv.vcsrs.vstart = user_vstart;

            let mut user_pstate_ptr =
                ExtendedPstatePointer { extended_pstate: &raw mut user_state };
            let mut callback_observed = CallbackObserved {
                called: false,
                reason_code: u64::MAX,
                fcsr: u32::MAX,
                vstart: u64::MAX,
            };

            // SAFETY: `restricted_state` is bound and mapped for this thread;
            // `ScopedExitCallbackHook` intercepts `restricted_exit_callback_c` with
            // `callback_observed` and returns `false` on the first restricted exit.
            let (status, observed) = unsafe {
                call_restricted_enter_loop_with_fp_state(
                    RESTRICTED_ENTER_OPTIONS,
                    (&raw mut callback_observed).cast::<RestrictedEnterContext<'_>>(),
                    restricted_state.bound_state.as_ptr(),
                    &raw mut user_pstate_ptr,
                    caller_fs,
                    caller_fcsr,
                )
            };

            assert_eq!(status, zx::sys::ZX_OK, "{label}: restricted_enter_loop failed");
            assert!(
                callback_observed.called,
                "{label}: restricted_exit_callback_c was not invoked"
            );
            assert_eq!(
                callback_observed.reason_code,
                zx::sys::ZX_RESTRICTED_REASON_EXCEPTION,
                "{label}: unexpected restricted exit reason"
            );
            assert_eq!(callback_observed.fcsr, 0, "{label}: fcsr was not reset before callback");
            assert_eq!(
                callback_observed.vstart, 0,
                "{label}: vstart was not zeroed before callback"
            );

            // Confirm `save_extended_pstate` captured the user's fcsr and vstart before resets ran.
            assert_eq!(
                user_state.get_riscv64_state().fcsr,
                user_fcsr,
                "{label}: saved user fcsr mismatch"
            );
            assert_eq!(
                user_state.get_riscv64_state().vcsrs.vstart,
                user_vstart,
                "{label}: saved user vstart mismatch"
            );

            // Confirm caller's callee-saved fs0-fs11 and fcsr were restored and vstart is 0.
            assert_eq!(observed.after_fs, caller_fs, "{label}: caller fs0-fs11 mismatch");
            assert_eq!(observed.after_fcsr, caller_fcsr, "{label}: caller fcsr mismatch");
            assert_eq!(observed.after_vstart, 0, "{label}: vstart leaked to caller");
        }
    }
}
