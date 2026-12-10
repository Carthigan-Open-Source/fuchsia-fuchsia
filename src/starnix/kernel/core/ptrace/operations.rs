// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::arch::execution::new_syscall_from_state;
use crate::mm::{IOVecPtr, MemoryAccessor, MemoryAccessorExt};
use crate::ptrace::{
    PtraceAttachType, PtraceCoreState, PtraceEvent, PtraceEventData, PtraceOptions, PtraceState,
    PtraceStatus, StopState,
};
use crate::security;
use crate::signals::{
    SignalDetail, SignalInfo, UncheckedSignalInfo, send_signal_first, send_standard_signal,
};
use crate::task::{
    CurrentTask, Pid, PidTableGuard, Task, TaskBuilder, TaskMutableState, TaskWriteGuard,
    ThreadGroup, ThreadState,
};
use starnix_logging::track_stub;
use starnix_registers::HeapRegs;
use starnix_syscalls::SyscallResult;
use starnix_syscalls::decls::SyscallDecl;
use starnix_uapi::auth::PTRACE_MODE_ATTACH_REALCREDS;
use starnix_uapi::elf::ElfNoteType;
use starnix_uapi::errors::{Errno, ErrnoResultExt};
use starnix_uapi::signals::{SIGKILL, SIGSTOP, SIGTRAP, SigSet, Signal, UncheckedSignal};
use starnix_uapi::user_address::{LongPtr, UserAddress, UserRef};
use starnix_uapi::{
    PTRACE_CONT, PTRACE_DETACH, PTRACE_GET_SYSCALL_INFO, PTRACE_GETEVENTMSG, PTRACE_GETREGSET,
    PTRACE_GETSIGINFO, PTRACE_GETSIGMASK, PTRACE_INTERRUPT, PTRACE_KILL, PTRACE_LISTEN,
    PTRACE_O_EXITKILL, PTRACE_O_TRACECLONE, PTRACE_O_TRACEEXEC, PTRACE_O_TRACEEXIT,
    PTRACE_O_TRACEFORK, PTRACE_O_TRACESYSGOOD, PTRACE_O_TRACEVFORK, PTRACE_O_TRACEVFORKDONE,
    PTRACE_PEEKDATA, PTRACE_PEEKTEXT, PTRACE_PEEKUSR, PTRACE_POKEDATA, PTRACE_POKETEXT,
    PTRACE_POKEUSR, PTRACE_SETOPTIONS, PTRACE_SETREGSET, PTRACE_SETSIGINFO, PTRACE_SETSIGMASK,
    PTRACE_SYSCALL, PTRACE_SYSCALL_INFO_ENTRY, PTRACE_SYSCALL_INFO_EXIT, PTRACE_SYSCALL_INFO_NONE,
    errno, error, ptrace_syscall_info, uapi,
};
use zerocopy::IntoBytes;

use std::sync::Arc;
use std::sync::atomic::Ordering;

#[cfg(target_arch = "x86_64")]
use starnix_uapi::{PTRACE_GETREGS, user};

#[derive(Copy, Clone)]
pub enum PtraceTracer<'a> {
    /// Tracer thread group is exiting, which detaches all its tracees.
    Exiting(&'a ThreadGroup),
    /// Tracer invoked a ptrace syscall.
    Syscall(&'a Arc<Task>),
}

impl<'a> PtraceTracer<'a> {
    fn thread_group(self) -> &'a ThreadGroup {
        match self {
            PtraceTracer::Exiting(tg) => tg,
            PtraceTracer::Syscall(task) => &task.thread_group,
        }
    }

    fn matches_task(self, task: &Arc<Task>) -> bool {
        match self {
            PtraceTracer::Syscall(expected_task) => task == expected_task,
            PtraceTracer::Exiting(expected_tg) => &*task.thread_group == expected_tg,
        }
    }
}

/// Indicates the way that [`ptrace_cont`] resumes a stopped tracee.
///
/// Regardless of how it was resumed, an attached tracee stops for signals and ptrace events. The
/// variants differ only in whether the tracee also stops at syscalls and whether the tracer
/// detaches.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum PtraceResumeType {
    /// Resumed with PTRACE_CONT.
    Continue,
    /// Resumed with PTRACE_SYSCALL, which also stops at the next syscall entry or exit.
    TraceSyscalls,
    /// Resumed with PTRACE_DETACH, or detached because the tracer is exiting.
    Detach,
}

/// Continues the target thread, optionally detaching from it.
///
/// # Arguments
/// * `tracer` - The context of the tracer performing the operation.
/// * `tracee` - The target thread to continue.
/// * `data` - Is treated as it is in PTRACE_CONT.
/// * `resume_type` - How to resume the tracee. See [`PtraceResumeType`].
fn ptrace_cont(
    tracer: PtraceTracer<'_>,
    tracee: &Task,
    data: &UserAddress,
    resume_type: PtraceResumeType,
) -> Result<(), Errno> {
    let data = data.ptr() as u64;
    let new_state;
    let mut siginfo = if data != 0 {
        let signal = Signal::try_from(UncheckedSignal::new(data))?;
        Some(SignalInfo::kernel(signal))
    } else {
        None
    };

    let mut state = tracee.write();

    // Verify under lock that we are still the tracer.
    // This check is performed under the tracee task lock to prevent races where the tracee
    // is concurrently detached or re-attached to another tracer in the window between our
    // initial check (e.g. in ptrace_dispatch or wait_on_pid) and when we actually execute
    // the continuation. This ensures we don't accidentally control a task we no longer trace,
    // or interfere with another tracer's control.
    {
        let ptrace = state.ptrace.as_ref().ok_or_else(|| errno!(ESRCH))?;
        let tracer_tg = ptrace.core_state.thread_group.upgrade().ok_or_else(|| errno!(ESRCH))?;
        let tracer_task = ptrace.core_state.task.upgrade();
        let is_match = match tracer_task {
            Some(tracer_task) if !tracer_task.is_exitted() => tracer.matches_task(&tracer_task),
            _ => tracer.thread_group() == &*tracer_tg,
        };
        if !is_match {
            return error!(ESRCH);
        }
    }
    let is_listen = state.is_ptrace_listening();

    if tracee.load_stopped().is_waking_or_awake() && !is_listen {
        if matches!((resume_type, tracer), (PtraceResumeType::Detach, PtraceTracer::Exiting(_))) {
            // If the tracer thread group is exiting, we must force-detach even if the
            // tracee is currently running (waking/awake), otherwise the tracee would
            // be left permanently attached to a dead tracer.
            state.clear_ptrace();
            return Ok(());
        }
        // Manual PTRACE_DETACH via syscall (tracer is CurrentTask) is not allowed
        // on running tracees and returns EIO.
        return error!(EIO);
    }

    if !state.can_accept_ptrace_commands() && resume_type != PtraceResumeType::Detach {
        return error!(ESRCH);
    }

    tracee
        .trace_syscalls
        .write(&state)
        .store(resume_type == PtraceResumeType::TraceSyscalls, Ordering::Relaxed);

    let signal_mask = state.signal_mask();
    if let Some(ptrace) = &mut state.ptrace {
        if let Some(si) = &mut siginfo {
            // If the tracer resumes the tracee with the same signal number (or one already
            // updated via `PTRACE_SETSIGINFO`), preserve `last_signal`'s `siginfo_t` details
            // and `force` state; otherwise replace `last_signal` with the newly injected
            // signal so details and `force` from the stopping signal do not leak.
            // Note: Suppressing unforced `SIGSTOP` / `SIGKILL` here when resuming `init` (PID 1)
            // differs from Linux, where signals injected via `PTRACE_CONT` / `PTRACE_DETACH`
            // bypass send-time filtering and only catchable signals are filtered at delivery time.
            match &mut ptrace.last_signal {
                Some(last_signal) if last_signal.signal == si.signal => {
                    if tracee.thread_group().ignores_signal(last_signal) {
                        siginfo = None;
                    } else {
                        *si = last_signal.clone();
                    }
                }
                last_signal => {
                    if tracee.thread_group().ignores_signal(si) {
                        siginfo = None;
                    } else if let Some(last_signal) = last_signal {
                        *last_signal = si.clone();
                    }
                }
            }
        }
        if let Some(si) = &siginfo {
            new_state = if !signal_mask.has_signal(si.signal) || si.force {
                PtraceStatus::Continuing
            } else {
                PtraceStatus::Default
            };
        } else {
            new_state = PtraceStatus::Default;
            ptrace.last_signal = None;
            ptrace.event_data = None;
        }
        ptrace.stop_status = new_state;

        if is_listen {
            state.notify_ptracees();
        }
    }

    if let Some(siginfo) = siginfo {
        // This will wake up the task for us, and also release state
        send_signal_first(&tracee, state, siginfo);
    } else {
        state.set_stopped(StopState::Waking, None, None, None);
        drop(state);
        tracee.thread_group().set_stopped(StopState::Waking, None);
    }
    if resume_type == PtraceResumeType::Detach {
        tracee.write().clear_ptrace();
    }
    Ok(())
}

/// Locks `tracee` and returns its state, or fails with ESRCH if `tracer` is not its tracer.
///
/// The tracee can be detached, or attached to another tracer, after the check in
/// `ptrace_dispatch`, so requests check again while holding the tracee lock, as `ptrace_cont`
/// does.
fn lock_tracee<'a>(
    tracer: &Arc<ThreadGroup>,
    tracee: &'a Task,
) -> Result<TaskWriteGuard<'a>, Errno> {
    let state = tracee.write();
    if !state.ptrace.as_ref().is_some_and(|ptrace| ptrace.core_state.is_traced_by(tracer)) {
        return error!(ESRCH);
    }
    Ok(state)
}

fn ptrace_interrupt(tracer: &Arc<ThreadGroup>, tracee: &Task) -> Result<(), Errno> {
    let mut state = lock_tracee(tracer, tracee)?;
    if let Some(ptrace) = &mut state.ptrace {
        if !ptrace.is_seized() {
            return error!(EIO);
        }
        let status = ptrace.stop_status.clone();
        ptrace.stop_status = PtraceStatus::Default;
        let event_data = Some(PtraceEventData::new_from_event(PtraceEvent::Stop, 0));
        if status == PtraceStatus::Listening {
            let signal = ptrace.last_signal.clone();
            // "If the tracee was already stopped by a signal and PTRACE_LISTEN
            // was sent to it, the tracee stops with PTRACE_EVENT_STOP and
            // WSTOPSIG(status) returns the stop signal"
            state.set_stopped(StopState::PtraceEventStopped, signal, None, event_data);
        } else {
            state.set_stopped(
                StopState::PtraceEventStopping,
                Some(SignalInfo::kernel(SIGTRAP)),
                None,
                event_data,
            );
            drop(state);
            tracee.interrupt();
        }
    }
    Ok(())
}

fn ptrace_listen(tracer: &Arc<ThreadGroup>, tracee: &Task) -> Result<(), Errno> {
    let mut state = lock_tracee(tracer, tracee)?;
    if let Some(ptrace) = &mut state.ptrace {
        if !ptrace.is_seized()
            || (ptrace.last_signal_waitable
                && ptrace
                    .event_data
                    .as_ref()
                    .is_some_and(|event_data| event_data.event != PtraceEvent::Stop))
        {
            return error!(EIO);
        }
        ptrace.stop_status = PtraceStatus::Listening;
    }
    Ok(())
}

pub fn ptrace_detach(
    pids: &mut PidTableGuard<'_>,
    tracer: PtraceTracer<'_>,
    tracee: &Task,
    data: &UserAddress,
) -> Result<(), Errno> {
    let thread_group = tracer.thread_group();
    {
        let mut ptracees = thread_group.ptracees.lock();
        ptrace_cont(tracer, tracee, &data, PtraceResumeType::Detach)?;
        ptracees.remove(&tracee.persistent_info);
    }
    let zombie_notification = thread_group.write().zombie_ptracees.detach(pids, &tracee.tid);
    if let Some(zombie_notification) = zombie_notification {
        zombie_notification.deliver(pids);
    }
    Ok(())
}

/// Returns an (i32, ptrace_syscall_info) pair.  The ptrace_syscall_info is
/// the info associated with the syscall that the target task is currently
/// blocked on, The i32 is (per ptrace(2)) "the number of bytes available to
/// be written by the kernel.  If the size of the data to be written by the
/// kernel exceeds the size specified by the addr argument, the output data
/// is truncated."; ptrace(PTRACE_GET_SYSCALL_INFO) returns that value"
fn get_target_syscall(
    target: &Task,
    state: &TaskMutableState,
) -> Result<(i32, ptrace_syscall_info), Errno> {
    #[cfg(target_arch = "x86_64")]
    let arch = starnix_uapi::AUDIT_ARCH_X86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = starnix_uapi::AUDIT_ARCH_AARCH64;
    #[cfg(target_arch = "riscv64")]
    let arch = starnix_uapi::AUDIT_ARCH_RISCV64;

    let mut info = ptrace_syscall_info { arch, ..Default::default() };
    let mut info_len = memoffset::offset_of!(ptrace_syscall_info, __bindgen_anon_1);

    match &state.captured_thread_state {
        Some(captured) => {
            let registers = captured.thread_state.registers.clone();
            info.instruction_pointer = registers.instruction_pointer_register();
            info.stack_pointer = registers.stack_pointer_register();
            match target.load_stopped() {
                StopState::SyscallEnterStopped => {
                    let syscall_decl = SyscallDecl::from_number(registers.syscall_register());
                    let syscall = new_syscall_from_state(syscall_decl, &captured.thread_state);
                    info.op = PTRACE_SYSCALL_INFO_ENTRY as u8;
                    let entry = linux_uapi::ptrace_syscall_info__bindgen_ty_1__bindgen_ty_1 {
                        nr: syscall.decl.number,
                        args: [
                            syscall.arg0.raw(),
                            syscall.arg1.raw(),
                            syscall.arg2.raw(),
                            syscall.arg3.raw(),
                            syscall.arg4.raw(),
                            syscall.arg5.raw(),
                        ],
                    };
                    info_len += memoffset::offset_of!(
                        linux_uapi::ptrace_syscall_info__bindgen_ty_1__bindgen_ty_1,
                        args
                    ) + std::mem::size_of_val(&entry.args);
                    info.__bindgen_anon_1.entry = entry;
                }
                StopState::SyscallExitStopped => {
                    info.op = PTRACE_SYSCALL_INFO_EXIT as u8;
                    let exit = linux_uapi::ptrace_syscall_info__bindgen_ty_1__bindgen_ty_2 {
                        rval: registers.return_register() as i64,
                        is_error: state
                            .ptrace
                            .as_ref()
                            .map_or(0, |ptrace| ptrace.last_syscall_was_error as u8),
                        ..Default::default()
                    };
                    info_len += memoffset::offset_of!(
                        linux_uapi::ptrace_syscall_info__bindgen_ty_1__bindgen_ty_2,
                        is_error
                    ) + std::mem::size_of_val(&exit.is_error);
                    info.__bindgen_anon_1.exit = exit;
                }
                _ => {
                    info.op = PTRACE_SYSCALL_INFO_NONE as u8;
                }
            };
        }
        _ => (),
    }
    Ok((info_len as i32, info))
}

/// For all ptrace requests that require an attached tracee
pub fn ptrace_dispatch(
    current_task: &mut CurrentTask,
    request: u32,
    pid: &Pid,
    addr: UserAddress,
    data: UserAddress,
) -> Result<SyscallResult, Errno> {
    let tracee = pid.get_task()?;
    let tracer = current_task.thread_group();

    // Every request handled here requires that the caller is the tracee's tracer, including
    // requests such as PTRACE_KILL that do not require the tracee to be stopped.
    let is_tracer =
        tracee.read().ptrace.as_ref().is_some_and(|ptrace| ptrace.core_state.is_traced_by(tracer));
    if !is_tracer {
        return error!(ESRCH);
    }

    // These requests may be run without the thread in a stop state, or
    // check the stop state themselves.
    match request {
        PTRACE_KILL => {
            let siginfo = SignalInfo::with_detail(
                SIGKILL,
                (SIGTRAP.number() | PTRACE_KILL << 8) as i32,
                SignalDetail::None,
            );
            // Unlike send_standard_signal(), send_signal_first() takes the already-locked tracee.
            // SIGKILL is never queued, so both deliver it the same way.
            send_signal_first(&tracee, lock_tracee(tracer, &tracee)?, siginfo);
            return Ok(starnix_syscalls::SUCCESS);
        }
        PTRACE_INTERRUPT => {
            ptrace_interrupt(tracer, tracee.as_ref())?;
            return Ok(starnix_syscalls::SUCCESS);
        }
        PTRACE_LISTEN => {
            ptrace_listen(tracer, &tracee)?;
            return Ok(starnix_syscalls::SUCCESS);
        }
        PTRACE_CONT => {
            ptrace_cont(
                PtraceTracer::Syscall(&current_task.task),
                tracee.as_ref(),
                &data,
                PtraceResumeType::Continue,
            )?;
            return Ok(starnix_syscalls::SUCCESS);
        }
        PTRACE_SYSCALL => {
            ptrace_cont(
                PtraceTracer::Syscall(&current_task.task),
                tracee.as_ref(),
                &data,
                PtraceResumeType::TraceSyscalls,
            )?;
            return Ok(starnix_syscalls::SUCCESS);
        }
        PTRACE_DETACH => {
            let mut pids = current_task.kernel().pids.lock();
            ptrace_detach(
                &mut pids,
                PtraceTracer::Syscall(&current_task.task),
                tracee.as_ref(),
                &data,
            )?;
            return Ok(starnix_syscalls::SUCCESS);
        }
        _ => {}
    }

    // The remaining requests (to be added) require the thread to be stopped.
    let mut state = lock_tracee(tracer, &tracee)?;
    if !state.can_accept_ptrace_commands() {
        return error!(ESRCH);
    }

    match request {
        PTRACE_PEEKDATA | PTRACE_PEEKTEXT => {
            if state.captured_thread_state.is_none() {
                return error!(ESRCH);
            }

            // NB: The behavior of the syscall is different from the behavior in ptrace(2),
            // which is provided by libc.
            let src = LongPtr::new(addr);
            let val = tracee.read_object(src)?;

            let dst = LongPtr::new(data);
            current_task.write_object(dst, &val)?;
            Ok(starnix_syscalls::SUCCESS)
        }
        PTRACE_POKEDATA | PTRACE_POKETEXT => {
            if state.captured_thread_state.is_none() {
                return error!(ESRCH);
            }

            let bytes = data.ptr().to_ne_bytes();

            tracee.mm()?.force_write_memory(current_task.kernel(), addr, &bytes)?;

            Ok(starnix_syscalls::SUCCESS)
        }
        PTRACE_PEEKUSR => {
            let Some(captured) = &mut state.captured_thread_state else {
                return error!(ESRCH);
            };

            let dst = LongPtr::new(data);
            let val = ptrace_peekuser(&mut captured.thread_state, addr.ptr() as usize)?;
            current_task.write_object(dst, &(val as u64))?;
            return Ok(starnix_syscalls::SUCCESS);
        }
        PTRACE_POKEUSR => {
            ptrace_pokeuser(&mut *state, data.ptr() as usize, addr.ptr() as usize)?;
            return Ok(starnix_syscalls::SUCCESS);
        }
        PTRACE_GETREGSET => {
            if let Some(ref mut captured) = state.captured_thread_state {
                let uiv = IOVecPtr::new(data);
                let mut iv = current_task.read_object(uiv)?;
                let base = iv.iov_base.addr;
                let mut len = iv.iov_len as usize;
                ptrace_getregset(
                    current_task,
                    &captured.thread_state,
                    ElfNoteType::try_from(addr.ptr() as usize)?,
                    base,
                    &mut len,
                )?;
                iv.iov_len = len as u64;
                current_task.write_object(uiv, &iv)?;
                return Ok(starnix_syscalls::SUCCESS);
            }
            error!(ESRCH)
        }
        PTRACE_SETREGSET => {
            if let Some(ref mut captured) = state.captured_thread_state {
                captured.dirty = true;
                let uiv = IOVecPtr::new(data);
                let iv = current_task.read_object(uiv)?;
                let base = iv.iov_base.addr;
                let len = iv.iov_len as usize;
                ptrace_setregset(
                    current_task,
                    &mut captured.thread_state,
                    ElfNoteType::try_from(addr.ptr() as usize)?,
                    base,
                    len,
                )?;
                return Ok(starnix_syscalls::SUCCESS);
            }
            error!(ESRCH)
        }
        #[cfg(target_arch = "x86_64")]
        PTRACE_GETREGS => {
            if let Some(captured) = &mut state.captured_thread_state {
                let mut len = usize::MAX;
                ptrace_getregset(
                    current_task,
                    &captured.thread_state,
                    ElfNoteType::PrStatus,
                    data.ptr() as u64,
                    &mut len,
                )?;
                return Ok(starnix_syscalls::SUCCESS);
            }
            error!(ESRCH)
        }
        PTRACE_SETSIGMASK => {
            // addr is the size of the buffer pointed to
            // by data, but has to be sizeof(sigset_t).
            if addr.ptr() != std::mem::size_of::<SigSet>() {
                return error!(EINVAL);
            }
            // sigset comes from *data.
            let src: UserRef<SigSet> = UserRef::from(data);
            let val = current_task.read_object(src)?;
            state.set_signal_mask(val);

            Ok(starnix_syscalls::SUCCESS)
        }
        PTRACE_GETSIGMASK => {
            // addr is the size of the buffer pointed to
            // by data, but has to be sizeof(sigset_t).
            if addr.ptr() != std::mem::size_of::<SigSet>() {
                return error!(EINVAL);
            }
            // sigset goes in *data.
            let dst: UserRef<SigSet> = UserRef::from(data);
            let val = state.signal_mask();
            current_task.write_object(dst, &val)?;
            Ok(starnix_syscalls::SUCCESS)
        }
        PTRACE_GETSIGINFO => {
            if let Some(ptrace) = &state.ptrace {
                if let Some(signal) = ptrace.last_signal.as_ref() {
                    let dst = UserRef::<uapi::siginfo_t>::new(data);
                    signal.write(current_task, dst)?;
                } else {
                    return error!(EINVAL);
                }
            }
            Ok(starnix_syscalls::SUCCESS)
        }
        PTRACE_SETSIGINFO => {
            let mut siginfo: SignalInfo =
                UncheckedSignalInfo::read_from_siginfo(current_task, data)?.try_into()?;
            if let Some(ptrace) = &mut state.ptrace {
                if let Some(last_signal) = &ptrace.last_signal {
                    if last_signal.signal == siginfo.signal {
                        siginfo.force = last_signal.force;
                    }
                }
                ptrace.last_signal = Some(siginfo);
            }
            Ok(starnix_syscalls::SUCCESS)
        }
        PTRACE_GET_SYSCALL_INFO => {
            if state.ptrace.is_some() {
                let (size, info) = get_target_syscall(&tracee, &state)?;
                let dst: UserRef<ptrace_syscall_info> = UserRef::from(data);
                let len = std::cmp::min(std::mem::size_of::<ptrace_syscall_info>(), addr.ptr());
                // SAFETY: ptrace_syscall_info does not implement FromBytes/IntoBytes,
                // so this has to happen manually.
                let src = unsafe {
                    std::slice::from_raw_parts(
                        &info as *const ptrace_syscall_info as *const u8,
                        len as usize,
                    )
                };
                current_task.write_memory(dst.addr(), src)?;
                Ok(size.into())
            } else {
                error!(ESRCH)
            }
        }
        PTRACE_SETOPTIONS => {
            let mask = data.ptr() as u32;
            // This is what we currently support.
            if mask != 0
                && (mask
                    & !(PTRACE_O_TRACESYSGOOD
                        | PTRACE_O_TRACECLONE
                        | PTRACE_O_TRACEFORK
                        | PTRACE_O_TRACEVFORK
                        | PTRACE_O_TRACEVFORKDONE
                        | PTRACE_O_TRACEEXEC
                        | PTRACE_O_TRACEEXIT
                        | PTRACE_O_EXITKILL)
                    != 0)
            {
                track_stub!(TODO("https://fxbug.dev/322874463"), "ptrace(PTRACE_SETOPTIONS)", mask);
                return error!(ENOSYS);
            }
            if let Some(ptrace) = &mut state.ptrace {
                ptrace.set_options_from_bits(mask)?;
            }
            Ok(starnix_syscalls::SUCCESS)
        }
        PTRACE_GETEVENTMSG => {
            if let Some(ptrace) = &state.ptrace {
                if let Some(event_data) = &ptrace.event_data {
                    let dst = LongPtr::new(data);
                    current_task.write_object(dst, &event_data.msg)?;
                    return Ok(starnix_syscalls::SUCCESS);
                }
            }
            error!(EIO)
        }
        _ => {
            track_stub!(TODO("https://fxbug.dev/322874463"), "ptrace", request);
            error!(ENOSYS)
        }
    }
}

/// Makes the given thread group trace the given task, optionally queuing an initial signal while
/// holding the tracee's lock, and then notifies the tracer's lifecycle waiters.
///
/// `initial_signal` is enqueued without waking or interrupting `task`, so it is only valid for an
/// unspawned task.
fn do_attach(
    thread_group: &ThreadGroup,
    task: &Arc<Task>,
    ptrace_state: Box<PtraceState>,
    initial_signal: Option<SignalInfo>,
) -> Result<(), Errno> {
    debug_assert!(std::sync::Weak::ptr_eq(
        &ptrace_state.core_state.thread_group,
        &thread_group.weak_self
    ));
    debug_assert!(initial_signal.is_none() || !task.is_spawned());
    {
        let mut ptracees = thread_group.ptracees.lock();

        if !thread_group.is_running() {
            return error!(ESRCH);
        }

        let process_state = &mut task.thread_group().write();
        let mut state = task.write();
        // Like Linux, fail to attach to a task that has exited. `set_exited()` also holds the
        // tracee's lock, so a tracee that exits concurrently is either rejected here or still
        // attached when it disconnects from its tracer.
        if !task.is_running() {
            return error!(EPERM);
        }
        state.attach_ptrace(ptrace_state)?;
        if let Some(signal) = initial_signal {
            state.enqueue_signal_front(signal);
        }

        ptracees.insert(task.persistent_info.clone());

        // If the tracee is already stopped, make sure that the tracer can
        // identify that right away.
        if process_state.is_waitable()
            && process_state.base.load_stopped() == StopState::GroupStopped
            && task.load_stopped() == StopState::GroupStopped
        {
            if let Some(ptrace) = &mut state.ptrace {
                ptrace.last_signal_waitable = true;
            }
        }
    }

    // We could be racing with wait_on_pid() here. We notify the tracer's lifecycle waiters after
    // inserting into ptracees, so that either:
    // a) do_attach() locked ptracees first, so wait_on_pid()'s get_ptracees_and() will see the
    //    newly attached ptracee and register on its tracer_waiters.
    // b) wait_on_pid() locked ptracees first (after registering on lifecycle waiters), in which
    //    case this notify_child_status() is guaranteed to wake it up so it re-scans ptracees and
    //    doesn't miss the wakeup.
    thread_group.notify_child_status();

    Ok(())
}

/// Uses the given core ptrace state (including tracer, attach type, etc) to
/// attach to an unspawned task, given by `tracee_task`.  Also queues an initial
/// signal to stop `tracee_task` when it starts.  Typical for when inheriting
/// ptrace state from another task.
pub(super) fn ptrace_attach_from_state(
    tracee_task: &TaskBuilder,
    ptrace_state: PtraceCoreState,
) -> Result<(), Errno> {
    let tracer_tg = ptrace_state.thread_group.upgrade().ok_or_else(|| errno!(ESRCH))?;
    let mut ptrace = PtraceState::new(
        ptrace_state.task,
        ptrace_state.thread_group,
        ptrace_state.attach_type,
        ptrace_state.options,
        Some(ptrace_state.tracer_waiters),
    );
    // The newly started tracee starts with a signal that depends on the attach type.
    let signal = if ptrace_state.attach_type == PtraceAttachType::Seize {
        ptrace.set_last_event(Some(PtraceEventData::new_from_event(PtraceEvent::Stop, 0)));
        // Ptrace-emitted SIGTRAP signal cannot be blocked.
        SignalInfo::forced(SIGTRAP)
    } else {
        SignalInfo::kernel(SIGSTOP)
    };
    do_attach(&tracer_tg, &tracee_task.task, ptrace, Some(signal))
}

pub fn ptrace_traceme(current_task: &mut CurrentTask) -> Result<SyscallResult, Errno> {
    if let Some(parent) = current_task.thread_group().parent() {
        // TODO: Move this check into `do_attach()` so that there is a single `ptrace_access_check(tracer, tracee)`?
        let parent_task = parent.leader.get_task().map_err(|_| errno!(EINVAL))?;
        security::ptrace_traceme(current_task, &parent_task)?;
        do_attach(
            &parent,
            &current_task.task,
            PtraceState::new(
                Arc::downgrade(&parent_task),
                parent.weak_self.clone(),
                PtraceAttachType::Attach,
                PtraceOptions::empty(),
                None,
            ),
            None,
        )?;
        Ok(starnix_syscalls::SUCCESS)
    } else {
        error!(EPERM)
    }
}

pub fn ptrace_attach(
    current_task: &mut CurrentTask,
    pid: &Pid,
    attach_type: PtraceAttachType,
    data: UserAddress,
) -> Result<SyscallResult, Errno> {
    let tracee = pid.get_task()?;

    let options = if attach_type == PtraceAttachType::Seize {
        // When seizing, |data| should be used as the options bitmask.
        let bits = u32::try_from(data.ptr()).map_err(|_| errno!(EIO))?;
        PtraceOptions::from_bits(bits).ok_or_else(|| errno!(EIO))?
    } else {
        PtraceOptions::empty()
    };

    if tracee.thread_group == current_task.thread_group || tracee.mm().is_err() {
        return error!(EPERM);
    }
    {
        let _creds_guard = tracee.lock_creds(current_task).map_eintr(|| errno!(ERESTARTNOINTR))?;
        current_task.check_ptrace_access_mode(PTRACE_MODE_ATTACH_REALCREDS, &tracee)?;
    }
    do_attach(
        current_task.thread_group(),
        &tracee,
        PtraceState::new(
            Arc::downgrade(&current_task.task),
            current_task.thread_group().weak_self.clone(),
            attach_type,
            options,
            None,
        ),
        None,
    )?;
    if attach_type == PtraceAttachType::Attach {
        send_standard_signal(&tracee, SignalInfo::kernel(SIGSTOP));
    }
    Ok(starnix_syscalls::SUCCESS)
}

/// Implementation of ptrace(PTRACE_PEEKUSER).  The user struct holds the
/// registers and other information about the process.  See ptrace(2) and
/// sys/user.h for full details.
pub fn ptrace_peekuser(
    thread_state: &mut ThreadState<HeapRegs>,
    offset: usize,
) -> Result<usize, Errno> {
    #[cfg(any(target_arch = "x86_64"))]
    if offset >= std::mem::size_of::<user>() {
        return error!(EIO);
    }
    if offset < std::mem::size_of::<starnix_uapi::user_regs_struct>() {
        let result = thread_state.get_user_register(offset)?;
        return Ok(result);
    }
    error!(EIO)
}

pub fn ptrace_pokeuser(
    state: &mut TaskMutableState,
    value: usize,
    offset: usize,
) -> Result<(), Errno> {
    if let Some(ref mut thread_state) = state.captured_thread_state {
        thread_state.dirty = true;

        #[cfg(any(target_arch = "x86_64"))]
        if offset >= std::mem::size_of::<user>() {
            return error!(EIO);
        }
        if offset < std::mem::size_of::<starnix_uapi::user_regs_struct>() {
            return thread_state.thread_state.set_user_register(offset, value);
        }
    }
    error!(EIO)
}

pub fn ptrace_getregset(
    current_task: &CurrentTask,
    thread_state: &ThreadState<HeapRegs>,
    regset_type: ElfNoteType,
    base: u64,
    len: &mut usize,
) -> Result<(), Errno> {
    match regset_type {
        ElfNoteType::PrStatus => {
            let user_regs_struct_len = std::mem::size_of::<starnix_uapi::user_regs_struct>();
            *len = std::cmp::min(*len, user_regs_struct_len);

            let regs = thread_state.registers.to_user_regs_struct();
            current_task.write_memory(UserAddress::from(base), &regs.as_bytes()[..*len])?;
            Ok(())
        }
        _ => {
            error!(EINVAL)
        }
    }
}

pub fn ptrace_setregset(
    current_task: &CurrentTask,
    thread_state: &mut ThreadState<HeapRegs>,
    regset_type: ElfNoteType,
    base: u64,
    len: usize,
) -> Result<(), Errno> {
    match regset_type {
        ElfNoteType::PrStatus => {
            let user_regs_struct_len = std::mem::size_of::<starnix_uapi::user_regs_struct>();
            if len < user_regs_struct_len {
                return error!(EINVAL);
            }

            let mut regs = starnix_uapi::user_regs_struct::default();
            current_task.read_memory_to_slice(UserAddress::from(base), regs.as_mut_bytes())?;
            thread_state.registers.from_user_regs_struct(&regs);
            Ok(())
        }
        _ => error!(EINVAL),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{AutoReleasableTask, create_task, spawn_kernel_and_run};
    use starnix_uapi::signals::SIGCHLD;

    /// Attaches `tracer` to `tracee` with PTRACE_SEIZE, and returns the core ptrace state that the
    /// tasks that `tracee` clones inherit.
    fn seize(tracer: &mut CurrentTask, tracee: &CurrentTask) -> PtraceCoreState {
        assert_eq!(
            ptrace_attach(tracer, &tracee.tid, PtraceAttachType::Seize, UserAddress::NULL),
            Ok(starnix_syscalls::SUCCESS)
        );
        tracee.read().ptrace.as_ref().expect("tracee is attached").get_core_state()
    }

    #[::fuchsia::test]
    async fn test_attach_from_state_shares_tracer_waiters() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel().clone();
            let mut tracer = create_task(&kernel, "tracer");
            let parent = create_task(&kernel, "parent");
            let ptrace_state = seize(&mut tracer, &parent);
            let child = parent
                .clone_task(
                    0,
                    Some(SIGCHLD),
                    UserRef::default(),
                    UserRef::default(),
                    UserRef::default(),
                )
                .expect("clone child");

            let attach_result = ptrace_attach_from_state(&child, ptrace_state.clone());
            let child = AutoReleasableTask::from(child);
            assert_eq!(attach_result, Ok(()));

            assert!(child.ptracer_task().is_some_and(|task| Arc::ptr_eq(&task, &tracer.task)));
            let state = child.read();
            let ptrace = state.ptrace.as_ref().expect("child is attached");
            assert!(Arc::ptr_eq(ptrace.tracer_waiters(), &ptrace_state.tracer_waiters));
            assert_eq!(ptrace.event_data.as_ref().map(|data| data.event), Some(PtraceEvent::Stop));
            assert_eq!(state.queued_signal_count(SIGTRAP), 1);
            assert!(child.should_check_for_pending_signals());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_attach_from_state_attach_queues_sigstop() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel().clone();
            let mut tracer = create_task(&kernel, "tracer");
            let parent = create_task(&kernel, "parent");
            assert_eq!(
                ptrace_attach(
                    &mut tracer,
                    &parent.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                Ok(starnix_syscalls::SUCCESS)
            );
            let ptrace_state =
                parent.read().ptrace.as_ref().expect("parent is attached").get_core_state();
            let child = parent
                .clone_task(
                    0,
                    Some(SIGCHLD),
                    UserRef::default(),
                    UserRef::default(),
                    UserRef::default(),
                )
                .expect("clone child");

            let attach_result = ptrace_attach_from_state(&child, ptrace_state.clone());
            let child = AutoReleasableTask::from(child);
            assert_eq!(attach_result, Ok(()));

            assert!(child.ptracer_task().is_some_and(|task| Arc::ptr_eq(&task, &tracer.task)));
            let state = child.read();
            let ptrace = state.ptrace.as_ref().expect("child is attached");
            assert!(Arc::ptr_eq(ptrace.tracer_waiters(), &ptrace_state.tracer_waiters));
            assert!(ptrace.event_data.is_none());
            assert_eq!(state.queued_signal_count(SIGSTOP), 1);
            assert!(child.should_check_for_pending_signals());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_attach_to_exited_task_fails() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel().clone();
            let tracer = create_task(&kernel, "tracer");
            let tracee = create_task(&kernel, "tracee");
            let tracee_task = Arc::clone(&tracee.task);
            std::mem::drop(tracee);
            assert!(!tracee_task.is_running());

            let ptrace = PtraceState::new(
                Arc::downgrade(&tracer.task),
                tracer.thread_group().weak_self.clone(),
                PtraceAttachType::Seize,
                PtraceOptions::empty(),
                None,
            );
            let result = do_attach(tracer.thread_group(), &tracee_task, ptrace, None);
            assert_eq!(result.err(), Some(errno!(EPERM)));
            assert!(tracee_task.read().ptrace.is_none());
            assert!(tracer.thread_group().ptracees.lock().is_empty());
        })
        .await;
    }
}
