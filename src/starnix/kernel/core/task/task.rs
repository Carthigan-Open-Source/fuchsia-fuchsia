// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::{MemoryAccessor, MemoryAccessorExt, MemoryManager, SharedMemoryManager};
use crate::mutable_state::{state_accessor, state_implementation};
use crate::ptrace::{AtomicStopState, PtraceEventData, PtraceState, PtraceStatus, StopState};
use crate::signals::{
    DeliveryAction, KernelSignal, SignalDetail, SignalInfo, SignalState, action_for_signal,
};
use crate::task::memory_attribution::MemoryAttributionLifecycleEvent;
use crate::task::run_state::RunState;
use crate::task::tracing::ZirconIdentity;
use crate::task::{
    AbstractUnixSocketNamespace, AbstractVsockSocketNamespace, CurrentTask, EventHandler,
    ExitStatus, Kernel, NormalPriority, Pid, SchedulerState, SeccompFilterContainer, SeccompState,
    SeccompStateValue, TaskRunningState, ThreadGroup, ThreadGroupStateRef, ThreadGroupWriteGuard,
    ThreadState, UtsNamespaceHandle, WaitCanceler, Waiter, ZombieProcess, ZombieState,
    register_delayed_call,
};
use crate::vfs::rw_queue::{RwQueueReadGuard, RwQueueWriteGuard};
use crate::vfs::{FdTable, FsContext, FsString, SharedFdTable, SharedFsContext};
use atomic_bitflags::atomic_bitflags;
use fuchsia_rcu::{RcuArc, RcuDroppable, RcuDroppableArc, RcuReadGuard, RcuReadScope};
use macro_rules_attribute::apply;
use starnix_logging::{log_debug, log_warn, set_zx_name};
use starnix_registers::HeapRegs;
use starnix_sync::{
    LockDepGuard, LockDepMutex, LockGuarded, TaskCommandLevel, TaskMutableStateLock,
    TaskPtraceesLock, ThreadGroupPendingSignalsLock, assert_lock_level,
};
use starnix_task_command::TaskCommand;
use starnix_types::stats::TaskTimeStats;
use starnix_uapi::auth::{CAP_SYS_PTRACE, Credentials};
use starnix_uapi::errors::Errno;
use starnix_uapi::personality::PersonalityFlags;
use starnix_uapi::signals::{SIGCHLD, SIGKILL, SigSet, Signal, sigaltstack_contains_pointer};
use starnix_uapi::user_address::{UserAddress, UserCString, UserRef};
use starnix_uapi::{
    CLD_TRAPPED, FUTEX_BITSET_MATCH_ANY, errno, error, from_status_like_fdio, pid_t, sigaction_t,
    sigaltstack, tid_t, uapi,
};
use std::collections::{HashSet, VecDeque};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::{cmp, fmt};
use zx::{Signals, Task as _};

atomic_bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct TaskFlags: u8 {
        const EXITED                   = 1 << 0;
        const SIGNALS_AVAILABLE        = 1 << 1;
        const TEMPORARY_SIGNAL_MASK    = 1 << 2;
        /// Whether any per-task `SignalState` field (queue, mask, saved mask, or `sigaltstack`)
        /// may differ from its default.
        const SIGNAL_STATE_MODIFIED    = 1 << 3;
        const KERNEL_SIGNALS_AVAILABLE = 1 << 4;
        /// Whether the executor has successfully spawned a thread for this task.
        const SPAWNED                  = 1 << 5;
        /// Whether the current unit of work executing on this task has been cancelled.
        ///
        /// Used by reusable kernel worker threads (such as AIO workers) to abort blocking
        /// operations with `EINTR`.
        const WORK_CANCELLED           = 1 << 6;
        /// Whether this task is running a userspace handler for a signal whose default action is to
        /// dump core, delivered during shutdown. Cleared on `rt_sigreturn`. Shutdown lets such
        /// tasks run until the deferred shutdown deadline; see `ThreadGroup::shut_down()`. Known
        /// limitations, all bounded by that deadline:
        /// - A handler that isn't writing a crash dump (e.g. one that blocks) gets the time too.
        /// - It's a single bit, so returning from a nested handler clears it for the outer one.
        /// - A handler that leaves via `siglongjmp` keeps it set.
        /// - It isn't set for crashes that started before shutdown.
        const IN_CORE_DUMP_SIGNAL_HANDLER = 1 << 7;
    }
}

impl TaskFlags {
    /// Signal-related flags cleared when per-task signal state is reset to default.
    ///
    /// Includes [`Self::SIGNAL_STATE_MODIFIED`] alongside [`Self::SIGNALS_AVAILABLE`] and
    /// [`Self::TEMPORARY_SIGNAL_MASK`] because masked queued signals leave
    /// [`Self::SIGNALS_AVAILABLE`] unset, and signal mask, saved mask, or `sigaltstack` edits set
    /// neither [`Self::SIGNALS_AVAILABLE`] nor [`Self::TEMPORARY_SIGNAL_MASK`].
    pub(crate) const SIGNAL_STATE_FLAGS: Self = Self::from_bits_retain(
        Self::SIGNALS_AVAILABLE.bits()
            | Self::TEMPORARY_SIGNAL_MASK.bits()
            | Self::SIGNAL_STATE_MODIFIED.bits(),
    );
}

/// This contains thread state that tracers can inspect and modify.  It is
/// captured when a thread stops, and optionally copied back (if dirty) when a
/// thread starts again.  An alternative implementation would involve the
/// tracers acting on thread state directly; however, this would involve sharing
/// CurrentTask structures across multiple threads, which goes against the
/// intent of the design of CurrentTask.
pub struct CapturedThreadState {
    /// The thread state of the traced task.  This is copied out when the thread
    /// stops.
    pub thread_state: ThreadState<HeapRegs>,

    /// Indicates that the last ptrace operation changed the thread state, so it
    /// should be written back to the original thread.
    pub dirty: bool,
}

#[derive(Debug)]
pub struct RobustList {
    pub next: RobustListPtr,
}

pub type RobustListPtr = UserRef<uapi::robust_list>;

impl From<uapi::robust_list> for RobustList {
    fn from(robust_list: uapi::robust_list) -> Self {
        Self { next: RobustListPtr::from(robust_list.next) }
    }
}

#[derive(Debug)]
pub struct RobustListHead {
    pub list: RobustList,
    pub futex_offset: isize,
}

pub type RobustListHeadPtr = UserRef<uapi::robust_list_head>;

impl From<uapi::robust_list_head> for RobustListHead {
    fn from(robust_list_head: uapi::robust_list_head) -> Self {
        Self {
            list: robust_list_head.list.into(),
            futex_offset: robust_list_head.futex_offset as isize,
        }
    }
}

pub struct TaskMutableState {
    // See https://man7.org/linux/man-pages/man2/set_tid_address.2.html
    pub clear_child_tid: UserRef<tid_t>,

    /// Signal handler related state. This is grouped together for when atomicity is needed during
    /// signal sending and delivery.
    signals: SignalState,

    /// The current run state of the task.
    run_state: RunState,

    /// Internal signals that have a higher priority than a regular signal.
    ///
    /// Storing in a separate queue outside of `SignalState` ensures the internal signals will
    /// never be ignored or masked when dequeuing. Higher priority ensures that no user signals
    /// will jump the queue, e.g. ptrace, which delays the delivery.
    ///
    /// This design is not about observable consequence, but about convenient implementation.
    kernel_signals: VecDeque<KernelSignal>,

    /// The freeze [`Waiter`] currently being entered or waited on by `dequeue_signal`.
    ///
    /// Kept here across `take_kernel_signal()` through `Waiter::freeze()` so `thaw()` wakes the
    /// waiter whether the task is entering, parked in, or retrying `RunState::Frozen`.
    active_freeze_waiter: Option<Waiter>,

    /// The signal that caused this task to dump core, if any.
    ///
    /// If set when the task exits with [`ExitStatus::CoreDump`], the executor dumps the stack of
    /// this task and files a crash report. Stored separately from the lifecycle state to allow
    /// ExitStatus to be RcuDroppable.
    pub core_dump_signal: Option<SignalInfo>,

    /// The UTS namespace assigned to this thread.
    ///
    /// This field is kept in the mutable state because the UTS namespace of a thread
    /// can be forked using `clone()` or `unshare()` syscalls.
    ///
    /// We use UtsNamespaceHandle because the UTS properties can be modified
    /// by any other thread that shares this namespace.
    pub uts_ns: UtsNamespaceHandle,

    /// Bit that determines whether a newly started program can have privileges its parent does
    /// not have. See `PR_SET_NO_NEW_PRIVS` in `prctl(2)` for details.
    ///
    /// Once set to true, this bit cannot be reverted to false. Accessor methods for this field
    /// ensure this property.
    no_new_privs: bool,

    /// Personality flags set with `sys_personality()`.
    pub personality: PersonalityFlags,

    /// List of currently installed seccomp_filters
    pub seccomp_filters: SeccompFilterContainer,

    /// A pointer to the head of the robust futex list of this thread in
    /// userspace. See get_robust_list(2)
    pub robust_list_head: RobustListHeadPtr,

    /// The timer slack used to group timer expirations for the calling thread.
    ///
    /// Timers may expire up to `timerslack_ns` late, but never early.
    ///
    /// If this value is 0, the task's default timerslack is used.
    pub timerslack_ns: u64,

    /// The default value for `timerslack_ns`. This value cannot change during the lifetime of a
    /// task.
    ///
    /// This value is set to the `timerslack_ns` of the creating thread, and thus is not constant
    /// across tasks.
    pub default_timerslack_ns: u64,

    /// Information that a tracer needs to communicate with this process, if it
    /// is being traced.
    pub ptrace: Option<Box<PtraceState>>,

    /// Information that a tracer needs to inspect this process.
    pub captured_thread_state: Option<Box<CapturedThreadState>>,

    /// The cpuset cgroup path of this task.
    pub cpuset_path: String,
}

impl TaskMutableState {
    pub fn no_new_privs(&self) -> bool {
        self.no_new_privs
    }

    /// Sets the value of no_new_privs to true.  It is an error to set
    /// it to anything else.
    pub fn enable_no_new_privs(&mut self) {
        self.no_new_privs = true;
    }

    /// Sets the current timerslack of the task to `ns`.
    ///
    /// If `ns` is zero, the current timerslack gets reset to the task's default timerslack.
    pub fn set_timerslack_ns(&mut self, ns: u64) {
        if ns == 0 {
            self.timerslack_ns = self.default_timerslack_ns;
        } else {
            self.timerslack_ns = ns;
        }
    }

    pub fn is_ptraced(&self) -> bool {
        self.ptrace.is_some()
    }

    /// Returns true if the task is being traced via `ptrace(2)` by a tracer that does not hold
    /// [`CAP_SYS_PTRACE`] in its effective capability set.
    pub fn is_ptraced_without_cap_sys_ptrace(&self) -> bool {
        self.ptrace.as_ref().is_some_and(|ptrace| {
            ptrace.core_state.task.upgrade().is_none_or(|tracer| {
                // TODO(https://fxbug.dev/322893829): Verify CAP_SYS_PTRACE in the tracee's user
                // namespace once user namespaces are supported.
                !tracer.real_creds().cap_effective.contains(CAP_SYS_PTRACE)
            })
        })
    }

    pub fn is_ptrace_listening(&self) -> bool {
        self.ptrace.as_ref().is_some_and(|ptrace| ptrace.stop_status == PtraceStatus::Listening)
    }

    pub fn ptrace_on_signal_consume(&mut self) -> bool {
        self.ptrace.as_mut().is_some_and(|ptrace: &mut Box<PtraceState>| {
            if ptrace.stop_status.is_continuing() {
                ptrace.stop_status = PtraceStatus::Default;
                false
            } else {
                true
            }
        })
    }

    pub fn notify_ptracers(&mut self) {
        if let Some(ptrace) = &self.ptrace {
            ptrace.tracer_waiters().notify_all();
        }
    }

    pub fn wait_on_ptracer(&self, waiter: &Waiter) {
        if let Some(ptrace) = &self.ptrace {
            ptrace.tracee_waiters.wait_async(&waiter);
        }
    }

    pub fn notify_ptracees(&mut self) {
        if let Some(ptrace) = &self.ptrace {
            ptrace.tracee_waiters.notify_all();
        }
    }

    pub fn take_captured_state(&mut self) -> Option<Box<CapturedThreadState>> {
        self.captured_thread_state.take()
    }

    /// Captures the thread's register state if not already captured.
    ///
    /// If a snapshot is already present, this is a no-op to preserve any tracer
    /// modifications (dirty register state) across consecutive stop events prior
    /// to resumption and write-back.
    fn copy_state_from(&mut self, current_task: &CurrentTask) {
        if self.captured_thread_state.is_none() {
            self.captured_thread_state = Some(Box::new(CapturedThreadState {
                thread_state: current_task.thread_state.extended_snapshot::<HeapRegs>(),
                dirty: false,
            }));
        }
    }

    /// Returns the task's currently active signal mask.
    pub fn signal_mask(&self) -> SigSet {
        self.signals.mask()
    }

    /// Returns true if `signal` is currently blocked by this task's signal mask.
    pub fn is_signal_masked(&self, signal: Signal) -> bool {
        self.signals.mask().has_signal(signal)
    }

    /// Returns true if `signal` is blocked by the saved signal mask.
    ///
    /// Note that the current signal mask may still not be blocking the signal.
    pub fn is_signal_masked_by_saved_mask(&self, signal: Signal) -> bool {
        self.signals.saved_mask().is_some_and(|mask| mask.has_signal(signal))
    }

    /// Returns true if the task's current `RunState` is blocked.
    pub fn is_blocked(&self) -> bool {
        self.run_state.is_blocked()
    }

    /// Sets the task's `RunState` to `run_state` and returns the previous `RunState`.
    ///
    /// # Safety
    /// If `run_state` is `RunState::Event(event_ref)`, the caller must guarantee that `event_ref`
    /// points to a live `InterruptibleEvent` until `run_state` is reset to `RunState::Running`
    /// under `Task::write()`.
    pub(super) unsafe fn set_run_state(&mut self, run_state: RunState) -> RunState {
        std::mem::replace(&mut self.run_state, run_state)
    }

    pub fn run_state(&self) -> RunState {
        self.run_state.clone()
    }

    /// Unblocks the task by interrupting whatever wait it is currently blocked upon.
    pub fn wake(&self) {
        // SAFETY: Holding `&self` (the task's state lock guard) ensures that if `self.run_state` is
        // `RunState::Event`, the blocked thread has not yet cleared `run_state` in
        // `CurrentTask::run_in_state_internal`, so the `InterruptibleEvent` outlives this call.
        unsafe { self.run_state.wake() };
    }

    pub fn on_signal_stack(&self, stack_pointer_register: u64) -> bool {
        self.signals
            .alt_stack
            .map(|signal_stack| sigaltstack_contains_pointer(&signal_stack, stack_pointer_register))
            .unwrap_or(false)
    }

    pub fn sigaltstack(&self) -> Option<sigaltstack> {
        self.signals.alt_stack
    }

    pub fn saved_signal_mask(&self) -> Option<SigSet> {
        self.signals.saved_mask()
    }

    pub fn wait_on_signal(&mut self, waiter: &Waiter) {
        self.signals.signal_wait.wait_async(waiter);
    }

    pub fn wait_on_signal_fd_events(
        &self,
        waiter: &Waiter,
        mask: SigSet,
        handler: EventHandler,
    ) -> WaitCanceler {
        self.signals.signal_wait.wait_async_signal_mask(waiter, mask, handler)
    }

    pub fn notify_signal_waiters(&self, signal: &Signal) {
        self.signals.signal_wait.notify_signal(signal);
    }

    pub fn is_frozen(&self) -> bool {
        matches!(self.run_state, RunState::Frozen) || self.active_freeze_waiter.is_some()
    }

    pub fn set_active_freeze_waiter(&mut self, waiter: Waiter) {
        debug_assert!(self.active_freeze_waiter.is_none());
        self.active_freeze_waiter = Some(waiter);
    }

    pub fn clear_active_freeze_waiter(&mut self) {
        self.active_freeze_waiter = None;
    }

    pub fn has_pending_freeze(&self) -> bool {
        self.kernel_signals.iter().any(|sig| matches!(sig, KernelSignal::Freeze))
    }

    #[cfg(test)]
    pub fn kernel_signals_for_test(&self) -> &VecDeque<KernelSignal> {
        &self.kernel_signals
    }
}

#[apply(state_implementation!)]
impl TaskMutableState<Base = Task> {
    pub fn unrefined_state_code(&self) -> UnrefinedTaskStateCode {
        UnrefinedTaskStateCode(if !self.base.is_running() {
            TaskStateCode::Zombie
        } else {
            self.run_state.state_code()
        })
    }

    /// Transitions the task to [`TaskLifecycleState::Exiting`], initiating the exit process.
    pub fn set_exiting(&mut self, exit_status: ExitStatus) {
        match &*self.base.lifecycle_state() {
            TaskLifecycleState::Running => {
                // `flags` and `lifecycle_state` are read lock-free. Publish `Exiting` before
                // `EXITED` (which `update_flags()` stores with `Release` ordering) so that a
                // reader that observes `EXITED` also observes `Exiting`, and therefore
                // `Task::exit_status()` is never `None` for a task marked `EXITED`. Otherwise, a
                // task that observes `EXITED` while another thread is marking it as exiting skips
                // its syscall, fails to resolve an exit status, and returns to userspace with a
                // stale return register.
                self.base
                    .lifecycle_state
                    .write(self)
                    .update(Some(Arc::new(TaskLifecycleState::Exiting(exit_status))));
                self.set_flags(TaskFlags::EXITED, true);
            }
            TaskLifecycleState::Exiting(_) => {
                // Preserve the original exit status.
            }
            _ => panic!("Invalid transition"),
        }
    }

    /// Clears `running_state` after `files`, `mm`, and `fs` have been released.
    pub(super) fn clear_running_state(&mut self) {
        debug_assert!(
            self.base.running_state.upgrade().is_none_or(|state| state.is_released()),
            "files, mm and fs must be released before clear_running_state()",
        );
        self.base.running_state.write(self).update(None);
    }

    /// Transitions the task to [`TaskLifecycleState::Exited`], marking the task as exited.
    ///
    /// Must only be called from [`CurrentTask::exit`] after the task's `files`, `mm`, and `fs`
    /// have been released.
    pub(super) fn set_exited(&mut self) {
        let exit_status = {
            // Use nested RCU read locks for reading both the thread group and task lifecycle
            // states.
            let _scope = RcuReadScope::new();
            match &*self.base.lifecycle_state() {
                TaskLifecycleState::Running => {
                    self.base.thread_group().exit_status().unwrap_or_default()
                }
                TaskLifecycleState::Exiting(exit_status) => {
                    self.base.thread_group().exit_status().unwrap_or_else(|| exit_status.clone())
                }
                _ => panic!("Invalid transition"),
            }
        };
        // `time_stats()` reads the thread from `running_state`, so capture it before clearing that.
        let time_stats = self.base.time_stats();
        let state = ZombieState { exit_status, time_stats };
        // `flags`, `running_state`, and `lifecycle_state` are read lock-free. Publish `Exited`
        // after clearing `running_state` so a reader that observes it also observes the cleared
        // `running_state`. As in `set_exiting()`, publish `EXITED` last (if not already set) so a
        // reader that observes it also observes a lifecycle state with an exit status.
        self.clear_running_state();
        self.base
            .lifecycle_state
            .write(self)
            .update(Some(Arc::new(TaskLifecycleState::Exited(state))));
        self.set_flags(TaskFlags::EXITED, true);
    }

    /// Transitions the task to [`TaskLifecycleState::Reaped`], marking the task as reaped.
    pub fn set_reaped(&mut self) {
        debug_assert!(self.base.is_exitted());
        let state = match &*self.base.lifecycle_state() {
            TaskLifecycleState::Exited(state) => state.clone(),
            _ => panic!("Invalid transition"),
        };
        self.base
            .lifecycle_state
            .write(self)
            .update(Some(Arc::new(TaskLifecycleState::Reaped(state))));
    }

    pub fn set_stopped(
        &mut self,
        stopped: StopState,
        siginfo: Option<SignalInfo>,
        current_task: Option<&CurrentTask>,
        event: Option<PtraceEventData>,
    ) {
        if stopped.ptrace_only() && self.ptrace.is_none() {
            return;
        }

        if self.base.load_stopped().is_illegal_transition(stopped) {
            return;
        }

        // TODO(https://g-issues.fuchsia.dev/issues/306438676): When task can be
        // stopped inside user code, task will need to be either restarted or
        // stopped here.
        self.store_stopped(stopped);
        if stopped.is_stopped() {
            if let Some(ref current_task) = current_task {
                self.copy_state_from(current_task);
            }
        }
        if let Some(ptrace) = &mut self.ptrace {
            ptrace.set_last_signal(siginfo);
            ptrace.set_last_event(event);
        }
        if stopped == StopState::Waking || stopped == StopState::ForceWaking {
            self.notify_ptracees();
        }
        if !stopped.is_in_progress() {
            self.notify_ptracers();
        }
    }

    fn update_signal_flags(&mut self, clear: TaskFlags, set: TaskFlags) {
        let (avail_clear, avail_set) = if self.signals.is_any_pending() {
            (TaskFlags::empty(), TaskFlags::SIGNALS_AVAILABLE)
        } else {
            (TaskFlags::SIGNALS_AVAILABLE, TaskFlags::empty())
        };
        let (mod_clear, mod_set) = if self.signals.is_default() {
            (TaskFlags::SIGNAL_STATE_MODIFIED, TaskFlags::empty())
        } else {
            (TaskFlags::empty(), TaskFlags::SIGNAL_STATE_MODIFIED)
        };
        self.update_flags(clear | avail_clear | mod_clear, set | avail_set | mod_set);
    }

    pub fn set_sigaltstack(&mut self, stack: Option<sigaltstack>) {
        self.signals.alt_stack = stack;
        self.set_flags(TaskFlags::SIGNAL_STATE_MODIFIED, !self.signals.is_default());
    }

    pub fn signals_mut(&mut self) -> &mut SignalState {
        self.set_flags(TaskFlags::SIGNAL_STATE_MODIFIED, true);
        &mut self.signals
    }

    /// Enqueues a signal at the back of the task's signal queue, returning whether a new entry
    /// was added.
    pub fn enqueue_signal(&mut self, signal: SignalInfo) -> bool {
        let enqueued = self.signals.enqueue(signal);
        if enqueued {
            self.update_signal_flags(TaskFlags::empty(), TaskFlags::empty());
        }
        enqueued
    }

    /// Enqueues `signal` at the front of the task's signal queue.
    ///
    /// [`Self::enqueue_signal`] is the more common API to use.
    pub fn enqueue_signal_front(&mut self, signal: SignalInfo) {
        self.signals.jump_queue(signal);
        self.update_signal_flags(TaskFlags::empty(), TaskFlags::empty());
    }

    /// Sets the current signal mask of the task.
    pub fn set_signal_mask(&mut self, mask: SigSet) {
        self.signals.set_mask(mask);
        self.update_signal_flags(TaskFlags::empty(), TaskFlags::empty());
    }

    /// Sets a temporary signal mask for the task.
    ///
    /// This mask should be removed by a matching call to `restore_signal_mask`.
    pub fn set_temporary_signal_mask(&mut self, mask: SigSet) {
        self.signals.set_temporary_mask(mask);
        self.update_signal_flags(TaskFlags::empty(), TaskFlags::TEMPORARY_SIGNAL_MASK);
    }

    /// Removes the currently active, temporary, signal mask and restores the
    /// previously active signal mask.
    pub fn restore_signal_mask(&mut self) {
        self.signals.restore_mask();
        self.update_signal_flags(TaskFlags::TEMPORARY_SIGNAL_MASK, TaskFlags::empty());
    }

    /// Resets per-task signal state to default and clears the corresponding signal flags,
    /// leaving unrelated flags (including internal kernel signals) intact.
    pub fn reset_signal_state(&mut self) {
        self.signals.reset_to_default();
        self.update_flags(TaskFlags::SIGNAL_STATE_FLAGS, TaskFlags::empty());
    }

    /// Returns the number of pending signals for this task, without considering the signal mask.
    pub fn pending_signal_count(&self) -> usize {
        self.signals.num_queued() + self.base.thread_group().num_signals_queued()
    }

    /// Returns `true` if `signal` is pending for this task, without considering the signal mask.
    pub fn has_signal_pending(&self, signal: Signal) -> bool {
        self.signals.has_queued(signal) || self.base.thread_group().has_signal_queued(signal)
    }

    // Prepare a SignalInfo to be sent to the tracer, if any.
    pub fn prepare_signal_info(
        &mut self,
        stopped: StopState,
    ) -> Option<(Weak<ThreadGroup>, SignalInfo)> {
        if !stopped.is_stopped() {
            return None;
        }

        if let Some(ptrace) = &self.ptrace {
            if let Some(last_signal) = ptrace.get_last_signal_ref() {
                let signal_info = SignalInfo::with_detail(
                    SIGCHLD,
                    CLD_TRAPPED as i32,
                    SignalDetail::SIGCHLD {
                        pid: self.base.tid.clone(),
                        uid: self.base.real_creds().uid,
                        status: last_signal.signal.number() as i32,
                    },
                );

                return Some((ptrace.core_state.thread_group.clone(), signal_info));
            }
        }

        None
    }

    /// Attaches this task to a tracer by installing its [`PtraceState`], or fails with EPERM if
    /// this task is already traced.
    pub fn attach_ptrace(&mut self, tracer: Box<PtraceState>) -> Result<(), Errno> {
        if self.ptrace.is_some() {
            return error!(EPERM);
        }
        // Syscall tracing is only turned on for a traced task and `clear_ptrace()` turns it off,
        // both under this lock, so an untraced task never has it on.
        debug_assert!(!self.base.trace_syscalls.load(Ordering::Relaxed));
        self.ptrace = Some(tracer);
        Ok(())
    }

    /// Detaches this task from its tracer, dropping its [`PtraceState`] and disabling syscall
    /// tracing.
    pub fn clear_ptrace(&mut self) {
        // Handle the case where this is called while the thread group is being released.
        if let Ok(tg_stop_state) = self.base.thread_group().load_stopped().as_in_progress() {
            self.set_stopped(tg_stop_state, None, None, None);
        }
        self.base.trace_syscalls.write(self).store(false, Ordering::Relaxed);
        // Like Linux, this does not wake the tracer's threads blocked in waitpid() on this task.
        self.ptrace = None;
    }

    pub fn can_accept_ptrace_commands(&mut self) -> bool {
        !self.base.load_stopped().is_waking_or_awake()
            && self.is_ptraced()
            && !self.is_ptrace_listening()
    }

    fn store_stopped(&mut self, state: StopState) {
        self.base.stop_state.write(self).store(state, Ordering::Relaxed)
    }

    pub fn update_flags(&mut self, clear: TaskFlags, set: TaskFlags) {
        debug_assert_eq!(clear ^ set, clear | set);
        debug_assert!(!clear.contains(TaskFlags::EXITED), "EXITED must never be cleared");
        debug_assert!(
            !set.contains(TaskFlags::EXITED)
                || !matches!(&*self.base.lifecycle_state(), TaskLifecycleState::Running),
            "EXITED must only be set after the lifecycle state has left Running",
        );
        let observed = self.base.flags();
        let next = (observed | set) & !clear;
        if next == observed {
            return;
        }
        // `Release` pairs with the `Acquire` load in `Task::exit_status()` so that a reader that
        // observes `EXITED` also observes the lifecycle state published before it.
        let swapped = self.base.flags.write(self).swap(next, Ordering::Release);
        debug_assert_eq!(swapped, observed);
    }

    pub fn set_flags(&mut self, flag: TaskFlags, v: bool) {
        let (clear, set) = if v { (TaskFlags::empty(), flag) } else { (flag, TaskFlags::empty()) };

        self.update_flags(clear, set);
    }

    pub fn set_spawned(&mut self) {
        self.set_flags(TaskFlags::SPAWNED, true);
    }

    /// Transitions this task to [`SeccompStateValue::Strict`].
    ///
    /// `tg_guard` must be the write guard for this task's thread group so mode transitions are
    /// serialized against `SECCOMP_FILTER_FLAG_TSYNC` from sibling threads. Returns `EINVAL` if
    /// the task is already in [`SeccompStateValue::UserDefined`].
    pub fn set_seccomp_strict(
        &mut self,
        tg_guard: &ThreadGroupWriteGuard<'_>,
    ) -> Result<(), Errno> {
        debug_assert!(std::ptr::eq(self.base.thread_group().as_ref(), tg_guard.base));
        self.base.seccomp_filter_state.set_strict(&*self)
    }

    /// Transitions this task to [`SeccompStateValue::UserDefined`] and publishes
    /// `self.seccomp_filters.always_allow`.
    ///
    /// `tg_guard` must be the write guard for this task's thread group so filter updates are
    /// serialized against concurrent `SECCOMP_SET_MODE_STRICT` and `SECCOMP_FILTER_FLAG_TSYNC`
    /// calls. Returns `EINVAL` without modifying `always_allow` if the task is already in
    /// [`SeccompStateValue::Strict`].
    pub fn set_seccomp_user_defined(
        &mut self,
        tg_guard: &ThreadGroupWriteGuard<'_>,
    ) -> Result<(), Errno> {
        debug_assert!(std::ptr::eq(self.base.thread_group().as_ref(), tg_guard.base));
        self.base.seccomp_filter_state.set_user_defined(&self.seccomp_filters.always_allow, &*self)
    }

    /// Transitions the task out of any stop state, notifies signal waiters, and thaws it so it can
    /// wind down after being marked [`TaskFlags::EXITED`].
    pub(crate) fn force_wake_for_exit(&mut self) {
        self.set_stopped(
            StopState::ForceWaking,
            /* siginfo = */ None,
            /* current_task = */ None,
            /* event = */ None,
        );
        self.signals.signal_wait.notify_all();
        self.thaw();
    }

    /// The set of pending signals for the task, including the signals pending for the thread
    /// group.
    pub fn pending_signals(&self) -> SigSet {
        self.signals.pending() | self.base.thread_group().get_pending_signals()
    }

    /// The set of pending signals for the task specifically, not including the signals pending
    /// for the thread group.
    pub fn task_specific_pending_signals(&self) -> SigSet {
        self.signals.pending()
    }

    /// Returns true if any currently pending signal is allowed by `mask`.
    pub fn is_any_signal_allowed_by_mask(&self, mask: SigSet) -> bool {
        assert_lock_level::<ThreadGroupPendingSignalsLock>();
        self.signals.is_any_allowed_by_mask(mask)
            || self.base.thread_group().is_any_signal_allowed_by_mask(mask)
    }

    /// Returns whether or not a signal is pending for this task, taking the current
    /// signal mask into account.
    pub fn is_any_signal_pending(&self) -> bool {
        assert_lock_level::<ThreadGroupPendingSignalsLock>();
        self.signals.is_any_pending()
            || self.base.thread_group().is_any_signal_allowed_by_mask(self.signal_mask())
    }

    /// Returns whether a deliverable signal or a task/thread-group stop is pending for this task.
    pub fn is_interrupt_pending(&self) -> bool {
        self.is_any_signal_pending()
            || self.base.load_stopped().is_stopping_or_stopped()
            || self.base.thread_group().load_stopped().is_stopping_or_stopped()
    }

    /// Removes all queued task-specific signals for which `predicate` returns `true` and updates
    /// [`TaskFlags::SIGNALS_AVAILABLE`].
    pub fn remove_signals_where<F>(&mut self, predicate: F)
    where
        F: Fn(&SignalInfo) -> bool,
    {
        self.signals.remove_where(predicate);
        self.update_signal_flags(TaskFlags::empty(), TaskFlags::empty());
    }

    /// Returns `true` if any signal queued for this task or its thread group passes `predicate`.
    fn has_any_signal_where<F>(&self, predicate: F) -> bool
    where
        F: Fn(&SignalInfo) -> bool,
    {
        self.signals.iter_queued().any(&predicate)
            || self.base.thread_group().has_signal_queued_where(&predicate)
    }

    /// Returns whether this task has a deliverable fatal signal pending or is already exiting.
    pub fn has_fatal_signal_pending(&self) -> bool {
        let thread_group = self.base.thread_group();
        if !thread_group.is_running() || self.base.is_exitted() || self.signals.has_queued(SIGKILL)
        {
            return true;
        }
        if self.base.load_stopped().is_stopping_or_stopped()
            || thread_group.load_stopped().is_stopping_or_stopped()
            || self.is_frozen()
            || self.is_ptraced()
        {
            return false;
        }
        let signal_mask = self.signal_mask();
        self.has_any_signal_where(|siginfo| {
            (!signal_mask.has_signal(siginfo.signal) || siginfo.force)
                && !thread_group.ignores_signal(siginfo)
                && action_for_signal(siginfo, thread_group.signal_actions().get(siginfo.signal))
                    == DeliveryAction::Terminate
        })
    }
    /// Returns the next pending signal that passes `predicate`.
    fn take_next_signal_where<F>(&mut self, predicate: F) -> Option<SignalInfo>
    where
        F: Fn(&SignalInfo) -> bool,
    {
        let signal = self.signals.take_next_where(&predicate);
        self.update_signal_flags(TaskFlags::empty(), TaskFlags::empty());
        signal.or_else(|| self.base.thread_group().take_next_signal_where(&predicate))
    }

    /// Removes and returns the next pending `signal` for this task.
    ///
    /// Returns `None` if `siginfo` is a blocked signal, or no such signal is pending.
    pub fn take_specific_signal(&mut self, siginfo: SignalInfo) -> Option<SignalInfo> {
        let signal_mask = self.signal_mask();
        if signal_mask.has_signal(siginfo.signal) {
            return None;
        }

        let predicate = |s: &SignalInfo| s.signal == siginfo.signal;
        self.take_next_signal_where(predicate)
    }

    /// Removes and returns a pending signal that is unblocked by the current signal mask or forced.
    ///
    /// Returns `None` if there are no deliverable signals pending.
    pub fn take_any_signal(&mut self) -> Option<SignalInfo> {
        let signal_mask = self.signal_mask();
        let predicate = |s: &SignalInfo| !signal_mask.has_signal(s.signal) || s.force;
        self.take_next_signal_where(predicate)
    }

    /// Removes and returns a pending signal that is unblocked by `signal_mask`.
    ///
    /// Returns `None` if there are no signals pending that are unblocked by `signal_mask`.
    pub fn take_signal_with_mask(&mut self, signal_mask: SigSet) -> Option<SignalInfo> {
        let predicate = |s: &SignalInfo| !signal_mask.has_signal(s.signal);
        self.take_next_signal_where(predicate)
    }

    /// Enqueues an internal signal at the back of the task's kernel signal queue.
    pub fn enqueue_kernel_signal(&mut self, signal: KernelSignal) {
        self.kernel_signals.push_back(signal);
        self.set_flags(TaskFlags::KERNEL_SIGNALS_AVAILABLE, true);
    }

    /// Removes and returns a pending internal signal.
    ///
    /// Returns `None` if there are no signals pending.
    pub fn take_kernel_signal(&mut self) -> Option<KernelSignal> {
        let signal = self.kernel_signals.pop_front();
        if self.kernel_signals.is_empty() {
            self.set_flags(TaskFlags::KERNEL_SIGNALS_AVAILABLE, false);
        }
        signal
    }

    /// Thaws the task if it is frozen (or about to enter a freeze wait) and drops any pending
    /// freeze signals from `kernel_signals`.
    pub fn thaw(&mut self) {
        if let Some(waiter) = self.active_freeze_waiter.take() {
            waiter.notify();
        }
        self.kernel_signals.retain(|sig| !matches!(sig, KernelSignal::Freeze));
        if self.kernel_signals.is_empty() {
            self.set_flags(TaskFlags::KERNEL_SIGNALS_AVAILABLE, false);
        }
    }

    pub fn queued_signal_count_for_test(&self, signal: Signal) -> usize {
        self.signals.queued_count(signal)
            + self.base.thread_group().pending_signals.lock().queued_count(signal)
    }
}

/// Container for lifecycle-dependent [`Task`] state.
///
/// The following state transitions are valid:
/// - `Running` -> `Exiting`
/// - `Running` | `Exiting` -> `Exited`
/// - `Exited` -> `Reaped`
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskLifecycleState {
    Running,
    Exiting(ExitStatus),
    Exited(ZombieState),
    Reaped(ZombieState),
}

/// A task's run state read under the task mutable state lock, before refining blocked kernel
/// threads via Zircon. Pass to [`Task::refine_state_code`] after releasing the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnrefinedTaskStateCode(TaskStateCode);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStateCode {
    // Task is being executed.
    Running,

    // Task is waiting for an event.
    Sleeping,

    // Tracing stop
    TracingStop,

    // Task has exited.
    Zombie,
}

impl TaskStateCode {
    pub fn code_char(&self) -> char {
        match self {
            TaskStateCode::Running => 'R',
            TaskStateCode::Sleeping => 'S',
            TaskStateCode::TracingStop => 't',
            TaskStateCode::Zombie => 'Z',
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            TaskStateCode::Running => "running",
            TaskStateCode::Sleeping => "sleeping",
            TaskStateCode::TracingStop => "tracing stop",
            TaskStateCode::Zombie => "zombie",
        }
    }
}

/// The information of the task that needs to be available to the `ThreadGroup` while computing
/// which process a wait can target. It is necessary to shared this data with the `ThreadGroup` so
/// that it is available while the task is being dropped and so is not accessible from a weak
/// pointer.
#[derive(Debug, RcuDroppable)]
pub struct TaskPersistentInfoState {
    /// Immutable information about the task
    pub tid: Pid,
    pub pid: Pid,

    /// The command of this task.
    command: LockDepMutex<TaskCommand, TaskCommandLevel>,

    /// The security credentials for this task. These are only set when the task is the CurrentTask,
    /// or on task creation.
    pub(in crate::task) creds: RcuDroppableArc<Credentials>,
}

impl TaskPersistentInfoState {
    fn new(
        tid: Pid,
        pid: Pid,
        command: TaskCommand,
        creds: Arc<Credentials>,
    ) -> TaskPersistentInfo {
        Arc::new(Self { tid, pid, command: command.into(), creds: RcuDroppableArc::new(creds) })
    }

    pub fn command_guard(&self) -> LockDepGuard<'_, TaskCommand> {
        self.command.lock()
    }

    /// Snapshots the credentials, returning a short-lived RCU-guarded reference.
    pub fn real_creds(&self) -> RcuReadGuard<Credentials> {
        self.creds.read()
    }

    /// Snapshots the credentials, returning a new reference. Use this if you need to stash the
    /// credentials somewhere.
    pub fn clone_creds(&self) -> Arc<Credentials> {
        self.creds.to_arc()
    }
}

impl std::borrow::Borrow<Pid> for TaskPersistentInfoState {
    fn borrow(&self) -> &Pid {
        &self.tid
    }
}

impl PartialEq for TaskPersistentInfoState {
    fn eq(&self, other: &Self) -> bool {
        self.tid == other.tid
    }
}

impl Eq for TaskPersistentInfoState {}

impl PartialOrd for TaskPersistentInfoState {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TaskPersistentInfoState {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.tid.cmp(&other.tid)
    }
}

impl std::hash::Hash for TaskPersistentInfoState {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.tid.hash(state);
    }
}

pub type TaskPersistentInfo = Arc<TaskPersistentInfoState>;

/// Consistent snapshot of a `Task`'s credentials and memory manager, taken while holding the
/// exec update lock of the task's thread group for reading. See [`Task::exec_snapshot`].
///
/// `execve` publishes the new memory manager and commits the new credentials while holding the
/// exec update lock for writing, so the captured credentials always belong to the captured memory
/// manager. Holding a snapshot does not prevent the task from exec'ing afterwards. In that case
/// the captured memory manager is the pre-exec one, which `execve` tears down (it no longer maps
/// any memory once the exec has replaced it), so it never gives access to the new program.
///
/// Callers that check access against a snapshot must only operate on state captured in that
/// snapshot (for example `mm()`), not re-read it from `task()`.
///
/// Dropping the final [`MemoryManager`] reference held by a `TaskExecSnapshot` defers teardown via
/// [`register_delayed_call`], so callers must drop snapshots on a thread that drains
/// `DelayedReleaser` before `finalize()`.
pub struct TaskExecSnapshot<'a> {
    task: &'a Task,
    creds: Arc<Credentials>,
    mm: Result<Arc<MemoryManager>, Errno>,
    is_kthread: bool,
}

impl<'a> TaskExecSnapshot<'a> {
    /// Task from which this snapshot was taken.
    pub fn task(&self) -> &'a Task {
        self.task
    }

    /// Task's real credentials at the time of the snapshot.
    pub fn creds(&self) -> &Credentials {
        &self.creds
    }

    /// Task's memory manager at the time of the snapshot.
    ///
    /// Returns the same errors as [`Task::mm`] did when the snapshot was taken.
    pub fn mm(&self) -> Result<&Arc<MemoryManager>, Errno> {
        self.mm.as_ref().map_err(Errno::clone)
    }

    /// Whether the task was a running kernel thread at the time of the snapshot.
    pub(in crate::task) fn is_kthread(&self) -> bool {
        self.is_kthread
    }

    /// Consumes the snapshot and returns its captured memory manager, transferring ownership of
    /// the strong reference to the caller.
    pub(in crate::task) fn into_mm(mut self) -> Result<Arc<MemoryManager>, Errno> {
        std::mem::replace(&mut self.mm, error!(EINVAL))
    }
}

impl Drop for TaskExecSnapshot<'_> {
    fn drop(&mut self) {
        if let Ok(mm) = std::mem::replace(&mut self.mm, error!(EINVAL)) {
            // Defer dropping the final `MemoryManager` reference so callers holding locks ordered
            // above `TaskExecUpdateLock` never tear down mappings, executable nodes, or AIO
            // contexts synchronously if the target task exits concurrently.
            if let Some(mm) = Arc::into_inner(mm) {
                register_delayed_call(move |_| drop(mm));
            }
        }
    }
}

/// Scope passed to the capture closure of [`Task::exec_snapshot_with`] and
/// [`CurrentTask::check_ptrace_access_with`].
///
/// Exposes `task()` along with accessors for running-state resources (`mm()`, `files()`, `fs()`)
/// whose `Arc` references are retained until after `TaskExecUpdateLock` is released (and whose
/// final `MemoryManager` / `FsContext` drops are deferred via [`register_delayed_call`]).
///
/// On [`Task::exec_snapshot_with`], the scope holds `TaskExecUpdateLock` for reading and captures
/// `mm` eagerly before running the closure. On the same-thread-group fast path of
/// [`CurrentTask::check_ptrace_access_with`], the scope skips `TaskExecUpdateLock` and loads
/// `running_state`, `mm`, `files`, and `fs` lazily on demand.
pub struct TaskExecReadScope<'a> {
    task: &'a Task,
    running_state: &'a mut Option<Result<Arc<TaskRunningState>, Errno>>,
    mm: &'a mut Option<Result<Arc<MemoryManager>, Errno>>,
    files: &'a mut Option<Result<Arc<FdTable>, Errno>>,
    fs: &'a mut Option<Result<Arc<FsContext>, Errno>>,
}

impl<'a> TaskExecReadScope<'a> {
    /// Task being inspected in this scope.
    pub fn task(&self) -> &'a Task {
        self.task
    }

    /// Returns the task's memory manager, caching the `Arc` for the duration of the scope.
    ///
    /// # Errors
    ///
    /// Returns `ESRCH` if the task has exited, or `EINVAL` if the task has no memory manager
    /// (for example, a kernel thread or a task mid-exit).
    pub fn mm(&mut self) -> Result<&Arc<MemoryManager>, Errno> {
        let running_state = &mut self.running_state;
        let task = self.task;
        let mm = self.mm.get_or_insert_with(|| {
            let rs = running_state.get_or_insert_with(|| task.running_state());
            rs.as_ref().map_err(Errno::clone).and_then(|rs| rs.mm())
        });
        mm.as_ref().map_err(Errno::clone)
    }

    /// Returns the task's file descriptor table, caching the `Arc` so it drops after
    /// `TaskExecUpdateLock` is released.
    ///
    /// Acquires `TaskFilesLock` on the first call.
    ///
    /// # Errors
    ///
    /// Returns `ESRCH` if the task has exited or released its file descriptor table.
    pub fn files(&mut self) -> Result<&Arc<FdTable>, Errno> {
        let running_state = &mut self.running_state;
        let task = self.task;
        let files = self.files.get_or_insert_with(|| {
            let rs = running_state.get_or_insert_with(|| task.running_state());
            rs.as_ref().map_err(Errno::clone).and_then(|rs| rs.files())
        });
        files.as_ref().map_err(Errno::clone)
    }

    /// Returns the task's filesystem context, caching the `Arc` so it drops after
    /// `TaskExecUpdateLock` is released.
    ///
    /// # Errors
    ///
    /// Returns `ESRCH` if the task has exited or released its filesystem context.
    pub fn fs(&mut self) -> Result<&Arc<FsContext>, Errno> {
        let running_state = &mut self.running_state;
        let task = self.task;
        let fs = self.fs.get_or_insert_with(|| {
            let rs = running_state.get_or_insert_with(|| task.running_state());
            rs.as_ref().map_err(Errno::clone).and_then(|rs| rs.fs())
        });
        fs.as_ref().map_err(Errno::clone)
    }
}

impl fmt::Debug for TaskExecReadScope<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskExecReadScope")
            .field("task", &self.task)
            .field("mm", &self.mm.as_ref().map(|r| r.as_ref().map(Arc::as_ptr)))
            .field("files", &self.files.as_ref().map(|r| r.as_ref().map(Arc::as_ptr)))
            .field("fs", &self.fs.as_ref().map(|r| r.as_ref().map(Arc::as_ptr)))
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for TaskExecSnapshot<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskExecSnapshot")
            .field("task", &self.task)
            .field("creds", &self.creds)
            .field("mm", &self.mm.as_ref().map(Arc::as_ptr))
            .field("is_kthread", &self.is_kthread)
            .finish()
    }
}

/// A unit of execution.
///
/// A task is the primary unit of execution in the Starnix kernel. Most tasks are *user* tasks,
/// which have an associated Zircon thread. The Zircon thread switches between restricted mode,
/// in which the thread runs userspace code, and normal mode, in which the thread runs Starnix
/// code.
///
/// Tasks track the resources used by userspace by referencing various objects, such as an
/// `FdTable`, a `MemoryManager`, and an `FsContext`. Many tasks can share references to these
/// objects. In principle, which objects are shared between which tasks can be largely arbitrary,
/// but there are common patterns of sharing. For example, tasks created with `pthread_create`
/// will share the `FdTable`, `MemoryManager`, and `FsContext` and are often called "threads" by
/// userspace programmers. Tasks created by `posix_spawn` do not share these objects and are often
/// called "processes" by userspace programmers. However, inside the kernel, there is no clear
/// definition of a "thread" or a "process".
///
/// During boot, the kernel creates the first task, often called `init`. The vast majority of other
/// tasks are created as transitive clones (e.g., using `clone(2)`) of that task. Sometimes, the
/// kernel will create new tasks from whole cloth, either with a corresponding userspace component
/// or to represent some background work inside the kernel.
///
/// See also `CurrentTask`, which represents the task corresponding to the thread that is currently
/// executing.
pub struct Task {
    /// Weak reference to this `Task`. This allows us to retrieve an `Arc` from a raw `Task`.
    pub weak_self: Weak<Self>,

    /// A unique identifier for this task.
    ///
    /// This value can be read in userspace using `gettid(2)`. In general, this value
    /// is different from the value return by `getpid(2)`, which returns the `id` of the leader
    /// of the `thread_group`.
    pub tid: Pid,

    /// The process key of this task.
    pub pid: Pid,

    /// The kernel to which this thread group belongs.
    pub kernel: Arc<Kernel>,

    /// The thread group to which this task belongs.
    ///
    /// The group of tasks in a thread group roughly corresponds to the userspace notion of a
    /// process.
    pub thread_group: Arc<ThreadGroup>,

    /// The running state of the task.
    ///
    /// This is `None` for exited tasks.
    pub(super) running_state: LockGuarded<RcuArc<TaskRunningState>, TaskMutableState>,

    /// The lifecycle state of the task, which determines whether the task is running or exited.
    lifecycle_state: LockGuarded<RcuArc<TaskLifecycleState>, TaskMutableState>,

    /// The stop state of the task, distinct from the stop state of the thread group.
    stop_state: LockGuarded<AtomicStopState, TaskMutableState>,

    /// The flags for the task.
    flags: LockGuarded<AtomicTaskFlags, TaskMutableState>,

    /// The mutable state of the Task.
    mutable_state:
        starnix_sync::LockDepRwLock<TaskMutableState, starnix_sync::TaskMutableStateLock>,

    /// Desired scheduler state for the task. This may not reflect the actual committed Zircon
    /// priority, which is not applied until [`SchedulerManager::commit_thread_role`] is invoked.
    pub scheduler_state:
        starnix_sync::LockDepMutex<SchedulerState, starnix_sync::TaskSchedulerStateLock>,

    /// The information of the task that needs to be available to the `ThreadGroup` while computing
    /// which process a wait can target.
    /// Contains the command line, the task credentials and the exit signal.
    /// See `TaskPersistentInfo` for more information.
    pub persistent_info: TaskPersistentInfo,

    /// For vfork and clone() with CLONE_VFORK, this is set when the task exits or calls execve().
    /// It allows the calling task to block until the fork has been completed. Only populated
    /// when created with the CLONE_VFORK flag.
    pub(super) vfork_event: Option<Arc<zx::Event>>,

    /// Variable that can tell you whether there are currently seccomp
    /// filters without holding a lock
    pub seccomp_filter_state: SeccompState,

    /// Tell you whether you are tracing syscall entry / exit without a lock.
    pub(crate) trace_syscalls: LockGuarded<AtomicBool, TaskMutableState>,

    /// Whether this task has dequeued a stop signal and is acquiring the [`ThreadGroup`] write
    /// lock to initiate group-stop.
    pub(crate) stop_in_delivery: AtomicBool,

    /// Whether this task has explicitly set its command name (via `execve`, `PR_SET_NAME`, or
    /// `/proc/<pid>/[task/<tid>/]comm`). Tasks created via `fork` or `clone` inherit their
    /// creator's [`TaskCommand`], which must not trigger name-specific [`role_overrides::RoleOverrides`]
    /// until the new task explicitly sets its own command name.
    has_explicit_command: LockGuarded<AtomicBool, TaskCommand>,

    /// Tasks ptraced by this task.
    ///
    /// The thread group counts the tracees of its tasks, so every change must also update that
    /// count, with `ThreadGroup::add_ptracee()` or `ThreadGroup::remove_ptracee()`.
    pub(crate) ptracees: LockDepMutex<HashSet<TaskPersistentInfo>, TaskPtraceesLock>,
}

/// The decoded cross-platform parts we care about for page fault exception reports.
#[derive(Debug)]
pub struct PageFaultExceptionReport {
    pub faulting_address: u64,
    pub not_present: bool, // Set when the page fault was due to a not-present page.
    pub is_write: bool,    // Set when the triggering memory operation was a write.
    pub is_execute: bool,  // Set when the triggering memory operation was an execute.
}

impl Task {
    pub fn kernel(&self) -> &Arc<Kernel> {
        &self.kernel
    }

    pub fn thread_group(&self) -> &Arc<ThreadGroup> {
        &self.thread_group
    }

    pub fn has_same_address_space(&self, other: Option<&Arc<MemoryManager>>) -> bool {
        match (self.mm(), other) {
            (Ok(this), Some(other)) => Arc::ptr_eq(&this, other),
            (Err(_), None) => true,
            _ => false,
        }
    }

    pub fn flags(&self) -> TaskFlags {
        self.flags.load(Ordering::Relaxed)
    }

    pub fn is_spawned(&self) -> bool {
        self.flags().contains(TaskFlags::SPAWNED)
    }

    /// When the task exits, if there is a notification that needs to propagate
    /// to a ptracer, make sure it will propagate.
    pub fn set_ptrace_zombie(&self, pids: &mut crate::task::PidTableGuard<'_>) {
        if !self.is_spawned() {
            // A task that has not fully spawned cannot become a zombie.
            return;
        }

        let exit_signal = self.thread_group().read().exit_signal.clone();
        let mut state = self.write();
        state.set_stopped(StopState::ForceAwake, None, None, None);
        if let Some(ptrace) = &mut state.ptrace {
            // Add a zombie that the ptracer will notice.
            ptrace.last_signal_waitable = true;
            let tracer_tg = ptrace.core_state.thread_group.upgrade();
            if let Some(tracer_tg) = tracer_tg {
                drop(state);
                if tracer_tg.is_exited() {
                    // An exited tracer has already detached its ptracees and cannot accept new
                    // zombies.
                    self.ptrace_disconnect();
                    self.write().clear_ptrace();
                    return;
                }
                let mut tracer_state = tracer_tg.write();

                let exit_status = self.exit_status().unwrap_or_default();
                let zombie = ZombieProcess {
                    task: self
                        .weak_self
                        .upgrade()
                        .expect("Task strong reference must exist while &self is held"),
                    state: ZombieState {
                        exit_status,
                        // ptrace doesn't need this.
                        time_stats: TaskTimeStats::default(),
                    },
                    exit_signal,
                    is_canonical: false,
                };

                tracer_state.zombie_ptracees.add(pids, self.tid.clone(), zombie);
                // `set_stopped()` notified the tracer before the zombie was queued; notify again
                // now that it's waitable.
                self.write().notify_ptracers();
            };
        }
    }

    /// Disconnects this task from the tracer.
    pub fn ptrace_disconnect(&self) {
        // Get a reference to the ptracer task through the weak reference in PtraceCoreState
        // to avoid acquiring a PidTable lock.
        if let Some(tracer_task) = self.ptracer_task() {
            let removed = tracer_task.ptracees.lock().remove(&self.persistent_info);
            if removed {
                tracer_task.thread_group().remove_ptracee();
            }
        }
    }

    /// Returns the canonical exit status of the task.
    ///
    /// Returns `None` until the task is marked [`TaskFlags::EXITED`]. While the task is exiting,
    /// this is the thread group's exit status, if it has one. Otherwise, it is the individual exit
    /// status assigned to this task by [`TaskMutableState::set_exiting()`]. Once the task reaches
    /// [`TaskLifecycleState::Exited`], its exit status is finalized.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        // `Acquire` pairs with the `Release` store of `EXITED` in
        // `TaskMutableState::update_flags()`, which is published after the lifecycle state leaves
        // `Running`.
        if !self.flags.load(Ordering::Acquire).contains(TaskFlags::EXITED) {
            return None;
        }
        // Use nested RCU read locks for reading both the thread group and task lifecycle states.
        let _scope = RcuReadScope::new();
        match &*self.lifecycle_state() {
            TaskLifecycleState::Running => None,
            TaskLifecycleState::Exiting(exit_status) => {
                self.thread_group().exit_status().or_else(|| Some(exit_status.clone()))
            }
            TaskLifecycleState::Exited(state) | TaskLifecycleState::Reaped(state) => {
                Some(state.exit_status.clone())
            }
        }
    }

    pub fn is_exitted(&self) -> bool {
        self.flags().contains(TaskFlags::EXITED)
    }

    pub fn load_stopped(&self) -> StopState {
        self.stop_state.load(Ordering::Relaxed)
    }

    /// Upgrade a [`Weak<Task>`], returning [`Err(ESRCH)`] if the reference cannot be borrowed.
    pub fn from_weak(weak: &Weak<Task>) -> Result<Arc<Task>, Errno> {
        weak.upgrade().ok_or_else(|| errno!(ESRCH))
    }

    /// Internal function for creating a Task object. Useful when you need to specify the value of
    /// every field. create_process and create_thread are more likely to be what you want.
    ///
    /// Any fields that should be initialized fresh for every task, even if the task was created
    /// with fork, are initialized to their defaults inside this function. All other fields are
    /// passed as parameters.
    #[allow(clippy::let_and_return)]
    pub fn new(
        tid: Pid,
        command: TaskCommand,
        thread_group: Arc<ThreadGroup>,
        files: SharedFdTable,
        mm: Option<Arc<MemoryManager>>,
        // The only case where fs should be None if when building the initial task that is the
        // used to build the initial FsContext.
        fs: Arc<FsContext>,
        creds: Arc<Credentials>,
        abstract_socket_namespace: Arc<AbstractUnixSocketNamespace>,
        abstract_vsock_namespace: Arc<AbstractVsockSocketNamespace>,
        signal_mask: SigSet,
        vfork_event: Option<Arc<zx::Event>>,
        scheduler_state: SchedulerState,
        uts_ns: UtsNamespaceHandle,
        robust_list_head: RobustListHeadPtr,
        timerslack_ns: u64,
        personality: PersonalityFlags,
        // The Zircon thread that runs this task when it is a kernel thread, `None` otherwise.
        kernel_thread: Option<zx::Thread>,
    ) -> Arc<Self> {
        let signals = SignalState::with_mask(signal_mask);
        let initial_flags = if signals.is_default() {
            TaskFlags::empty()
        } else {
            TaskFlags::SIGNAL_STATE_MODIFIED
        };
        let pid = thread_group.leader.clone();
        Arc::new_cyclic(|weak_self| {
            let task = Task {
                weak_self: weak_self.clone(),
                tid: tid.clone(),
                pid: pid.clone(),
                kernel: Arc::clone(&thread_group.kernel),
                thread_group,
                running_state: LockGuarded::new(RcuArc::new(Some(Arc::new(TaskRunningState {
                    thread: Default::default(),
                    kernel_thread,
                    files: Some(files).into(),
                    mm: SharedMemoryManager::new(mm),
                    fs: SharedFsContext::new(fs),
                    abstract_socket_namespace,
                    abstract_vsock_namespace,
                    proc_pid_directory_cache: Default::default(),
                })))),
                lifecycle_state: LockGuarded::new(RcuArc::new(Some(Arc::new(
                    TaskLifecycleState::Running,
                )))),
                vfork_event,
                stop_state: LockGuarded::new(AtomicStopState::new(StopState::Awake)),
                flags: LockGuarded::new(AtomicTaskFlags::new(initial_flags)),
                mutable_state: TaskMutableState {
                    clear_child_tid: UserRef::default(),
                    signals,
                    run_state: RunState::default(),
                    kernel_signals: VecDeque::new(),
                    active_freeze_waiter: None,
                    core_dump_signal: None,
                    uts_ns,
                    no_new_privs: false,
                    personality,
                    seccomp_filters: SeccompFilterContainer::default(),
                    robust_list_head,
                    timerslack_ns,
                    // The default timerslack is set to the current timerslack of the creating thread.
                    default_timerslack_ns: timerslack_ns,
                    ptrace: None,
                    captured_thread_state: None,
                    cpuset_path: "/".to_string(),
                }
                .into(),
                scheduler_state: LockDepMutex::new(scheduler_state),
                persistent_info: TaskPersistentInfoState::new(tid, pid, command, creds),
                seccomp_filter_state: SeccompState::default(),
                trace_syscalls: LockGuarded::new(AtomicBool::new(false)),
                stop_in_delivery: AtomicBool::new(false),
                has_explicit_command: LockGuarded::new(AtomicBool::new(false)),
                ptracees: Default::default(),
            };

            #[cfg(any(test, debug_assertions))]
            {
                // Note that `Kernel::pids` is already locked by the caller of `Task::new()`.
                let _l2 = task.scheduler_state.lock();
                let _l3 = task.read();
                let _l4 = task.persistent_info.command_guard();
            }
            task
        })
    }

    state_accessor!(Task, mutable_state);

    /// Returns the real credentials of the task as a short-lived RCU-guarded reference. These
    /// credentials are used to check permissions for actions performed on the task. If the task
    /// itself is performing an action, use `CurrentTask::current_creds` instead. This does not
    /// lock the credentials.
    pub fn real_creds(&self) -> RcuReadGuard<Credentials> {
        self.persistent_info.real_creds()
    }

    /// Returns a new long-lived reference to the real credentials of the task.  These credentials
    /// are used to check permissions for actions performed on the task. If the task itself is
    /// performing an action, use `CurrentTask::current_creds` instead. This does not lock the
    /// credentials.
    pub fn clone_creds(&self) -> Arc<Credentials> {
        self.persistent_info.clone_creds()
    }

    /// Returns a read lock on the thread group's credentials lock. This is appropriate if you need
    /// to guarantee that the task's credentials will not transition during a security-sensitive
    /// operation.
    pub fn lock_creds(&self, current_task: &CurrentTask) -> Result<RwQueueReadGuard<'_>, Errno> {
        self.thread_group.creds_lock.read(current_task)
    }

    /// Locks the thread group's credentials lock for writing.
    ///
    /// This is defined on `Task` (tying the guard's lifetime `'a` to `&'a Task` rather than
    /// `&CurrentTask`) so that callers such as [`CurrentTask::exec`] can clone `Arc<Task>` and
    /// hold the write guard across `&mut CurrentTask` methods like `finish_exec`.
    pub(in crate::task) fn write_current_task_creds<'a>(
        &'a self,
        current_task: &CurrentTask,
    ) -> Result<RwQueueWriteGuard<'a>, Errno> {
        assert_eq!(self, current_task.task.as_ref());
        assert!(!current_task.has_overridden_creds());
        self.thread_group.creds_lock.write(current_task)
    }

    /// Takes a consistent snapshot of the task's credentials and memory manager, serialized
    /// against `execve(2)`. See [`TaskExecSnapshot`].
    pub fn exec_snapshot(&self) -> TaskExecSnapshot<'_> {
        self.exec_snapshot_with(|_| ()).0
    }

    /// Like [`Self::exec_snapshot`], but also runs `capture` while holding the exec update lock
    /// for reading so state that the new program can mutate after `execve(2)` commits new
    /// credentials (such as opening new file descriptors, changing mount namespaces, or updating
    /// `robust_list_head`) is read consistently with the snapshot's credentials.
    ///
    /// `capture` must not block, and must only acquire locks ordered after `TaskExecUpdateLock`
    /// (such as `TaskFilesLock`, `TaskMutableStateLock`, or `FsContextStateLock`). It must not
    /// drop the last reference to anything whose destructor may acquire locks (such as a
    /// `DirEntry` or `Namespace`), so it should access `mm()` / `files()` / `fs()` through
    /// [`TaskExecReadScope`] and return owning references to any other objects it obtains.
    /// Permission checks against the snapshot should be done after this returns (or via
    /// [`CurrentTask::check_ptrace_access_with`]).
    ///
    /// Dropping final [`MemoryManager`] or [`FsContext`] references defers teardown via
    /// [`register_delayed_call`], so callers must invoke this method and drop the returned
    /// [`TaskExecSnapshot`] on a thread that drains `DelayedReleaser` before `finalize()`.
    pub fn exec_snapshot_with<R>(
        &self,
        capture: impl FnOnce(&mut TaskExecReadScope<'_>) -> R,
    ) -> (TaskExecSnapshot<'_>, R) {
        // Pin `running_state` before taking `_lock` so that if the task exits concurrently, its
        // destructor runs after `TaskExecUpdateLock` is released.
        let mut running_state = Some(self.running_state());
        let mut mm;
        let mut files = None;
        let mut fs = None;
        let snapshot;
        let captured;
        {
            let _lock = self.thread_group().exec_update_lock.read();
            // Load `mm` (`Acquire`) before running `capture` so reading `files` inside `capture`
            // pairs with `release_running_state()`, which clears `files` before detaching `mm`
            // (`AcqRel`).
            let (captured_mm, is_kthread) = match running_state.as_ref().unwrap().as_ref() {
                Ok(rs) => (rs.mm(), rs.kernel_thread.is_some()),
                Err(e) => (Err(e.clone()), false),
            };
            mm = Some(captured_mm);
            let mut scope = TaskExecReadScope {
                task: self,
                running_state: &mut running_state,
                mm: &mut mm,
                files: &mut files,
                fs: &mut fs,
            };
            captured = capture(&mut scope);
            // Sample `creds` after `capture` (while still holding `TaskExecUpdateLock`) so a
            // concurrent non-exec `set_creds()` followed by publishing new state (such as opening
            // a descriptor) cannot be paired with stale credentials, while remaining atomic with
            // `execve(2)`.
            let creds = self.clone_creds();
            snapshot = TaskExecSnapshot { task: self, creds, mm: mm.take().unwrap(), is_kthread };
        }
        // Release `TaskExecUpdateLock` before dropping any `FdTable` or `FsContext` pinned by
        // `capture`. Defer dropping the final `FsContext` reference so callers holding locks
        // ordered above `TaskExecUpdateLock` never tear down a mount namespace synchronously.
        drop(files);
        if let Some(Ok(fs)) = fs {
            if let Some(fs) = Arc::into_inner(fs) {
                register_delayed_call(move |_| drop(fs));
            }
        }
        (snapshot, captured)
    }

    /// Runs `capture` in a [`TaskExecReadScope`] without acquiring `TaskExecUpdateLock` or cloning
    /// credentials.
    ///
    /// Used by the same-thread-group fast path of [`CurrentTask::check_ptrace_access_with`], where
    /// `execve(2)` cannot race with a sibling thread in the same thread group. Resources
    /// (`running_state`, `mm`, `files`, `fs`) are loaded lazily on demand, and final
    /// [`MemoryManager`] / [`FsContext`] drops defer via [`register_delayed_call`].
    pub(in crate::task) fn with_exec_read_scope_unlocked<R>(
        &self,
        capture: impl FnOnce(&mut TaskExecReadScope<'_>) -> R,
    ) -> R {
        let mut running_state = None;
        let mut mm = None;
        let mut files = None;
        let mut fs = None;
        let mut scope = TaskExecReadScope {
            task: self,
            running_state: &mut running_state,
            mm: &mut mm,
            files: &mut files,
            fs: &mut fs,
        };
        let captured = capture(&mut scope);
        drop(files);
        if let Some(Ok(mm)) = mm {
            if let Some(mm) = Arc::into_inner(mm) {
                register_delayed_call(move |_| drop(mm));
            }
        }
        if let Some(Ok(fs)) = fs {
            if let Some(fs) = Arc::into_inner(fs) {
                register_delayed_call(move |_| drop(fs));
            }
        }
        captured
    }

    pub fn ptracer_task(&self) -> Option<Arc<Task>> {
        self.read().ptrace.as_ref().and_then(|p| p.core_state.task.upgrade())
    }

    /// Returns a snapshot of the task's current [`TaskLifecycleState`].
    pub fn lifecycle_state(&self) -> Arc<TaskLifecycleState> {
        self.lifecycle_state.upgrade().expect("lifecycle_state is always set")
    }

    /// Determine whether the task is running.
    ///
    /// # Thread Safety
    ///
    /// The task may exit immediately after [`is_running()`] returns `true`. To both check the
    /// running state and access a snapshot of its [`TaskRunningState`], use
    /// [`Task::running_state()`].
    pub fn is_running(&self) -> bool {
        self.running_state.is_some()
    }

    /// Returns the running state of the task, if it exists.
    ///
    /// # Errors
    ///
    /// Returns [`Err(ESRCH)`] if the task has already exited.
    #[track_caller]
    pub fn running_state(&self) -> Result<Arc<TaskRunningState>, Errno> {
        self.running_state.upgrade().ok_or_else(|| errno!(ESRCH))
    }

    /// Returns the zombie state of the task, if the task has exited.
    #[track_caller]
    pub fn zombie_state(&self) -> Option<ZombieState> {
        match &*self.lifecycle_state() {
            TaskLifecycleState::Exited(state) | TaskLifecycleState::Reaped(state) => {
                Some(state.clone())
            }
            _ => None,
        }
    }

    /// Returns the file descriptor table of the task, if it exists.
    ///
    /// # Errors
    ///
    /// Returns [`Err(errno)`] where `errno` is:
    ///
    ///   - `ESRCH`: the task is dead and its live resources have been dropped.
    #[track_caller]
    pub fn files(&self) -> Result<Arc<FdTable>, Errno> {
        self.running_state()?.files()
    }

    /// Returns the file system context of the task, if it exists.
    ///
    /// # Errors
    ///
    /// Returns [`Err(errno)`] where `errno` is:
    ///
    ///   - `ESRCH`: the task is dead and its live resources have been dropped.
    #[track_caller]
    pub fn fs(&self) -> Result<Arc<FsContext>, Errno> {
        self.running_state()?.fs()
    }

    /// Returns the memory manager of the task, if it exists.
    ///
    /// # Errors
    ///
    /// Returns [`Err(errno)`] where `errno` is:
    ///
    ///   - `ESRCH`: the task is dead and its live resources have been dropped.
    ///   - `EINVAL`: the task does not have a memory manager.
    #[track_caller]
    pub fn mm(&self) -> Result<Arc<MemoryManager>, Errno> {
        // Retain an RCU read scope for the entire operation. This allows self.running_state() and
        // mm.upgrade() to use cheaper nested RCU read locks.
        let _scope = RcuReadScope::new();
        self.running_state()?.mm.upgrade().ok_or_else(|| errno!(EINVAL))
    }

    /// Modify the scheduler state's nice and update the task's thread's role.
    pub fn set_scheduler_nice(&self, nice: NormalPriority) -> Result<(), Errno> {
        self.update_scheduler_state_then_role(|scheduler_state| {
            scheduler_state.normal_priority = nice;
            Ok(())
        })
    }

    /// Returns the current timer slack as a non-negative Zircon duration, saturating values above
    /// `i64::MAX` while preserving the raw `u64` in `timerslack_ns`.
    pub fn get_timerslack<T: zx::Timeline>(&self) -> zx::Duration<T> {
        // Under Linux, real-time scheduled tasks (FIFO or RoundRobin) do not use
        // timer slack to ensure maximum precision and avoid jank.
        if self.scheduler_state.lock().is_realtime() {
            return zx::Duration::ZERO;
        }
        zx::Duration::from_nanos(i64::try_from(self.read().timerslack_ns).unwrap_or(i64::MAX))
    }

    /// Update the task's thread's role based on its current scheduler state without making any
    /// changes to the state.
    ///
    /// This should be called on tasks that have newly created threads, e.g. after cloning.
    pub fn sync_scheduler_state_to_role(&self) -> Result<(), Errno> {
        self.update_scheduler_state_then_role(|_| Ok(()))
    }

    /// Locks the task's `scheduler_state`, runs `updater` to validate and mutate it in place, and
    /// commits the updated thread role while holding the lock. Restores the previous fields if
    /// `updater`, priority validation, or role commitment returns an error.
    pub fn update_scheduler_state_then_role(
        &self,
        updater: impl FnOnce(&mut SchedulerState) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        let mut scheduler_state = self.scheduler_state.lock();
        let prev = (
            scheduler_state.policy,
            scheduler_state.normal_priority,
            scheduler_state.realtime_priority,
            scheduler_state.reset_on_fork,
            scheduler_state.uclamp_min,
            scheduler_state.uclamp_max,
        );
        let result = updater(&mut scheduler_state).and_then(|()| {
            if !scheduler_state.policy.is_valid_priority(scheduler_state.realtime_priority) {
                error!(EINVAL)
            } else {
                self.thread_group().kernel.scheduler.commit_thread_role(self, &mut scheduler_state)
            }
        });
        result.inspect_err(|_| {
            (
                scheduler_state.policy,
                scheduler_state.normal_priority,
                scheduler_state.realtime_priority,
                scheduler_state.reset_on_fork,
                scheduler_state.uclamp_min,
                scheduler_state.uclamp_max,
            ) = prev;
        })
    }

    /// Signals the vfork event, if any, to unblock waiters.
    pub fn signal_vfork(&self) {
        if let Some(event) = &self.vfork_event {
            if let Err(status) = event.signal(Signals::NONE, Signals::USER_0) {
                log_warn!("Failed to set vfork signal {status}");
            }
        };
    }

    /// If needed, clear the child tid for this task.
    ///
    /// Userspace can ask us to clear the child tid and issue a futex wake at
    /// the child tid address when we tear down a task. For example, bionic
    /// uses this mechanism to implement pthread_join. The thread that calls
    /// pthread_join sleeps using FUTEX_WAIT on the child tid address. We wake
    /// them up here to let them know the thread is done.
    pub fn clear_child_tid_if_needed(&self) -> Result<(), Errno> {
        let mut state = self.write();
        let user_tid = state.clear_child_tid;
        if !user_tid.is_null() {
            let zero: tid_t = 0;
            self.write_object(user_tid, &zero)?;
            self.kernel().shared_futexes.wake::<crate::mm::SharedFutexKey>(
                self,
                user_tid.addr(),
                usize::MAX,
                FUTEX_BITSET_MATCH_ANY,
            )?;
            state.clear_child_tid = UserRef::default();
        }
        Ok(())
    }

    pub fn get_task(&self, tid: tid_t) -> Result<Arc<Task>, Errno> {
        self.kernel().pids.get(tid)?.get_task()
    }

    pub fn get_pid(&self) -> pid_t {
        self.pid.id
    }

    pub fn get_tid(&self) -> tid_t {
        self.tid.id
    }

    pub fn is_leader(&self) -> bool {
        self.get_pid() == self.get_tid()
    }

    pub fn read_argv(&self, max_len: usize) -> Result<Vec<FsString>, Errno> {
        // argv is empty for kthreads
        let Ok(mm) = self.mm() else {
            return Ok(vec![]);
        };
        let (argv_start, argv_end) = {
            let mm_state = mm.state.read();
            (mm_state.argv_start, mm_state.argv_end)
        };

        let len_to_read = std::cmp::min(argv_end - argv_start, max_len);
        self.read_nul_delimited_c_string_list(argv_start, len_to_read)
    }

    pub fn read_argv0(&self) -> Result<FsString, Errno> {
        // argv is empty for kthreads
        let Ok(mm) = self.mm() else {
            return Ok(FsString::default());
        };
        let argv_start = {
            let mm_state = mm.state.read();
            mm_state.argv_start
        };
        let argv_start = UserCString::new(argv_start);
        self.read_path(argv_start)
    }

    pub fn read_env(&self, max_len: usize) -> Result<Vec<FsString>, Errno> {
        // environment is empty for kthreads
        let Ok(mm) = self.mm() else { return Ok(vec![]) };
        let (env_start, env_end) = {
            let mm_state = mm.state.read();
            (mm_state.environ_start, mm_state.environ_end)
        };

        let len_to_read = std::cmp::min(env_end - env_start, max_len);
        self.read_nul_delimited_c_string_list(env_start, len_to_read)
    }

    pub fn thread_runtime_info(&self) -> Result<zx::TaskRuntimeInfo, Errno> {
        self.running_state()?
            .thread
            .get()
            .ok_or_else(|| errno!(EINVAL))?
            .get_runtime_info()
            .map_err(|status| from_status_like_fdio!(status))
    }

    /// Interrupts the current task.
    ///
    /// This will interrupt any blocking syscalls if the task is blocked on one.
    /// The signal_state of the task must not be locked.
    pub fn interrupt(&self) {
        let Ok(running_state) = self.running_state() else {
            // Task::interrupt() is invoked without holding the ThreadGroup or Task locks (for
            // example after releasing locks in terminate_tasks or send_signal_prio), so a concurrently
            // exiting task may finish dropping its running_state before we reach here, just as the
            // underlying Zircon thread may already be DYING or DEAD for zx_restricted_kick below.
            log_debug!("Skipping interrupt of dead task {}", self.get_tid());
            return;
        };

        self.read().wake();
        if let Some(thread) = running_state.thread.get() {
            #[allow(
                clippy::undocumented_unsafe_blocks,
                reason = "Force documented unsafe blocks in Starnix"
            )]
            let status = unsafe { zx::sys::zx_restricted_kick(thread.raw_handle(), 0) };
            if status != zx::sys::ZX_OK {
                // zx_restricted_kick() could return ZX_ERR_BAD_STATE if the target thread is already in the
                // DYING or DEAD states. That's fine since it means that the task is in the process of
                // tearing down, so allow it.
                assert_eq!(status, zx::sys::ZX_ERR_BAD_STATE);
            }
        }
    }

    pub fn command(&self) -> TaskCommand {
        self.persistent_info.command.lock().clone()
    }

    /// Returns the task's command name if it was explicitly set (via `execve`, `PR_SET_NAME`, or
    /// `/proc/<pid>/[task/<tid>/]comm`), or `None` if the task is still using the command name
    /// inherited from `fork` or `clone`.
    pub fn explicit_command(&self) -> Option<TaskCommand> {
        self.has_explicit_command.load(Ordering::Relaxed).then(|| self.command())
    }

    /// Constructs a [`TaskCommand`] from a Linux UAPI `comm` byte slice (`PR_SET_NAME` or
    /// `/proc/<pid>/comm`). For the thread-group leader, extends the name from `argv[0]` in user
    /// memory when `comm` is a substring of `argv[0]`'s basename.
    pub fn command_from_comm(&self, comm: &[u8]) -> TaskCommand {
        let name = TaskCommand::new(comm);
        if self.is_leader()
            && let Ok(argv0) = self.read_argv0()
        {
            name.with_argv0(&argv0)
        } else {
            name
        }
    }

    /// Sets the task's command name. Returns `false` for a dead task.
    pub fn set_command_name(&self, new_name: TaskCommand) -> bool {
        let Ok(running_state) = self.running_state() else {
            log_warn!("Cannot set command name for dead task {}", self.get_tid());
            return false;
        };

        let is_leader = self.is_leader();

        // Acquire this before modifying Zircon state to ensure consistency under concurrent access.
        let mut command_guard = self.persistent_info.command_guard();

        // Set the name on the Linux thread. If the thread has already exited concurrently in
        // Zircon, `set_zx_name` safely ignores `ZX_ERR_BAD_STATE`.
        if let Some(thread) = running_state.thread.get() {
            set_zx_name(thread.thread.as_ref(), new_name.as_bytes());
        }

        // If this is the thread group leader, use this name for the process too.
        if is_leader {
            set_zx_name(&*self.thread_group().process, new_name.as_bytes());
            let _ = zx::Thread::raise_user_exception(
                zx::RaiseExceptionOptions::TARGET_JOB_DEBUGGER,
                zx::sys::ZX_EXCP_USER_CODE_PROCESS_NAME_CHANGED,
                0,
            );
        }

        // Compute `name_changed` after updating the Zircon thread and process names, because newly
        // spawned threads start with the placeholder Zircon name `"user-thread"` while inheriting
        // the parent's `TaskCommand`.
        let name_changed = *command_guard != new_name;
        if name_changed {
            *command_guard = new_name;
        }
        let became_explicit =
            !self.has_explicit_command.write(&command_guard).swap(true, Ordering::Relaxed);
        // Avoid a lock cycle by dropping the guard before notifying memory attribution of the
        // change.
        drop(command_guard);

        let role_identity_changed = name_changed || became_explicit;
        if !role_identity_changed && self.scheduler_state.lock().has_committed_role() {
            return true;
        }

        if role_identity_changed && is_leader {
            let tasks = {
                let thread_group = self.thread_group().read();
                if name_changed && let Some(notifier) = &thread_group.notifier {
                    let _ =
                        notifier.send(MemoryAttributionLifecycleEvent::name_change(self.tid.id));
                }
                thread_group.tasks()
            };
            for task in tasks {
                if let Err(err) = task.sync_scheduler_state_to_role() {
                    log_warn!(err:?; "Failed to update scheduler role after process name change.");
                }
            }
        } else if let Err(err) = self.sync_scheduler_state_to_role() {
            log_warn!(err:?; "Failed to update scheduler role after thread name change.");
        }
        true
    }

    /// Copies `no_new_privs`, seccomp filters, and seccomp filter state from `src`.
    ///
    /// `self` must be a newly created task whose seccomp state is still `SeccompStateValue::None`.
    /// `src_tg` proves that `src`'s thread group lock is held during this call. For sibling threads,
    /// callers must also hold the write lock across this call and adding `self` to the thread group
    /// so the copy stays atomic with `SECCOMP_FILTER_FLAG_TSYNC`.
    pub(super) fn sync_seccomp_from(&self, src: &Task, src_tg: ThreadGroupStateRef<'_>) {
        debug_assert!(std::ptr::eq(src.thread_group().as_ref(), src_tg.base));
        let (no_new_privs, seccomp_filters, seccomp_state_value) = {
            let src_state = src.read();
            (
                src_state.no_new_privs(),
                src_state.seccomp_filters.clone(),
                src.seccomp_filter_state.get(),
            )
        };
        let mut dst_state = self.write();
        if no_new_privs {
            dst_state.enable_no_new_privs();
        }
        dst_state.seccomp_filters = seccomp_filters;
        match seccomp_state_value {
            SeccompStateValue::None => {}
            SeccompStateValue::Strict => {
                self.seccomp_filter_state
                    .set_strict(&dst_state)
                    .expect("newly created task starts in SeccompStateValue::None");
            }
            SeccompStateValue::UserDefined => {
                self.seccomp_filter_state
                    .set_user_defined(&dst_state.seccomp_filters.always_allow, &dst_state)
                    .expect("newly created task starts in SeccompStateValue::None");
            }
        }
    }

    pub fn state_code(&self) -> TaskStateCode {
        if !self.is_running() {
            return TaskStateCode::Zombie;
        }

        let state_code = self.read().unrefined_state_code();
        self.refine_state_code(state_code)
    }

    /// Refines a state code read from the task's mutable state with the scheduling state of the
    /// Zircon thread that runs a kernel thread. Must not be called with the task's state lock held.
    ///
    /// Kernel threads wait on Zircon objects and Rust synchronization primitives instead of Starnix
    /// waiters, so their run state is `Running` even while they are blocked. Report them as
    /// sleeping when Zircon says the thread is blocked or suspended, as Linux does for idle kernel
    /// threads.
    pub fn refine_state_code(&self, unrefined: UnrefinedTaskStateCode) -> TaskStateCode {
        let state_code = unrefined.0;
        if state_code != TaskStateCode::Running {
            return state_code;
        }
        let Ok(running_state) = self.running_state() else {
            return TaskStateCode::Zombie;
        };
        let Some(thread) = running_state.kernel_thread.as_ref() else {
            return state_code;
        };
        match thread.info().map(|info| info.state) {
            Ok(zx::ThreadState::Blocked(_)) | Ok(zx::ThreadState::Suspended) => {
                TaskStateCode::Sleeping
            }
            // The thread exited after `running_state()` was read above.
            Ok(zx::ThreadState::Dying) | Ok(zx::ThreadState::Dead) => TaskStateCode::Zombie,
            _ => state_code,
        }
    }

    pub fn time_stats(&self) -> TaskTimeStats {
        use zx::Task;
        // TODO(https://fxbug.dev/297440106): Return time stats for zombie tasks.
        let running_state = match self.running_state() {
            Ok(running_state) => running_state,
            Err(_) => return TaskTimeStats::default(),
        };
        let info = match running_state.thread.get() {
            Some(thread) => thread.get_runtime_info().expect("Failed to get thread stats"),
            None => return TaskTimeStats::default(),
        };

        TaskTimeStats {
            user_time: zx::MonotonicDuration::from_nanos(info.cpu_time),
            // TODO(https://fxbug.dev/42078242): How can we calculate system time?
            system_time: zx::MonotonicDuration::default(),
        }
    }

    pub fn get_signal_action(&self, signal: Signal) -> sigaction_t {
        self.thread_group().signal_actions().get(signal)
    }

    pub fn should_check_for_pending_signals(&self) -> bool {
        self.flags().intersects(
            TaskFlags::KERNEL_SIGNALS_AVAILABLE
                | TaskFlags::SIGNALS_AVAILABLE
                | TaskFlags::TEMPORARY_SIGNAL_MASK,
        ) || self.thread_group.has_pending_signals.load(Ordering::Relaxed)
    }

    /// Resets any modified per-task signal state (queued signals including masked ones, signal
    /// masks, saved masks, and alternate stacks) back to default, while staying lock-free when no
    /// per-task signal state has been modified.
    pub fn reset_signal_state_if_flagged(&self) {
        if self.flags().intersects(TaskFlags::SIGNAL_STATE_FLAGS) {
            self.write().reset_signal_state();
        }
    }

    /// Returns whether a deliverable signal or a task/thread-group stop is pending for this task.
    pub fn is_interrupt_pending(&self) -> bool {
        // Assert lock ordering upfront so LockDep catches callers holding higher-level locks even
        // when no signals are pending. `TaskMutableStateLock` precedes
        // `ThreadGroupPendingSignalsLock`, so checking it covers both slow-path locks.
        assert_lock_level::<TaskMutableStateLock>();

        if self.load_stopped().is_stopping_or_stopped()
            || self.thread_group().load_stopped().is_stopping_or_stopped()
        {
            return true;
        }
        let maybe_has_signals = self.flags().contains(TaskFlags::SIGNALS_AVAILABLE)
            || self.thread_group.has_pending_signals.load(Ordering::Relaxed);
        if !maybe_has_signals {
            return false;
        }
        self.read().is_any_signal_pending()
    }

    /// Returns whether a kernel signal (such as a cgroup freeze) is pending for this task.
    pub fn has_pending_kernel_signal(&self) -> bool {
        self.flags().contains(TaskFlags::KERNEL_SIGNALS_AVAILABLE)
    }

    /// Returns the process and thread KOIDs for this task if both are available.
    ///
    /// The thread handle is always attached before task startup; a task without a valid
    /// backing process (a Starnix kernel thread) is intentionally excluded.
    pub fn get_zircon_identity(&self) -> Option<ZirconIdentity> {
        let process = self.thread_group().get_process_koid().ok()?;
        let thread = self.running_state().ok()?.thread.get()?.koid();
        Some(ZirconIdentity { process, thread })
    }

    /// Record the pid - koid mapping for tracing and profiling tools.
    pub fn record_pid_koid_mapping(&self) {
        if !self.kernel().trace_event_manager.is_recording() {
            return;
        }
        if let Some(identity) = self.get_zircon_identity() {
            self.kernel().trace_event_manager.record(self.get_pid(), self.get_tid(), identity);
        }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        debug_assert!(self.running_state.is_none());
        // An exiting task detaches all its tracees, and an exited task cannot attach new ones.
        debug_assert!(self.ptracees.get_mut().is_empty());
    }
}

impl MemoryAccessor for Task {
    fn read_memory<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        // Using a `Task` to read memory generally indicates that the memory
        // is being read from a task different than the `CurrentTask`. When
        // this `Task` is not current, its address space is not mapped
        // so access must go through the VMO.
        self.mm()?.syscall_read_memory(addr, bytes)
    }

    fn read_memory_partial_until_null_byte<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        // Using a `Task` to read memory generally indicates that the memory
        // is being read from a task different than the `CurrentTask`. When
        // this `Task` is not current, its address space is not mapped
        // so access must go through the VMO.
        self.mm()?.syscall_read_memory_partial_until_null_byte(addr, bytes)
    }

    fn read_memory_partial<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        // Using a `Task` to read memory generally indicates that the memory
        // is being read from a task different than the `CurrentTask`. When
        // this `Task` is not current, its address space is not mapped
        // so access must go through the VMO.
        self.mm()?.syscall_read_memory_partial(addr, bytes)
    }

    fn write_memory(&self, addr: UserAddress, bytes: &[u8]) -> Result<usize, Errno> {
        // Using a `Task` to write memory generally indicates that the memory
        // is being written to a task different than the `CurrentTask`. When
        // this `Task` is not current, its address space is not mapped
        // so access must go through the VMO.
        self.mm()?.syscall_write_memory(addr, bytes)
    }

    fn write_memory_partial(&self, addr: UserAddress, bytes: &[u8]) -> Result<usize, Errno> {
        // Using a `Task` to write memory generally indicates that the memory
        // is being written to a task different than the `CurrentTask`. When
        // this `Task` is not current, its address space is not mapped
        // so access must go through the VMO.
        self.mm()?.syscall_write_memory_partial(addr, bytes)
    }

    fn zero(&self, addr: UserAddress, length: usize) -> Result<usize, Errno> {
        // Using a `Task` to zero memory generally indicates that the memory
        // is being zeroed from a task different than the `CurrentTask`. When
        // this `Task` is not current, its address space is not mapped
        // so access must go through the VMO.
        self.mm()?.syscall_zero(addr, length)
    }
}

impl fmt::Debug for Task {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}[{}]", self.pid, self.tid, *self.persistent_info.command.lock())
    }
}

impl cmp::PartialEq for Task {
    fn eq(&self, other: &Self) -> bool {
        let ptr: *const Task = self;
        let other_ptr: *const Task = other;
        ptr == other_ptr
    }
}

impl cmp::Eq for Task {}

#[cfg(test)]
mod test {
    use super::*;
    use crate::mm::{DesiredAddress, MappingOptions, PAGE_SIZE, ProtectionFlags};
    use crate::security;
    use crate::signals::{send_freeze_signal, send_signal};
    use crate::task::{SchedulerManager, SchedulingPolicy};
    use crate::testing::*;
    use crate::vfs::new_memfd;
    use fidl_fuchsia_scheduler::RoleManagerMarker;
    use role_overrides::RoleOverrides;
    use starnix_sync::{DirEntryChildrenLevel, LockDepRwLock};
    use starnix_uapi::auth::{CAP_SYS_ADMIN, Capabilities};
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::resource_limits::Resource;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::signals::{SIGCHLD, SIGUSR1, SIGUSR2};
    use starnix_uapi::{CLONE_FILES, CLONE_FS, CLONE_SIGHAND, CLONE_THREAD, CLONE_VM, rlimit};
    use std::sync::mpsc::sync_channel;

    #[::fuchsia::test]
    async fn test_tid_allocation() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            assert_eq!(current_task.get_tid(), 1);
            let another_current = create_task(&kernel, "another-task");
            let another_tid = another_current.get_tid();
            assert!(another_tid >= 2);

            let pids = &kernel.pids;
            assert_eq!(pids.get(1).unwrap().get_task().unwrap().get_tid(), 1);
            assert_eq!(pids.get(another_tid).unwrap().get_task().unwrap().get_tid(), another_tid);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_clone_pid_and_parent_pid() {
        spawn_kernel_and_run(async |current_task| {
            let thread = current_task.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );
            assert_eq!(current_task.get_pid(), thread.get_pid());
            assert_ne!(current_task.get_tid(), thread.get_tid());
            assert_eq!(current_task.pid, thread.thread_group().leader);

            let child_task = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_ne!(current_task.get_pid(), child_task.get_pid());
            assert_ne!(current_task.get_tid(), child_task.get_tid());
            assert_eq!(current_task.get_pid(), child_task.thread_group().read().get_ppid());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_root_capabilities() {
        spawn_kernel_and_run(async |current_task| {
            assert!(security::is_task_capable_noaudit(current_task, CAP_SYS_ADMIN));
            assert_eq!(current_task.real_creds().cap_inheritable, Capabilities::empty());

            current_task.set_creds(Credentials::with_ids(1, 1));
            assert!(!security::is_task_capable_noaudit(current_task, CAP_SYS_ADMIN));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_snapshot() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let task = create_task(&kernel, "task");
            task.set_creds(Credentials::with_ids(1000, 1000));

            // `capture` may access `files()`, `task().read()`, and `fs().namespace()` while the
            // exec update lock is held (`TaskExecUpdateLock` => `TaskFilesLock`,
            // `TaskMutableStateLock`, and `FsContextStateLock`).
            let (snapshot, (fds, robust_head, mount_ns)) = task.exec_snapshot_with(|scope| {
                let files = scope.files().expect("files");
                assert!(Arc::ptr_eq(files, &task.files()));
                let fds = files.get_all_fds();
                let robust_head = scope.task().read().robust_list_head.addr();
                let mount_ns = scope.fs().expect("fs").namespace();
                (fds, robust_head, mount_ns)
            });
            assert!(fds.is_empty());
            assert_eq!(robust_head, UserAddress::NULL);
            assert!(Arc::ptr_eq(&mount_ns, &task.fs().namespace()));
            assert_eq!(snapshot.task().tid, task.tid);
            assert_eq!(snapshot.creds().uid, 1000);
            assert!(!snapshot.is_kthread());
            assert!(Arc::ptr_eq(snapshot.mm().unwrap(), &task.mm().unwrap()));

            let system_task = kernel.kthreads.system_thread_group().leader.get_task().unwrap();
            let kthread_snapshot = system_task.exec_snapshot();
            assert!(kthread_snapshot.is_kthread());
            assert_eq!(kthread_snapshot.mm().err(), Some(errno!(EINVAL)));

            // Non-FD callers do not acquire `TaskFilesLock` inside `exec_snapshot_with`.
            let running_state = Arc::clone(task.running_state());
            std::thread::scope(|s| {
                let (locked_tx, locked_rx) = std::sync::mpsc::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                s.spawn(move || {
                    let _files_guard = running_state.files.lock();
                    let _ = locked_tx.send(());
                    let _ = release_rx.recv();
                });
                locked_rx.recv().unwrap();
                let (_snapshot, non_fd_head) =
                    task.exec_snapshot_with(|scope| scope.task().read().robust_list_head.addr());
                assert_eq!(non_fd_head, UserAddress::NULL);
                release_tx.send(()).unwrap();
            });

            // The snapshot is not affected by later credential changes.
            task.set_creds(Credentials::with_ids(2000, 2000));
            assert_eq!(snapshot.creds().uid, 1000);
            assert_eq!(task.exec_snapshot().creds().uid, 2000);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exec_snapshot_defers_last_mm_drop() {
        spawn_kernel_and_run(async |current_task| {
            let target = create_task(current_task.kernel(), "target");
            let mapped_file =
                new_memfd(&target, b"snapshot_drop".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd");
            mapped_file.ftruncate(&target, *PAGE_SIZE).expect("ftruncate");
            mapped_file
                .mmap(
                    &target,
                    DesiredAddress::Any,
                    0,
                    *PAGE_SIZE as usize,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED,
                )
                .expect("mmap");
            let weak_node = Arc::downgrade(&mapped_file.node());
            drop(mapped_file);

            let target_task = Arc::clone(&target.task);
            let snapshot = target_task.exec_snapshot();
            // Exiting `target` releases its own `MemoryManager` reference, leaving `snapshot` as
            // the final owner.
            drop(target);
            assert!(weak_node.upgrade().is_some(), "snapshot should still keep mapped node alive");

            // Dropping `snapshot` under a caller lock ordered above `TaskExecUpdateLock` must
            // defer tearing down the final `MemoryManager` until `Unlocked`.
            {
                let lock = LockDepRwLock::<(), DirEntryChildrenLevel>::new(());
                let _guard = lock.write();
                drop(snapshot);
                assert!(
                    weak_node.upgrade().is_some(),
                    "TaskExecSnapshot::drop must defer tearing down the final MemoryManager"
                );
            }

            current_task.trigger_delayed_releaser();
            assert!(weak_node.upgrade().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_is_spawned() {
        spawn_kernel_and_run(async |current_task| {
            // The init task should be marked as spawned, because it is executing.
            assert!(current_task.is_spawned());

            // A cloned task should not be marked as spawned, because it has not yet been executed.
            let child = current_task
                .clone_task(
                    0,
                    Some(SIGCHLD),
                    UserRef::default(),
                    UserRef::default(),
                    UserRef::default(),
                )
                .expect("failed to create task in test");
            assert!(!child.is_spawned());
            child.release(());

            // A cloned task for a test should be marked as spawned, because we intentionally avoid
            // spawning threads for test tasks but want them to behave as normal tasks.
            let test_child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert!(test_child.is_spawned());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_task_lifecycle_transitions() {
        spawn_kernel_and_run(async |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_task = child.task.clone();

            // Initially Running.
            assert!(matches!(&*child_task.lifecycle_state(), TaskLifecycleState::Running));
            assert!(child_task.running_state().is_ok());
            assert!(!child_task.is_exitted());
            assert_eq!(child_task.exit_status(), None);
            assert!(child_task.zombie_state().is_none());
            let unrefined_while_running = child_task.read().unrefined_state_code();
            assert_eq!(
                child_task.refine_state_code(unrefined_while_running),
                TaskStateCode::Running
            );

            // Transition to Exiting.
            child_task.write().set_exiting(ExitStatus::Exit(42));
            assert!(matches!(
                &*child_task.lifecycle_state(),
                TaskLifecycleState::Exiting(ExitStatus::Exit(42))
            ));
            assert!(child_task.running_state().is_ok());
            assert!(child_task.is_exitted());
            assert_eq!(child_task.exit_status(), Some(ExitStatus::Exit(42)));
            assert!(child_task.zombie_state().is_none());

            // Calling set_exiting() again preserves original exit status.
            child_task.write().set_exiting(ExitStatus::Exit(99));
            assert_eq!(child_task.exit_status(), Some(ExitStatus::Exit(42)));

            // Transition to Exited via drop.
            drop(child);
            assert!(matches!(&*child_task.lifecycle_state(), TaskLifecycleState::Exited(_)));
            assert!(child_task.running_state().is_err());
            assert!(child_task.is_exitted());
            assert_eq!(child_task.exit_status(), Some(ExitStatus::Exit(42)));
            assert!(child_task.zombie_state().is_some());
            // A state code snapshotted as Running before the task exited is refined to Zombie.
            assert_eq!(
                child_task.refine_state_code(unrefined_while_running),
                TaskStateCode::Zombie
            );

            // Transition to Reaped.
            child_task.write().set_reaped();
            assert!(matches!(&*child_task.lifecycle_state(), TaskLifecycleState::Reaped(_)));
            assert!(child_task.running_state().is_err());
            assert!(child_task.is_exitted());
            assert_eq!(child_task.exit_status(), Some(ExitStatus::Exit(42)));
            assert!(child_task.zombie_state().is_some());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_task_lifecycle_running_to_exited() {
        spawn_kernel_and_run(async |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_task = child.task.clone();
            drop(child);
            assert!(matches!(&*child_task.lifecycle_state(), TaskLifecycleState::Exited(_)));
            assert!(child_task.is_exitted());
            assert_eq!(child_task.exit_status(), Some(ExitStatus::Exit(0)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exit_status_observable_once_exitted() {
        spawn_kernel_and_run(async |current_task| {
            // A task that observes itself as `EXITED` skips its syscall and relies on
            // `exit_status()` to stop returning to userspace, so `exit_status()` must never be
            // `None` once another thread has marked it `EXITED`.
            let (task_sender, task_receiver) = std::sync::mpsc::channel::<Arc<Task>>();
            let (status_sender, status_receiver) = std::sync::mpsc::channel();
            let observing = Arc::new(AtomicBool::new(false));
            let observer = std::thread::spawn({
                let observing = observing.clone();
                move || {
                    for task in task_receiver {
                        observing.store(true, Ordering::Release);
                        while !task.is_exitted() {
                            std::hint::spin_loop();
                        }
                        status_sender.send(task.exit_status()).expect("send exit status");
                    }
                }
            });
            for _ in 0..1000 {
                // Use threads rather than processes to avoid accumulating zombie children.
                let child = current_task.clone_task_for_test(
                    (CLONE_THREAD | CLONE_SIGHAND | CLONE_VM | CLONE_FILES | CLONE_FS) as u64,
                    None,
                );
                let child_task = child.task.clone();
                task_sender.send(child_task.clone()).expect("send task to observer");
                // Mark the task as exiting only once the observer is spinning on `EXITED`.
                while !observing.swap(false, Ordering::Acquire) {
                    std::hint::spin_loop();
                }
                child_task.write().set_exiting(ExitStatus::Exit(42));
                assert_eq!(
                    status_receiver.recv().expect("receive exit status"),
                    Some(ExitStatus::Exit(42))
                );
            }
            std::mem::drop(task_sender);
            observer.join().expect("join observer");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_clone_rlimit() {
        spawn_kernel_and_run(async |current_task| {
            let prev_fsize = current_task.thread_group().get_rlimit(Resource::FSIZE);
            assert_ne!(prev_fsize, 10);
            current_task
                .thread_group()
                .limits
                .lock()
                .set(Resource::FSIZE, rlimit { rlim_cur: 10, rlim_max: 100 });
            let current_fsize = current_task.thread_group().get_rlimit(Resource::FSIZE);
            assert_eq!(current_fsize, 10);

            let child_task = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_fsize = child_task.thread_group().get_rlimit(Resource::FSIZE);
            assert_eq!(child_fsize, 10)
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_command_name_syncs_scheduler_role() {
        use crate::task::SchedulerManager;

        let mut builder = RoleOverrides::new();
        builder.add("test-role").processes(["renamed-thread"]).threads(["renamed-thread"]);
        let overrides = builder.build().unwrap();

        let scheduler_manager = SchedulerManager::new_for_tests(None, overrides);

        spawn_kernel_with_scheduler_and_run_sync(scheduler_manager, |current_task| {
            let scheduler = &current_task.thread_group().kernel.scheduler;

            // Before rename, check task's role name.
            let initial_state = current_task.scheduler_state.lock().clone();
            let initial_role = scheduler.role_name(current_task, &initial_state);
            assert_ne!(initial_role, "test-role");

            // Rename the task's thread to renamed-thread.
            current_task.set_command_name(TaskCommand::new(b"renamed-thread"));

            let renamed_state = current_task.scheduler_state.lock().clone();
            let renamed_role = scheduler.role_name(current_task, &renamed_state);
            assert_eq!(renamed_role, "test-role");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_command_name_on_leader_syncs_sibling_scheduler_roles() {
        use crate::task::SchedulerManager;
        use fidl_fuchsia_scheduler::{
            RoleManagerMarker, RoleManagerRequest, RoleManagerSetRoleResponse,
        };
        use futures::StreamExt as _;
        use starnix_sync::Mutex;

        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        let committed_roles = Arc::new(Mutex::new(Vec::<String>::new()));
        let committed_roles_server = committed_roles.clone();
        std::thread::spawn(move || {
            let mut executor = fuchsia_async::LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server_end.into_stream();
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        RoleManagerRequest::GetProfileForRole { responder, .. } => {
                            let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                        }
                        RoleManagerRequest::SetRole { payload, responder } => {
                            committed_roles_server.lock().push(payload.role.unwrap().role);
                            let _ = responder.send(Ok(RoleManagerSetRoleResponse::default()));
                        }
                        _ => unreachable!(),
                    }
                }
            });
        });

        let mut builder = RoleOverrides::new();
        builder.add("leader-role").processes(["my-app"]).threads(["my-app"]);
        builder.add("render-role").processes(["my-app"]).threads(["RenderThread"]);
        let overrides = builder.build().unwrap();
        let scheduler_manager = SchedulerManager::new_for_tests(Some(role_manager), overrides);

        spawn_kernel_with_scheduler_and_run_sync(scheduler_manager, move |current_task| {
            let sibling = current_task.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );
            assert!(!sibling.is_leader());
            let leader_thread = current_task.running_state().thread.get().unwrap().clone();
            sibling.running_state().thread.set(leader_thread).unwrap();

            // Rename the sibling thread before the leader renames the process. Because the leader's
            // command name is still "test-task", the sibling does not match "my-app" yet.
            sibling.set_command_name(TaskCommand::new(b"RenderThread"));
            assert!(!committed_roles.lock().contains(&"render-role".to_string()));

            committed_roles.lock().clear();

            // Renaming the thread group leader updates the process name and re-evaluates scheduler
            // roles for all sibling threads in the thread group.
            current_task.set_command_name(TaskCommand::new(b"my-app"));
            let roles = committed_roles.lock().clone();
            assert!(roles.contains(&"leader-role".to_string()), "roles: {roles:?}");
            assert!(roles.contains(&"render-role".to_string()), "roles: {roles:?}");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fork_does_not_inherit_custom_role() {
        use crate::task::SchedulerManager;

        let mut builder = RoleOverrides::new();
        builder.add("test-role").processes(["renamed-thread"]).threads(["renamed-thread"]);
        let overrides = builder.build().unwrap();

        let scheduler_manager = SchedulerManager::new_for_tests(None, overrides);

        spawn_kernel_with_scheduler_and_run_sync(scheduler_manager, |current_task| {
            current_task.set_command_name(TaskCommand::new(b"renamed-thread"));

            let scheduler = &current_task.thread_group().kernel.scheduler;
            let parent_state = current_task.scheduler_state.lock().clone();
            let parent_role = scheduler.role_name(current_task, &parent_state);
            assert_eq!(parent_role, "test-role");

            // Fork a child process. Even though it inherits the parent's command name
            // ("renamed-thread"), it has not called `execve` or `PR_SET_NAME`, so it should not
            // inherit the parent's custom role override.
            let child = current_task.clone_task_for_test(0, None);
            assert_eq!(child.command(), TaskCommand::new(b"renamed-thread"));

            let initial_state = child.scheduler_state.lock().clone();
            let initial_role = scheduler.role_name(&child, &initial_state);
            assert_ne!(initial_role, "test-role");

            // Once the child explicitly sets its command name (e.g. via `PR_SET_NAME` or
            // `execve`), custom role overrides apply.
            child.set_command_name(TaskCommand::new(b"renamed-thread"));

            let renamed_state = child.scheduler_state.lock().clone();
            let renamed_role = scheduler.role_name(&child, &renamed_state);
            assert_eq!(renamed_role, "test-role");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_command_from_comm_only_embeds_argv0_on_leader() {
        spawn_kernel_and_run(async |current_task| {
            let argv0_bytes = b"/bin/my_long_command_name\0";
            let addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(addr, argv0_bytes).expect("write argv0");
            {
                let mm = current_task.mm().expect("mm");
                let mut mm_state = mm.state.write();
                mm_state.argv_start = addr;
                mm_state.argv_end = (addr + argv0_bytes.len()).expect("argv_end");
            }

            // Updating the leader task's command name embeds argv[0] when the truncated name is a
            // substring of argv[0].
            current_task.set_command_name(current_task.command_from_comm(b"my_long_command"));
            let cmd = current_task.command();
            assert_eq!(cmd.as_bytes(), b"my_long_command_name");
            assert_eq!(cmd.comm_name(), b"my_long_command");

            // Updating a non-leader thread's command name does not embed the process-wide argv[0].
            let thread = current_task.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );
            assert!(!thread.is_leader());
            thread.set_command_name(thread.command_from_comm(b"my_long_command"));
            let cmd = thread.command();
            assert_eq!(cmd.as_bytes(), b"my_long_command");
            assert_eq!(cmd.comm_name(), b"my_long_command");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_scheduler_priority_validates_policy() {
        spawn_kernel_and_run(async |current_task| {
            let non_realtime = SchedulingPolicy::Normal.realtime_priority_from(0).unwrap();
            let realtime_10 = SchedulingPolicy::Fifo.realtime_priority_from(10).unwrap();
            let realtime_20 = SchedulingPolicy::Fifo.realtime_priority_from(20).unwrap();

            assert!(SchedulingPolicy::Normal.is_valid_priority(non_realtime));
            assert!(!SchedulingPolicy::Normal.is_valid_priority(realtime_10));
            assert!(SchedulingPolicy::Fifo.is_valid_priority(realtime_10));
            assert!(!SchedulingPolicy::Fifo.is_valid_priority(non_realtime));

            assert_eq!(current_task.scheduler_state.lock().policy, SchedulingPolicy::Normal);
            assert_eq!(current_task.scheduler_state.lock().realtime_priority, non_realtime);

            // Passing a non-zero real-time priority while `SchedulingPolicy::Normal` returns
            // `EINVAL` without mutating `realtime_priority`.
            assert_eq!(
                current_task.update_scheduler_state_then_role(|scheduler_state| {
                    scheduler_state.realtime_priority = realtime_10;
                    Ok(())
                }),
                error!(EINVAL)
            );
            assert_eq!(current_task.scheduler_state.lock().realtime_priority, non_realtime);

            current_task
                .update_scheduler_state_then_role(|scheduler_state| {
                    scheduler_state.policy = SchedulingPolicy::Fifo;
                    scheduler_state.realtime_priority = realtime_10;
                    scheduler_state.reset_on_fork = false;
                    Ok(())
                })
                .expect("update policy and priority");
            assert_eq!(current_task.scheduler_state.lock().policy, SchedulingPolicy::Fifo);
            assert_eq!(current_task.scheduler_state.lock().realtime_priority, realtime_10);

            current_task
                .update_scheduler_state_then_role(|scheduler_state| {
                    scheduler_state.realtime_priority = realtime_20;
                    Ok(())
                })
                .expect("update priority");
            assert_eq!(current_task.scheduler_state.lock().realtime_priority, realtime_20);

            // Passing `NON_REAL_TIME` while `SchedulingPolicy::Fifo` returns `EINVAL` without
            // mutating `realtime_priority`.
            assert_eq!(
                current_task.update_scheduler_state_then_role(|scheduler_state| {
                    scheduler_state.realtime_priority = non_realtime;
                    Ok(())
                }),
                error!(EINVAL)
            );
            assert_eq!(current_task.scheduler_state.lock().realtime_priority, realtime_20);

            // Setting policy and priority together also validates their combination and rolls back
            // on mismatch.
            assert_eq!(
                current_task.update_scheduler_state_then_role(|scheduler_state| {
                    scheduler_state.policy = SchedulingPolicy::Normal;
                    scheduler_state.realtime_priority = realtime_10;
                    scheduler_state.reset_on_fork = true;
                    Ok(())
                }),
                error!(EINVAL)
            );
            assert_eq!(current_task.scheduler_state.lock().policy, SchedulingPolicy::Fifo);
            assert_eq!(current_task.scheduler_state.lock().realtime_priority, realtime_20);
            assert!(!current_task.scheduler_state.lock().reset_on_fork);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_update_scheduler_state_rolls_back_on_commit_error() {
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        // Drop the server endpoint so RoleManager FIDL calls fail and `commit_thread_role`
        // returns `Err(EINVAL)`.
        drop(server_end);

        let overrides = RoleOverrides::new().build().unwrap();
        let scheduler_manager = SchedulerManager::new_for_tests(Some(role_manager), overrides);

        spawn_kernel_with_scheduler_and_run_sync(scheduler_manager, |current_task| {
            let initial_state = current_task.scheduler_state.lock().clone();
            let realtime_10 = SchedulingPolicy::Fifo.realtime_priority_from(10).unwrap();
            let nicer = NormalPriority::from_setpriority_syscall(-5);

            assert_eq!(
                current_task.update_scheduler_state_then_role(|scheduler_state| {
                    scheduler_state.policy = SchedulingPolicy::Fifo;
                    scheduler_state.realtime_priority = realtime_10;
                    scheduler_state.reset_on_fork = true;
                    scheduler_state.uclamp_min = 256;
                    scheduler_state.uclamp_max = 768;
                    Ok(())
                }),
                error!(EINVAL)
            );
            assert_eq!(*current_task.scheduler_state.lock(), initial_state);

            assert_eq!(current_task.set_scheduler_nice(nicer), error!(EINVAL));
            assert_eq!(*current_task.scheduler_state.lock(), initial_state);

            // Also verify rollback when the updater closure itself returns an error after mutating
            // fields.
            assert_eq!(
                current_task.update_scheduler_state_then_role(|scheduler_state| {
                    scheduler_state.policy = SchedulingPolicy::Fifo;
                    scheduler_state.realtime_priority = realtime_10;
                    scheduler_state.normal_priority = nicer;
                    scheduler_state.reset_on_fork = true;
                    scheduler_state.uclamp_min = 128;
                    scheduler_state.uclamp_max = 512;
                    error!(EPERM)
                }),
                error!(EPERM)
            );
            assert_eq!(*current_task.scheduler_state.lock(), initial_state);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_copy_state_from_preserves_dirty_snapshot() {
        spawn_kernel_and_run(async |current_task| {
            let mut state = current_task.write();
            assert!(state.captured_thread_state.is_none());

            state.copy_state_from(current_task);
            assert!(state.captured_thread_state.is_some());
            assert!(!state.captured_thread_state.as_ref().unwrap().dirty);

            // Mark the captured state as dirty to simulate a tracer poking a register.
            state.captured_thread_state.as_mut().unwrap().dirty = true;

            // Consecutive calls to copy_state_from must preserve the existing snapshot.
            state.copy_state_from(current_task);
            assert!(state.captured_thread_state.as_ref().unwrap().dirty);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_temporary_signal_mask_without_pending_signals() {
        spawn_kernel_and_run(async |current_task| {
            assert!(!current_task.flags().intersects(TaskFlags::SIGNAL_STATE_FLAGS));

            current_task.write().set_temporary_signal_mask(SigSet::from(SIGUSR1));
            assert!(current_task.flags().contains(TaskFlags::TEMPORARY_SIGNAL_MASK));
            assert!(current_task.flags().contains(TaskFlags::SIGNAL_STATE_MODIFIED));
            assert!(!current_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));

            current_task.write().restore_signal_mask();
            assert!(!current_task.flags().intersects(TaskFlags::SIGNAL_STATE_FLAGS));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_temporary_signal_mask_masks_pending_signal() {
        spawn_kernel_and_run(async |current_task| {
            current_task.write().enqueue_signal(SignalInfo::kernel(SIGUSR1));
            assert!(current_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));
            assert!(!current_task.flags().contains(TaskFlags::TEMPORARY_SIGNAL_MASK));

            current_task.write().set_temporary_signal_mask(SigSet::from(SIGUSR1));
            assert!(current_task.flags().contains(TaskFlags::TEMPORARY_SIGNAL_MASK));
            assert!(!current_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));

            current_task.write().restore_signal_mask();
            assert!(!current_task.flags().contains(TaskFlags::TEMPORARY_SIGNAL_MASK));
            assert!(current_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_temporary_signal_mask_unmasks_pending_signal() {
        spawn_kernel_and_run(async |current_task| {
            current_task.write().set_signal_mask(SigSet::from(SIGUSR1));
            current_task.write().enqueue_signal(SignalInfo::kernel(SIGUSR1));
            assert!(!current_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));
            assert!(!current_task.flags().contains(TaskFlags::TEMPORARY_SIGNAL_MASK));

            current_task.write().set_temporary_signal_mask(SigSet::default());
            assert!(current_task.flags().contains(TaskFlags::TEMPORARY_SIGNAL_MASK));
            assert!(current_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));

            current_task.write().restore_signal_mask();
            assert!(!current_task.flags().contains(TaskFlags::TEMPORARY_SIGNAL_MASK));
            assert!(!current_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_reset_signal_state_clears_signal_state_and_preserves_unrelated_flags() {
        spawn_kernel_and_run(async |current_task| {
            current_task.write().set_spawned();
            send_freeze_signal(&current_task.task).expect("send_freeze_signal should succeed");
            {
                let mut state = current_task.write();
                state.set_signal_mask(SigSet::from(SIGUSR2));
                state.set_temporary_signal_mask(SigSet::default());
                state.set_sigaltstack(Some(sigaltstack { ss_size: 4096, ..Default::default() }));
                state.enqueue_signal(SignalInfo::kernel(SIGUSR1));
            }

            assert!(current_task.flags().contains(TaskFlags::SPAWNED));
            assert!(current_task.flags().contains(TaskFlags::KERNEL_SIGNALS_AVAILABLE));
            assert!(current_task.flags().contains(TaskFlags::SIGNALS_AVAILABLE));
            assert!(current_task.flags().contains(TaskFlags::TEMPORARY_SIGNAL_MASK));
            assert!(current_task.flags().contains(TaskFlags::SIGNAL_STATE_MODIFIED));
            assert!(current_task.is_interrupt_pending());
            assert!(current_task.read().sigaltstack().is_some());

            current_task.write().reset_signal_state();

            assert!(!current_task.flags().intersects(TaskFlags::SIGNAL_STATE_FLAGS));
            assert!(current_task.flags().contains(TaskFlags::SPAWNED));
            assert!(current_task.flags().contains(TaskFlags::KERNEL_SIGNALS_AVAILABLE));
            assert!(current_task.has_pending_kernel_signal());
            assert!(!current_task.is_interrupt_pending());
            {
                let state = current_task.read();
                assert_eq!(state.task_specific_pending_signals(), SigSet::default());
                assert_eq!(state.signal_mask(), SigSet::default());
                assert!(state.sigaltstack().is_none());
                assert!(state.saved_signal_mask().is_none());
            }
            {
                let mut state = current_task.write();
                // Setting a new temporary mask succeeds, proving `saved_mask` was cleared.
                state.set_temporary_signal_mask(SigSet::from(SIGUSR1));
                state.restore_signal_mask();
                // Calling `reset_signal_state` when signal flags are already clear leaves
                // unrelated flags intact.
                state.reset_signal_state();
                assert!(!state.base.flags().intersects(TaskFlags::SIGNAL_STATE_FLAGS));
                assert!(state.base.flags().contains(TaskFlags::SPAWNED));
                assert!(state.base.flags().contains(TaskFlags::KERNEL_SIGNALS_AVAILABLE));
                assert!(state.take_kernel_signal().is_some());
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_reset_signal_state_if_flagged() {
        spawn_kernel_and_run(async |current_task| {
            current_task.write().set_spawned();
            send_freeze_signal(&current_task.task).expect("send_freeze_signal should succeed");

            let assert_lock_free_noop_and_unrelated_preserved = || {
                assert!(!current_task.flags().intersects(TaskFlags::SIGNAL_STATE_FLAGS));
                run_while_task_write_locked(&current_task.task, || {
                    current_task.reset_signal_state_if_flagged();
                });
                assert!(current_task.flags().contains(TaskFlags::SPAWNED));
                assert!(current_task.flags().contains(TaskFlags::KERNEL_SIGNALS_AVAILABLE));
                assert!(current_task.has_pending_kernel_signal());
            };

            // Unflagged initial state stays on the lock-free fast path.
            assert_lock_free_noop_and_unrelated_preserved();

            // Mask-only edit sets `SIGNAL_STATE_MODIFIED` without `SIGNALS_AVAILABLE` or
            // `TEMPORARY_SIGNAL_MASK`, and `reset_signal_state_if_flagged()` clears it.
            current_task.write().set_signal_mask(SigSet::from(SIGUSR1));
            assert!(
                !current_task
                    .flags()
                    .intersects(TaskFlags::SIGNALS_AVAILABLE | TaskFlags::TEMPORARY_SIGNAL_MASK)
            );
            assert!(current_task.flags().contains(TaskFlags::SIGNAL_STATE_MODIFIED));
            current_task.reset_signal_state_if_flagged();
            assert_eq!(current_task.read().signal_mask(), SigSet::default());
            assert_lock_free_noop_and_unrelated_preserved();

            // Clearing the mask explicitly returns to the lock-free fast path.
            current_task.write().set_signal_mask(SigSet::from(SIGUSR1));
            current_task.write().set_signal_mask(SigSet::default());
            assert_lock_free_noop_and_unrelated_preserved();

            // `sigaltstack`-only edit sets `SIGNAL_STATE_MODIFIED`, and
            // `reset_signal_state_if_flagged()` clears it.
            current_task
                .write()
                .set_sigaltstack(Some(sigaltstack { ss_size: 4096, ..Default::default() }));
            assert!(
                !current_task
                    .flags()
                    .intersects(TaskFlags::SIGNALS_AVAILABLE | TaskFlags::TEMPORARY_SIGNAL_MASK)
            );
            assert!(current_task.flags().contains(TaskFlags::SIGNAL_STATE_MODIFIED));
            current_task.reset_signal_state_if_flagged();
            assert!(current_task.read().sigaltstack().is_none());
            assert_lock_free_noop_and_unrelated_preserved();

            // Clearing `sigaltstack` explicitly returns to the lock-free fast path.
            current_task
                .write()
                .set_sigaltstack(Some(sigaltstack { ss_size: 4096, ..Default::default() }));
            current_task.write().set_sigaltstack(None);
            assert_lock_free_noop_and_unrelated_preserved();

            // A signal queued while masked leaves `SIGNALS_AVAILABLE` unset, yet
            // `SIGNAL_STATE_MODIFIED` ensures `reset_signal_state_if_flagged()` still clears it.
            {
                let mut state = current_task.write();
                state.set_signal_mask(SigSet::from(SIGUSR1));
                assert!(state.enqueue_signal(SignalInfo::kernel(SIGUSR1)));
            }
            assert!(
                !current_task
                    .flags()
                    .intersects(TaskFlags::SIGNALS_AVAILABLE | TaskFlags::TEMPORARY_SIGNAL_MASK)
            );
            assert!(current_task.flags().contains(TaskFlags::SIGNAL_STATE_MODIFIED));
            current_task.reset_signal_state_if_flagged();
            assert_eq!(current_task.read().signal_mask(), SigSet::default());
            assert_eq!(current_task.read().task_specific_pending_signals(), SigSet::default());
            assert_lock_free_noop_and_unrelated_preserved();

            // Direct `signals_mut()` mutation sets `SIGNAL_STATE_MODIFIED`.
            current_task.write().signals_mut().alt_stack =
                Some(sigaltstack { ss_size: 4096, ..Default::default() });
            assert!(current_task.flags().contains(TaskFlags::SIGNAL_STATE_MODIFIED));
            current_task.reset_signal_state_if_flagged();
            assert!(current_task.read().sigaltstack().is_none());
            assert_lock_free_noop_and_unrelated_preserved();

            // Cloned task inheriting a non-empty signal mask starts flagged with
            // `SIGNAL_STATE_MODIFIED`.
            current_task.write().set_signal_mask(SigSet::from(SIGUSR2));
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert!(child.flags().contains(TaskFlags::SIGNAL_STATE_MODIFIED));
            child.reset_signal_state_if_flagged();
            assert!(!child.flags().intersects(TaskFlags::SIGNAL_STATE_FLAGS));
            assert_eq!(child.read().signal_mask(), SigSet::default());
            current_task.reset_signal_state_if_flagged();

            assert!(current_task.write().take_kernel_signal().is_some());
        })
        .await;
    }

    /// Runs `f` while a background thread holds the lock guard returned by `acquire`, proving that
    /// `f` stays on a lock-free fast path without acquiring that lock on the calling thread.
    fn run_while_locked<G>(acquire: impl FnOnce() -> G + Send, f: impl FnOnce()) {
        let (locked_tx, locked_rx) = sync_channel::<()>(0);
        let (release_tx, release_rx) = sync_channel::<()>(0);
        std::thread::scope(|scope| {
            let holder = scope.spawn(move || {
                let _guard = acquire();
                let _ = locked_tx.send(());
                let _ = release_rx.recv();
            });

            locked_rx.recv().expect("lock holder panicked before acquiring lock");
            f();
            drop(release_tx);
            holder.join().unwrap();
        });
    }

    /// Runs `f` while a background thread holds `task.write()`, proving that `f` stays on a
    /// lock-free fast path without tripping `assert_lock_level::<TaskMutableStateLock>()` on the
    /// calling thread.
    fn run_while_task_write_locked(task: &Arc<Task>, f: impl FnOnce()) {
        run_while_locked(|| task.write(), f);
    }

    #[::fuchsia::test]
    async fn test_is_interrupt_pending_and_kernel_signals() {
        spawn_kernel_and_run(async move |current_task| {
            // Fast path skips acquiring the task lock when no signals or stops are pending.
            run_while_task_write_locked(&current_task.task, || {
                assert!(!current_task.is_interrupt_pending());
                assert!(!current_task.has_pending_kernel_signal());
            });

            // Task-directed signal respects the signal mask and temporary signal mask, staying on
            // the lock-free fast path when masked (including when delivered via `send_signal`) and
            // after draining.
            current_task.write().set_signal_mask(SigSet::from(SIGUSR1));
            send_signal(&current_task.task, SignalInfo::kernel(SIGUSR1))
                .expect("send_signal should succeed");
            run_while_task_write_locked(&current_task.task, || {
                assert!(!current_task.is_interrupt_pending());
            });
            current_task.write().set_temporary_signal_mask(SigSet::default());
            assert!(current_task.is_interrupt_pending());
            current_task.write().restore_signal_mask();
            run_while_task_write_locked(&current_task.task, || {
                assert!(!current_task.is_interrupt_pending());
            });
            assert!(current_task.write().take_signal_with_mask(SigSet::default()).is_some());
            current_task.write().set_signal_mask(SigSet::default());
            run_while_task_write_locked(&current_task.task, || {
                assert!(!current_task.is_interrupt_pending());
            });

            // Forced task-directed signal still reports an interrupt while masked.
            current_task.write().set_signal_mask(SigSet::from(SIGUSR1));
            current_task.write().enqueue_signal(SignalInfo::forced(SIGUSR1));
            assert!(current_task.is_interrupt_pending());
            assert!(current_task.write().take_signal_with_mask(SigSet::default()).is_some());
            current_task.write().set_signal_mask(SigSet::default());
            run_while_task_write_locked(&current_task.task, || {
                assert!(!current_task.is_interrupt_pending());
            });

            // Thread-group-directed signal respects the task's signal mask and returns to the
            // lock-free fast path once drained.
            current_task.write().set_signal_mask(SigSet::from(SIGUSR1));
            current_task.thread_group().write().send_signal(SignalInfo::kernel(SIGUSR1));
            assert!(!current_task.is_interrupt_pending());
            current_task.write().set_temporary_signal_mask(SigSet::default());
            assert!(current_task.is_interrupt_pending());
            current_task.write().restore_signal_mask();
            assert!(!current_task.is_interrupt_pending());
            assert!(current_task.write().take_signal_with_mask(SigSet::default()).is_some());
            current_task.write().set_signal_mask(SigSet::default());
            run_while_task_write_locked(&current_task.task, || {
                assert!(!current_task.is_interrupt_pending());
            });

            // Task and thread-group stops trigger `is_interrupt_pending` on the fast path.
            current_task.write().set_stopped(StopState::GroupStopping, None, None, None);
            run_while_task_write_locked(&current_task.task, || {
                assert!(current_task.is_interrupt_pending());
            });
            current_task.write().set_stopped(StopState::Awake, None, None, None);
            run_while_task_write_locked(&current_task.task, || {
                assert!(!current_task.is_interrupt_pending());
            });
            current_task.thread_group().set_stopped(StopState::GroupStopping, None);
            run_while_task_write_locked(&current_task.task, || {
                assert!(current_task.is_interrupt_pending());
            });
            current_task.thread_group().set_stopped(StopState::Awake, None);
            run_while_task_write_locked(&current_task.task, || {
                assert!(!current_task.is_interrupt_pending());
            });

            // Kernel signals are reported by `has_pending_kernel_signal`, not
            // `is_interrupt_pending`, so callers mapping `is_interrupt_pending` to raw `EINTR`
            // do not surface spurious errors during cgroup freeze.
            send_freeze_signal(&current_task.task).expect("send_freeze_signal should succeed");
            run_while_task_write_locked(&current_task.task, || {
                assert!(current_task.has_pending_kernel_signal());
                assert!(!current_task.is_interrupt_pending());
            });
            assert!(current_task.write().take_kernel_signal().is_some());
            run_while_task_write_locked(&current_task.task, || {
                assert!(!current_task.has_pending_kernel_signal());
                assert!(!current_task.is_interrupt_pending());
            });
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_is_any_signal_pending_skips_thread_group_lock_when_empty() {
        spawn_kernel_and_run(async move |current_task| {
            let tg = current_task.thread_group();
            run_while_locked(
                || tg.pending_signals.lock(),
                || {
                    assert!(!current_task.read().is_any_signal_pending());
                },
            );
        })
        .await;
    }

    #[cfg(debug_assertions)]
    #[::fuchsia::test]
    #[should_panic(expected = "Self-deadlock detected")]
    async fn test_is_interrupt_pending_asserts_lock_order_on_fast_path() {
        let kernel = spawn_kernel_and_run(async |current_task| current_task.kernel().clone()).await;
        let system_task = kernel.kthreads.system_task();
        let _guard = system_task.read();
        let _ = system_task.is_interrupt_pending();
    }

    #[cfg(debug_assertions)]
    #[::fuchsia::test]
    #[should_panic(expected = "Invalid lock ordering")]
    async fn test_is_any_signal_pending_asserts_lock_order_on_fast_path() {
        let kernel = spawn_kernel_and_run(async |current_task| current_task.kernel().clone()).await;
        let system_task = kernel.kthreads.system_task();
        // Queue a deliverable task signal so `is_any_signal_pending()` short-circuits before
        // calling `ThreadGroup::is_any_signal_allowed_by_mask()`.
        system_task.write().enqueue_signal(SignalInfo::kernel(SIGUSR1));
        let later_lock = LockDepMutex::<(), starnix_sync::IntervalTimerState>::new(());
        let state = system_task.read();
        let _guard = later_lock.lock();
        let _ = state.is_any_signal_pending();
    }

    #[cfg(debug_assertions)]
    #[::fuchsia::test]
    #[should_panic(expected = "Invalid lock ordering")]
    async fn test_thread_group_is_any_signal_allowed_by_mask_asserts_lock_order_on_fast_path() {
        let kernel = spawn_kernel_and_run(async |current_task| current_task.kernel().clone()).await;
        let system_task = kernel.kthreads.system_task();
        let later_lock = LockDepMutex::<(), starnix_sync::IntervalTimerState>::new(());
        let _guard = later_lock.lock();
        let _ = system_task.thread_group().is_any_signal_allowed_by_mask(SigSet::default());
    }

    #[::fuchsia::test]
    async fn test_get_timerslack_saturates_to_i64_max() {
        spawn_kernel_and_run(async move |current_task| {
            let mut state = current_task.write();
            let default_slack = state.default_timerslack_ns;

            state.timerslack_ns = 0;
            assert_eq!(
                state.get_timerslack::<zx::MonotonicTimeline>(),
                zx::MonotonicDuration::ZERO
            );
            assert_eq!(state.get_timerslack::<zx::BootTimeline>(), zx::BootDuration::ZERO);

            for (raw_ns, expected_ns) in [
                (123_456u64, 123_456i64),
                (i64::MAX as u64, i64::MAX),
                (1u64 << 63, i64::MAX),
                (u64::MAX, i64::MAX),
            ] {
                state.set_timerslack_ns(raw_ns);
                assert_eq!(state.timerslack_ns, raw_ns);
                assert_eq!(
                    state.get_timerslack::<zx::MonotonicTimeline>(),
                    zx::MonotonicDuration::from_nanos(expected_ns),
                );
                assert_eq!(
                    state.get_timerslack::<zx::BootTimeline>(),
                    zx::BootDuration::from_nanos(expected_ns),
                );
            }

            state.set_timerslack_ns(0);
            assert_eq!(state.timerslack_ns, default_slack);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_thaw_notifies_active_freeze_waiter() {
        spawn_kernel_and_run(async |current_task| {
            let waiter = Waiter::new();
            current_task.write().set_active_freeze_waiter(waiter.clone());
            assert!(current_task.read().is_frozen());
            current_task.write().clear_active_freeze_waiter();
            assert!(!current_task.read().is_frozen());

            // Thawing while the waiter is active before entering `waiter.freeze()` latches the
            // wake so `waiter.freeze()` returns immediately.
            current_task.write().set_active_freeze_waiter(waiter.clone());
            assert!(current_task.read().is_frozen());
            current_task.write().thaw();
            assert!(!current_task.read().is_frozen());

            waiter.freeze(current_task);
            assert!(!current_task.read().is_frozen());
        })
        .await;
    }
}
