// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::arch::signal_handling::{
    RED_ZONE_SIZE, SIG_STACK_SIZE, SignalStackFrame, align_stack_pointer, restore_registers,
    set_sigreturn_register, sigreturn_address,
};
use crate::mm::{MemoryAccessor, MemoryAccessorExt};
use crate::ptrace::StopState;
use crate::signals::{KernelSignal, KernelSignalInfo, SignalDetail, SignalInfo, SignalState};
use crate::task::{CurrentTask, ExitStatus, Task, TaskFlags, TaskWriteGuard, ThreadState, Waiter};
use starnix_logging::{log_info, log_trace, log_warn};
use starnix_registers::RegisterStorageEnum;
use starnix_syscalls::SyscallResult;
use starnix_uapi::errors::{EINTR, ERESTART_RESTARTBLOCK, Errno};
use starnix_uapi::resource_limits::Resource;
use starnix_uapi::signals::{
    SIGABRT, SIGALRM, SIGBUS, SIGCHLD, SIGCONT, SIGFPE, SIGHUP, SIGILL, SIGINT, SIGIO, SIGKILL,
    SIGPIPE, SIGPROF, SIGPWR, SIGQUIT, SIGSEGV, SIGSTKFLT, SIGSTOP, SIGSYS, SIGTERM, SIGTRAP,
    SIGTSTP, SIGTTIN, SIGTTOU, SIGURG, SIGUSR1, SIGUSR2, SIGVTALRM, SIGWINCH, SIGXCPU, SIGXFSZ,
    SigSet, sigaltstack_contains_pointer,
};
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::{
    SA_NODEFER, SA_ONSTACK, SA_RESETHAND, SA_SIGINFO, SIG_DFL, SIG_IGN, errno, error, sigaction_t,
};
use std::sync::atomic::Ordering;

/// Indicates where in the signal queue a signal should go.  Signals
/// can jump the queue when being injected by tools like ptrace.
#[derive(PartialEq)]
enum SignalPriority {
    First,
    Last,
}

// `send_signal*()` calls below may fail only for real-time signals (with EAGAIN). They are
// expected to succeed for all other signals.

/// Enqueues `signal_info` at the front of `task`'s signal queue and wakes `task`.
///
/// Callers must not hold `ThreadGroupMutableStateLock`, as delivering `SIGKILL` or waking the
/// thread group acquires the target thread group's write lock.
pub fn send_signal_first(task: &Task, task_state: TaskWriteGuard<'_>, signal_info: SignalInfo) {
    send_signal_prio(
        task,
        task_state,
        signal_info.into(),
        SignalPriority::First,
        /* force_wake = */ true,
    )
    .expect("send_signal(SignalPriority::First) is not expected to fail")
}

/// Sends a standard (non-real-time) `signal_info` to `task`.
///
/// Callers must not hold `ThreadGroupMutableStateLock`, as delivering `SIGKILL` or waking the
/// thread group acquires the target thread group's write lock.
pub fn send_standard_signal(task: &Task, signal_info: SignalInfo) {
    debug_assert!(!signal_info.signal.is_real_time());
    let state = task.write();
    send_signal_prio(
        task,
        state,
        signal_info.into(),
        SignalPriority::Last,
        /* force_wake = */ false,
    )
    .expect("send_signal(SignalPriority::Last) is not expected to fail for standard signals.")
}

/// Sends `signal_info` to `task`.
///
/// May only fail for real-time signals (with `EAGAIN` when `RLIMIT_SIGPENDING` is reached) and
/// always succeeds for standard signals.
///
/// Callers must not hold `ThreadGroupMutableStateLock`, as delivering `SIGKILL` or waking the
/// thread group acquires the target thread group's write lock.
pub fn send_signal(task: &Task, signal_info: SignalInfo) -> Result<(), Errno> {
    let state = task.write();
    send_signal_prio(
        task,
        state,
        signal_info.into(),
        SignalPriority::Last,
        /* force_wake = */ false,
    )
}

pub fn send_freeze_signal(task: &Task) -> Result<(), Errno> {
    let state = task.write();
    if !task.is_running() || task.flags().contains(TaskFlags::EXITED) {
        return Ok(());
    }
    send_signal_prio(
        task,
        state,
        KernelSignalInfo::Freeze,
        SignalPriority::First,
        /* force_wake = */ true,
    )
}

fn send_signal_prio<'a>(
    task: &'a Task,
    mut task_state: TaskWriteGuard<'a>,
    kernel_signal_info: KernelSignalInfo,
    prio: SignalPriority,
    force_wake: bool,
) -> Result<(), Errno> {
    let mut tg_state = None;
    let (signal_info, signal, is_masked, was_masked, is_real_time, sigaction, action) =
        match kernel_signal_info {
            KernelSignalInfo::User(ref user_signal_info) => {
                if (!task_state.is_ptraced() || user_signal_info.signal == SIGKILL)
                    && task.thread_group().ignores_signal(user_signal_info)
                {
                    return Ok(());
                }
                if user_signal_info.signal == SIGKILL {
                    drop(task_state);
                    // Synchronously transition the thread group to Exiting and interrupt all
                    // member tasks.
                    task.thread_group().write().force_exit_for_sigkill(user_signal_info.clone());
                    return Ok(());
                }
                if prio != SignalPriority::First
                    && matches!(
                        user_signal_info.signal,
                        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU | SIGCONT
                    )
                {
                    drop(task_state);
                    // Hold the thread group write lock across clearing conflicting signals,
                    // enqueuing this signal, and updating stop state so concurrent stop/continue
                    // signals cannot interleave out of order.
                    let guard = task.thread_group().write();
                    let ignores_signal = guard.base.ignores_signal(user_signal_info);
                    if !ignores_signal && user_signal_info.signal != SIGCONT {
                        guard.clear_conflicting_stop_or_continue_signals(user_signal_info.signal);
                    }
                    task_state = task.write();
                    if !task_state.is_ptraced() && ignores_signal {
                        return Ok(());
                    }
                    tg_state = Some(guard);
                }
                let signal = user_signal_info.signal;
                // `SignalPriority::First` is used only to enqueue `ptrace` signals (re-injected
                // via `PTRACE_CONT`), which must not unmask the signal or reset its disposition at
                // enqueue time; `deliver_signal` will prepare forced signals if they reach
                // delivery.
                let sigaction = if prio != SignalPriority::First {
                    // Unmasks blocked forced signals and resets blocked or ignored forced signals
                    // to `SIG_DFL` (no-op for unforced signals).
                    prepare_forced_signal(task, &mut task_state, user_signal_info)
                } else {
                    task.get_signal_action(signal)
                };
                let is_masked = task_state.is_signal_masked(signal);
                let was_masked = task_state.is_signal_masked_by_saved_mask(signal);
                let action = action_for_signal(user_signal_info, sigaction);
                (
                    Some(user_signal_info.clone()),
                    Some(signal),
                    is_masked,
                    was_masked,
                    signal.is_real_time(),
                    Some(sigaction),
                    Some(action),
                )
            }
            KernelSignalInfo::Freeze => (None, None, false, false, false, None, None),
        };

    if is_real_time
        && prio != SignalPriority::First
        && !signal_info.as_ref().is_some_and(SignalInfo::is_timer)
    {
        if task_state.pending_signal_count()
            >= task.thread_group().get_rlimit(Resource::SIGPENDING) as usize
        {
            return error!(EAGAIN);
        }
    }

    // If the signal is ignored then it doesn't need to be queued, except the following 2 cases:
    //  1. The signal is blocked by the current or the original mask. The signal may be unmasked
    //     later, see `SigtimedwaitTest.IgnoredUnmaskedSignal` gvisor test.
    //  2. The task is ptraced. In this case we want to queue the signal for signal-delivery-stop.
    let is_queued = action.is_none()
        || action != Some(DeliveryAction::Ignore)
        || is_masked
        || was_masked
        || task_state.is_ptraced();
    let mut enqueued = false;
    if is_queued {
        match kernel_signal_info {
            KernelSignalInfo::User(ref signal_info) => {
                if prio == SignalPriority::First {
                    task_state.enqueue_signal_front(signal_info.clone());
                    enqueued = true;
                } else {
                    enqueued = task_state.enqueue_signal(signal_info.clone());
                }
            }
            KernelSignalInfo::Freeze => {
                task_state.enqueue_kernel_signal(KernelSignal::Freeze);
                enqueued = true;
            }
        }
    }

    drop(task_state);

    let can_deliver = !is_masked || signal_info.as_ref().is_some_and(|info| info.force);
    let must_interrupt = action.is_none_or(|action| action.must_interrupt(sigaction));

    // Unstop the process for SIGCONT. Also unstop for forced waking, which the only caller
    // of send_signal_first wants it to do.
    if signal == Some(SIGCONT) && prio != SignalPriority::First {
        let guard = tg_state.expect("thread group lock held for SIGCONT");
        guard.wake_for_sigcont(signal_info.expect("signal_info present for SIGCONT"));
    } else {
        drop(tg_state);
        if force_wake {
            task.thread_group().set_stopped(StopState::Waking, signal_info);
        }
    }
    if force_wake {
        task.write().set_stopped(
            StopState::Waking,
            /* siginfo = */ None,
            /* current_task = */ None,
            /* event = */ None,
        );
    }

    // Wake the task if the queued signal can be delivered immediately (i.e. it is unmasked, or is
    // a `SignalPriority::First` forced signal that skipped `prepare_forced_signal` above) and its
    // delivery action requires interrupting the task.
    if enqueued && can_deliver && must_interrupt {
        // Note that any potential signal handler will be executed before the task returns from the
        // suspend (from the perspective of user space).
        task.interrupt();
    }

    Ok(())
}

/// Represents the action to take when signal is delivered.
///
/// See https://man7.org/linux/man-pages/man7/signal.7.html.
#[derive(Debug, PartialEq)]
pub enum DeliveryAction {
    Ignore,
    CallHandler,
    Terminate,
    CoreDump,
    Stop,
    Continue,
}

impl DeliveryAction {
    /// Returns whether the target task must be interrupted to execute the action.
    ///
    /// The task is not interrupted for the Continue action, nor for a signal that is ignored by
    /// default. A signal explicitly ignored with `SIG_IGN` does interrupt: it is only queued when a
    /// task blocks it or is ptraced, and both of those cases need the task to wake up.
    pub fn must_interrupt(&self, sigaction: Option<sigaction_t>) -> bool {
        match *self {
            Self::Continue => false,
            Self::Ignore => sigaction.map_or(false, |sa| sa.sa_handler == SIG_IGN),
            _ => true,
        }
    }
}

pub fn action_for_signal(siginfo: &SignalInfo, sigaction: sigaction_t) -> DeliveryAction {
    let handler = if siginfo.force && sigaction.sa_handler == SIG_IGN {
        SIG_DFL
    } else {
        sigaction.sa_handler
    };
    match handler {
        SIG_DFL => match siginfo.signal {
            SIGCHLD | SIGURG | SIGWINCH => DeliveryAction::Ignore,
            SIGHUP | SIGINT | SIGKILL | SIGPIPE | SIGALRM | SIGTERM | SIGUSR1 | SIGUSR2
            | SIGPROF | SIGVTALRM | SIGSTKFLT | SIGIO | SIGPWR => DeliveryAction::Terminate,
            sig if sig.is_real_time() => DeliveryAction::Terminate,
            SIGQUIT | SIGILL | SIGABRT | SIGFPE | SIGSEGV | SIGBUS | SIGSYS | SIGTRAP | SIGXCPU
            | SIGXFSZ => DeliveryAction::CoreDump,
            SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => DeliveryAction::Stop,
            SIGCONT => DeliveryAction::Continue,
            _ => panic!("Unknown signal"),
        },
        SIG_IGN => DeliveryAction::Ignore,
        _ => DeliveryAction::CallHandler,
    }
}

/// Dequeues and handles a pending signal for `current_task`.
pub fn dequeue_signal(current_task: &mut CurrentTask) {
    loop {
        if !current_task.task.should_check_for_pending_signals() {
            return;
        }

        let group_state = current_task.task.thread_group().read();
        let mut task_state = current_task.task.write();
        // This code is occasionally executed as the task is stopping. Stopping /
        // stopped threads should not get signals.
        if group_state.base.load_stopped().is_stopping_or_stopped()
            || current_task.task.load_stopped().is_stopping_or_stopped()
        {
            return;
        }

        // Handle pending freeze signals before restarting syscalls or restoring a temporary signal
        // mask, then loop to deliver any remaining signals before returning to userspace.
        if let Some(kernel_signal) = task_state.take_kernel_signal() {
            let KernelSignal::Freeze = kernel_signal;
            let waiter = Waiter::new();
            // Record the freeze waiter before dropping `task_state` so a concurrent `thaw()`
            // during the transition into `waiter.freeze()` still notifies it.
            task_state.set_active_freeze_waiter(waiter.clone());
            drop(task_state);
            drop(group_state);
            let _clear_freeze_waiter = scopeguard::guard((), |()| {
                current_task.write().clear_active_freeze_waiter();
            });

            waiter.freeze(current_task);
            drop(_clear_freeze_waiter);
            if current_task.is_exitted() {
                return;
            }
            continue;
        }

        let siginfo = task_state.take_any_signal();
        prepare_to_restart_syscall(
            &mut current_task.thread_state,
            siginfo.as_ref().map(|siginfo| {
                current_task.task.thread_group().signal_actions().get(siginfo.signal)
            }),
        );

        if let Some(ref siginfo) = siginfo {
            if task_state.ptrace_on_signal_consume() && siginfo.signal != SIGKILL {
                // Indicate we will be stopping for ptrace at the next opportunity.
                // Whether you actually deliver the signal is now up to ptrace, so
                // we can return.
                task_state.set_stopped(
                    StopState::SignalDeliveryStopping,
                    Some(siginfo.clone()),
                    None,
                    None,
                );
                return;
            }
        }

        // A syscall may have been waiting with a temporary mask which should be used to dequeue the
        // signal, but after the signal has been dequeued the old mask should be restored.
        task_state.restore_signal_mask();
        drop(group_state);

        if let Some(siginfo) = siginfo {
            let outcome = deliver_signal(current_task, task_state, siginfo, None);
            outcome.apply(current_task);
        }
        return;
    }
}

struct SignalHandlerState {
    stack_pointer: u64,
    signal_number: u64,
    siginfo_args: Option<(u64, u64)>,
    handler_addr: u64,
    sigreturn_addr: u64,
}

enum SignalDeliveryOutcome {
    None,
    Kill(ExitStatus),
    EnterHandler(SignalHandlerState),
}

impl SignalDeliveryOutcome {
    fn apply(self, current_task: &mut CurrentTask) {
        match self {
            Self::None => {}
            Self::Kill(status) => current_task.kill_thread_group(status),
            Self::EnterHandler(state) => {
                let registers = &mut current_task.thread_state.registers;
                set_sigreturn_register(registers, state.sigreturn_addr);
                registers.set_stack_pointer_register(state.stack_pointer);
                registers.set_arg0_register(state.signal_number);
                if let Some((arg1, arg2)) = state.siginfo_args {
                    registers.set_arg1_register(arg1);
                    registers.set_arg2_register(arg2);
                }
                registers.set_instruction_pointer_register(state.handler_addr);
                // TODO(https://fxbug.dev/413070731): Verify and update the logic in resetting the
                // flags.
                registers.reset_flags();
            }
        }
    }
}

fn deliver_signal(
    current_task: &CurrentTask,
    mut task_state: TaskWriteGuard<'_>,
    mut siginfo: SignalInfo,
    restricted_exception: Option<zx::ExceptionReport>,
) -> SignalDeliveryOutcome {
    let task = &current_task.task;
    loop {
        // Ignore unforced signals that `init` (PID 1) does not handle, such as a `SIGSTOP` that
        // was queued for signal-delivery-stop while `init` was ptraced and later dequeued after
        // the tracer detached.
        // Note: This differs from Linux, which only filters catchable signals at delivery time
        // (because it does not retain whether a queued `SIGSTOP` was forced) and therefore stops
        // `init` if a `SIGSTOP` queued while ptraced is dequeued after detach.
        if task.thread_group().ignores_signal(&siginfo) {
            return SignalDeliveryOutcome::None;
        }
        let signal = siginfo.signal;
        let sigaction = prepare_forced_signal(task, &mut task_state, &siginfo);

        let action = action_for_signal(&siginfo, sigaction);
        log_trace!("handling signal {:?} with action {:?}", siginfo, action);
        match action {
            DeliveryAction::Ignore => {}
            DeliveryAction::CallHandler => {
                // Reset the signal handler before dispatching if `SA_RESETHAND` was set, so the
                // disposition is restored to `SIG_DFL` even if frame setup or handler entry faults.
                if sigaction.sa_flags & (SA_RESETHAND as u64) != 0 {
                    let new_sigaction = sigaction_t {
                        sa_handler: SIG_DFL,
                        sa_flags: sigaction.sa_flags & !(SA_RESETHAND as u64),
                        ..sigaction
                    };
                    task.thread_group().signal_actions().set(signal, new_sigaction);
                }
                let core_dump_during_shutdown = task.kernel().is_shutting_down()
                    && action_for_signal(&siginfo, sigaction_t::default())
                        == DeliveryAction::CoreDump;
                let handler_state = match dispatch_signal_handler(
                    current_task,
                    task_state.signals_mut(),
                    siginfo,
                    sigaction,
                ) {
                    Ok(state) => state,
                    Err(err) => {
                        log_warn!("failed to deliver signal {:?}: {:?}", signal, err);
                        if signal == SIGSEGV {
                            task.thread_group()
                                .signal_actions()
                                .set(SIGSEGV, sigaction_t::default());
                        }
                        siginfo = SignalInfo::forced(SIGSEGV);
                        continue;
                    }
                };
                if core_dump_during_shutdown {
                    task_state.set_flags(TaskFlags::IN_CORE_DUMP_SIGNAL_HANDLER, true);
                }
                return SignalDeliveryOutcome::EnterHandler(handler_state);
            }
            DeliveryAction::Terminate => {
                // Release the signals lock. [`ThreadGroup::exit`] sends signals to threads which
                // will include this one and cause a deadlock re-acquiring the signals lock.
                drop(task_state);
                return SignalDeliveryOutcome::Kill(ExitStatus::Kill(siginfo.signal));
            }
            DeliveryAction::CoreDump => {
                let signal = siginfo.signal;
                let fault_addr = match siginfo.detail {
                    SignalDetail::SigFault { addr } => Some(addr),
                    _ => None,
                };
                task_state.core_dump_signal = Some(siginfo);
                drop(task_state);
                if let Some(exception) = restricted_exception {
                    log_info!(
                        registers:?=&current_task.thread_state.registers,
                        exception:?=exception;
                        // LINT.IfChange(restricted_mode_core_dump_tefmo)
                        "Restricted mode exception caused core dump",
                        // LINT.ThenChange(//tools/testing/tefmocheck/string_in_log_check.go:restricted_mode_core_dump_tefmo)
                    );
                    if let Some(addr) = fault_addr {
                        if let Ok(mm) = task.mm() {
                            mm.log_memory_map(task, UserAddress::from(addr));
                        }
                    }
                }
                return SignalDeliveryOutcome::Kill(ExitStatus::CoreDump(signal));
            }
            DeliveryAction::Stop => {
                task.stop_in_delivery.store(true, Ordering::Release);
                drop(task_state);
                task.thread_group().write().stop_tasks(task, siginfo);
            }
            DeliveryAction::Continue => {
                // Nothing to do. Effect already happened when the signal was raised.
            }
        };
        break;
    }
    SignalDeliveryOutcome::None
}

/// If `siginfo` is a forced signal and `siginfo.signal` is currently blocked or ignored
/// (`SIG_IGN`), unmasks `siginfo.signal` and resets its handler to `SIG_DFL`, returning the
/// resulting `sigaction_t`.
///
/// From <https://man7.org/linux/man-pages/man2/sigprocmask.2.html>:
///
///   If SIGBUS, SIGFPE, SIGILL, or SIGSEGV are generated while they are blocked, the result is
///   undefined, unless the signal was generated by kill(2), sigqueue(3), or raise(3).
///
/// From <https://man7.org/linux/man-pages/man2/sigaction.2.html>:
///
///   According to POSIX, the behavior of a process is undefined after it ignores a SIGFPE, SIGILL,
///   or SIGSEGV signal that was not generated by kill(2) or raise(3).
///
/// Linux behaviour is to unmask the signal and reset its handler to `SIG_DFL`.
fn prepare_forced_signal(
    task: &Task,
    task_state: &mut TaskWriteGuard<'_>,
    siginfo: &SignalInfo,
) -> sigaction_t {
    let signal = siginfo.signal;
    let signal_actions = task.thread_group().signal_actions();
    let mut sigaction = signal_actions.get(signal);
    let masked_signals = task_state.signal_mask();
    if siginfo.force && (masked_signals.has_signal(signal) || sigaction.sa_handler == SIG_IGN) {
        task_state.set_signal_mask(masked_signals & !SigSet::from(signal));
        sigaction.sa_handler = SIG_DFL;
        signal_actions.set(signal, sigaction);
    }
    sigaction
}

/// Delivers a synchronous kernel signal ([`SignalInfo`]) immediately, unmasking it and resetting
/// its disposition to [`SIG_DFL`] if it is currently blocked or [`SIG_IGN`].
///
/// If `restricted_exception` is [`Some`], the [`zx::ExceptionReport`] and task memory map are
/// logged when the signal results in a core dump.
pub fn force_signal(
    current_task: &mut CurrentTask,
    mut siginfo: SignalInfo,
    restricted_exception: Option<zx::ExceptionReport>,
) {
    siginfo.force = true;
    let mut task_state = current_task.task.write();
    prepare_forced_signal(&current_task.task, &mut task_state, &siginfo);
    if task_state.ptrace_on_signal_consume() && siginfo.signal != SIGKILL {
        task_state.set_stopped(
            StopState::SignalDeliveryStopping,
            Some(siginfo),
            Some(current_task),
            /* event = */ None,
        );
        return;
    }

    let outcome = deliver_signal(current_task, task_state, siginfo, restricted_exception);
    outcome.apply(current_task);
}

/// Prepares `current` state to execute the signal handler stored in `action`.
///
/// This function stores the state required to restore after the signal handler on the stack.
fn dispatch_signal_handler(
    current_task: &CurrentTask,
    signal_state: &mut SignalState,
    siginfo: SignalInfo,
    action: sigaction_t,
) -> Result<SignalHandlerState, Errno> {
    let registers = &current_task.thread_state.registers;
    let extended_pstate = &current_task.thread_state.extended_pstate;
    let stack_pointer_register = registers.stack_pointer_register();
    let on_sigaltstack = signal_state.alt_stack.is_some_and(|sigaltstack| {
        sigaltstack_contains_pointer(&sigaltstack, stack_pointer_register)
    });
    let main_stack = stack_pointer_register.checked_sub(RED_ZONE_SIZE);
    let stack_bottom = if (action.sa_flags & SA_ONSTACK as u64) != 0 {
        match signal_state.alt_stack {
            Some(sigaltstack) => {
                // Only install the sigaltstack if the stack pointer is not already in it.
                if on_sigaltstack {
                    main_stack
                } else {
                    // Since the stack grows down, the size is added to the ss_sp when
                    // calculating the "bottom" of the stack.
                    // Use the main stack if sigaltstack overflows.
                    sigaltstack
                        .ss_sp
                        .addr
                        .checked_add(sigaltstack.ss_size)
                        .map(|sp| sp as u64)
                        .or(main_stack)
                }
            }
            None => main_stack,
        }
    } else {
        main_stack
    }
    .ok_or_else(|| errno!(EINVAL))?;

    let stack_pointer =
        align_stack_pointer(stack_bottom.checked_sub(SIG_STACK_SIZE as u64).ok_or_else(|| {
            errno!(
                EINVAL,
                format!(
                    "Subtracting SIG_STACK_SIZE ({}) from stack bottom ({}) overflowed",
                    SIG_STACK_SIZE, stack_bottom
                )
            )
        })?);

    // Check that if the stack pointer is inside altstack, the entire signal stack is inside
    // altstack.
    if let Some(alt_stack) = signal_state.alt_stack {
        if sigaltstack_contains_pointer(&alt_stack, stack_pointer)
            != (on_sigaltstack || sigaltstack_contains_pointer(&alt_stack, stack_bottom))
        {
            return error!(EINVAL);
        }
    }

    let sigreturn_addr = sigreturn_address(&current_task.task)?;
    let signal_stack_frame = SignalStackFrame::new(
        registers,
        extended_pstate,
        signal_state,
        &siginfo,
        action,
        UserAddress::from(stack_pointer),
    )?;

    // Write the signal stack frame using unified usercopy so hot signal paths avoid acquiring
    // `mm.state` and issuing a `zx_vmo_write` syscall.
    current_task.write_memory(UserAddress::from(stack_pointer), signal_stack_frame.as_bytes())?;

    let mut mask: SigSet = action.sa_mask.into();
    if action.sa_flags & (SA_NODEFER as u64) == 0 {
        mask = mask | siginfo.signal.into();
    }

    // Preserve the existing mask when handling a nested signal
    signal_state.set_mask(mask | signal_state.mask());

    let siginfo_args = ((action.sa_flags & SA_SIGINFO as u64) != 0).then(|| {
        (
            stack_pointer + memoffset::offset_of!(SignalStackFrame, siginfo_bytes) as u64,
            stack_pointer + memoffset::offset_of!(SignalStackFrame, context) as u64,
        )
    });

    Ok(SignalHandlerState {
        stack_pointer,
        signal_number: siginfo.signal.number() as u64,
        siginfo_args,
        handler_addr: action.sa_handler.addr,
        sigreturn_addr,
    })
}

pub fn restore_from_signal_handler(current_task: &mut CurrentTask) -> Result<(), Errno> {
    // Read the signal stack frame from memory.
    let signal_frame_address = UserAddress::from(align_stack_pointer(
        current_task.thread_state.registers.stack_pointer_register(),
    ));
    let signal_stack_bytes =
        current_task.read_memory_to_array::<SIG_STACK_SIZE>(signal_frame_address)?;

    // Grab the registers state from the stack frame.
    let signal_stack_frame = SignalStackFrame::from_bytes(signal_stack_bytes);
    restore_registers(current_task, &signal_stack_frame, signal_frame_address)?;

    // Restore the stored signal mask.
    let mut task_state = current_task.write();
    task_state.set_signal_mask(signal_stack_frame.get_signal_mask());
    task_state.set_flags(TaskFlags::IN_CORE_DUMP_SIGNAL_HANDLER, false);

    Ok(())
}

/// Maybe adjust a task's registers to restart a syscall once the task switches back to userspace,
/// based on whether the task previously had a syscall return with an error code indicating that a
/// restart was required.
pub fn prepare_to_restart_syscall(
    thread_state: &mut ThreadState<RegisterStorageEnum>,
    sigaction: Option<sigaction_t>,
) {
    // Taking the value ensures each syscall is only considered for restart once.
    let Some(err) = thread_state.restart_code.take() else {
        // Don't interact with register state at all unless other kernel code indicates that we may
        // need to restart.
        return;
    };

    if err.should_restart(sigaction) {
        // This error code is returned for system calls that need restart_syscall() to adjust time
        // related arguments when the syscall is restarted. Other syscall restarts can be dispatched
        // directly to the original syscall implementation.
        if err == ERESTART_RESTARTBLOCK {
            thread_state.registers.prepare_for_custom_restart();
        } else {
            thread_state.registers.restore_original_return_register();
        }

        // TODO(https://fxbug.dev/388051291) figure out whether Linux relies on registers here
        thread_state.registers.rewind_syscall_instruction();
    } else {
        thread_state.registers.set_return_register(EINTR.return_value());
    }
}

/// Returns the vDSO `sigreturn` trampoline address for `vdso_base`, or `0` when the vDSO has
/// been unmapped (`vdso_base.is_null()`).
#[cfg(any(not(target_arch = "x86_64"), test))]
pub(crate) fn compute_vdso_sigreturn_address(vdso_base: UserAddress, sigreturn_offset: u64) -> u64 {
    if vdso_base.is_null() { 0 } else { vdso_base.ptr() as u64 + sigreturn_offset }
}

pub fn sys_restart_syscall(current_task: &mut CurrentTask) -> Result<SyscallResult, Errno> {
    match current_task.thread_state.syscall_restart_func.take() {
        Some(f) => f(current_task),
        None => {
            // This may indicate a bug where a syscall returns ERESTART_RESTARTBLOCK without
            // setting a restart func. But it can also be triggered by userspace, e.g. by directly
            // calling restart_syscall or injecting an ERESTART_RESTARTBLOCK error through ptrace.
            log_warn!("restart_syscall called, but nothing to restart");
            error!(EINTR)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::memory::MemoryObject;
    use crate::mm::{DesiredAddress, MappingName, MappingOptions, ProtectionFlags};
    use crate::testing::spawn_kernel_and_run;
    use starnix_uapi::SI_USER;
    use std::sync::{Arc, Barrier};

    #[::fuchsia::test]
    async fn test_dequeue_signal_does_not_lock_mm_state() {
        spawn_kernel_and_run(async |current_task| {
            const STACK_SIZE: usize = 0x4000;
            const HANDLER_ADDRESS: UserAddress = UserAddress::const_from(0x00BADDAD);

            let mm = Arc::clone(current_task.mm().expect("task has mm"));
            let stack_base = mm
                .map_memory(
                    DesiredAddress::Any,
                    MemoryObject::from(
                        zx::Vmo::create(STACK_SIZE as u64).expect("failed to create stack VMO"),
                    )
                    .into(),
                    0,
                    STACK_SIZE,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::empty(),
                    MappingName::Stack,
                )
                .expect("failed to map stack VMO");
            let stack_address = (stack_base + (STACK_SIZE - 16)).expect("stack address overflow");
            current_task
                .thread_state
                .registers
                .set_stack_pointer_register(stack_address.ptr() as u64);

            // Pre-fault the stack mapping so unified usercopy completes on the fast path.
            current_task
                .write_memory(stack_base, &[0u8; STACK_SIZE])
                .expect("failed to pre-fault stack");

            current_task.thread_group().signal_actions().set(
                SIGUSR1,
                sigaction_t {
                    sa_flags: SA_SIGINFO as u64,
                    sa_handler: HANDLER_ADDRESS.into(),
                    ..sigaction_t::default()
                },
            );
            current_task.write().enqueue_signal(SignalInfo::with_detail(
                SIGUSR1,
                SI_USER as i32,
                SignalDetail::None,
            ));

            // Hold `mm.state` exclusively on another thread while delivering the signal. Signal
            // delivery must complete via unified usercopy without waiting on `mm.state`.
            let locked = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let holder = {
                let mm = Arc::clone(&mm);
                let locked = Arc::clone(&locked);
                let release = Arc::clone(&release);
                std::thread::spawn(move || {
                    let _guard = mm.state.write();
                    locked.wait();
                    release.wait();
                })
            };

            locked.wait();
            dequeue_signal(current_task);
            release.wait();
            holder.join().expect("mm lock holder failed");

            assert_eq!(
                current_task.thread_state.registers.instruction_pointer_register(),
                HANDLER_ADDRESS.ptr() as u64
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dequeue_signal_delivers_user_signal_after_freeze() {
        spawn_kernel_and_run(async |current_task| {
            let mut child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            {
                let mut state = child.write();
                state.enqueue_kernel_signal(KernelSignal::Freeze);
                state.enqueue_signal(SignalInfo::kernel(SIGTERM));
            }

            let child_task = Arc::clone(&child.task);
            let thawer = std::thread::spawn(move || {
                while !child_task.read().is_frozen() {
                    std::thread::yield_now();
                }
                child_task.write().thaw();
            });

            dequeue_signal(&mut child);
            thawer.join().expect("join thawer");

            assert_eq!(child.exit_status(), Some(ExitStatus::Kill(SIGTERM)));
            assert!(!child.read().is_frozen());
        })
        .await;
    }
}
