// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::device::terminal::{ControllingSession, ControllingTerminal, Terminal};
use crate::mutable_state::{state_accessor, state_implementation};
use crate::ptrace::{
    AtomicStopState, PtraceAllowedPtracers, PtraceEvent, PtraceOptions, StopState, ZombiePtracees,
};
use crate::security;
use crate::signals::{
    DeliveryAction, IntoSignalInfoOptions, QueuedSignals, SignalActions, SignalDetail, SignalInfo,
    UncheckedSignalInfo, WaitingOptions, action_for_signal,
};
use crate::task::memory_attribution::MemoryAttributionLifecycleEvent;
use crate::task::{
    CurrentTask, ExitStatus, Kernel, Pid, PidEntry, PidTableGuard, Task, TaskFlags,
    TaskMutableState, TaskPersistentInfo, TaskWriteGuard, TypedWaitQueue, WaitResult, Waiter,
    ZombieProcess, ZombieState,
};
use crate::time::{IntervalTimerHandle, TimerTable};
use crate::vfs::rw_queue::RwQueue;
use fuchsia_rcu::subtle::RcuPtr;
use fuchsia_rcu::{RcuBox, RcuDroppable, RcuDroppableArc, RcuReadGuard, RcuReadScope};
use fuchsia_rcu_collections::rcu_intrusive_list::{Link, RcuListAdapter, rcu_list_adapter};
use macro_rules_attribute::apply;
use starnix_lifecycle::{AtomicCounter, DropNotifier};
use starnix_logging::{SyscallLogFilter, log_debug, log_info, log_warn, track_stub};
use starnix_sync::{
    LockDepMutex, LockDepRwLock, LockGuarded, TaskCredsLock, TaskExecUpdateLock, ThreadGroupLimits,
    ThreadGroupMutableStateLock, ThreadGroupPendingSignalsLock, allow_subclass, assert_lock_level,
};
use starnix_task_command::TaskCommand;
use starnix_types::ownership::{OwnedRef, Releasable};
use starnix_types::stats::TaskTimeStats;
use starnix_types::time::{itimerspec_from_itimerval, timeval_from_duration};
use starnix_uapi::auth::{CAP_SYS_ADMIN, CAP_SYS_RESOURCE};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::{Errno, ErrnoResultExt};
use starnix_uapi::resource_limits::{Resource, ResourceLimits};
use starnix_uapi::signals::{
    SIGCHLD, SIGCONT, SIGHUP, SIGKILL, SIGSTOP, SIGTERM, SIGTSTP, SIGTTIN, SIGTTOU, SigSet, Signal,
    UncheckedSignal,
};
use starnix_uapi::{
    ITIMER_PROF, ITIMER_REAL, ITIMER_VIRTUAL, SA_NOCLDWAIT, SI_USER, SIG_IGN, errno, error,
    itimerval, pid_t, rlimit, tid_t,
};
use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use zx::{Koid, Status};

const INIT_PID: pid_t = 1;

#[derive(Debug)]
pub struct ZirconProcess {
    process: zx::Process,
    koid: Result<Koid, Status>,
}

impl ZirconProcess {
    pub fn new(process: zx::Process) -> Self {
        let koid = process.koid();
        Self { process, koid }
    }

    pub fn koid(&self) -> Result<Koid, Status> {
        self.koid
    }
}

impl std::ops::Deref for ZirconProcess {
    type Target = zx::Process;
    fn deref(&self) -> &Self::Target {
        &self.process
    }
}

/// Values used for waiting on the [ThreadGroup] lifecycle wait queue.
#[repr(u64)]
pub enum ThreadGroupLifecycleWaitValue {
    /// Wait for updates to the WaitResults of tasks in the group.
    ChildStatus,
    /// Wait for updates to `stopped`.
    Stopped,
}

impl Into<u64> for ThreadGroupLifecycleWaitValue {
    fn into(self) -> u64 {
        self as u64
    }
}

/// Child process that have exited, but the zombie ptrace needs to be consumed
/// before they can be waited for.
#[derive(Clone, Debug)]
pub struct DeferredZombiePTracer {
    /// Original tracer
    pub tracer_pid: Pid,
    /// Tracee tid
    pub tracee_tid: Pid,
    /// Tracee thread group
    pub tracee_pid: Pid,
    /// Tracee thread group, used to resolve the tracee's current process group.
    pub tracee_thread_group: Weak<ThreadGroup>,
}

impl DeferredZombiePTracer {
    fn new(tracer: &ThreadGroup, tracee: &Task) -> Self {
        Self {
            tracer_pid: tracer.leader.clone(),
            tracee_tid: tracee.tid.clone(),
            tracee_pid: tracee.pid.clone(),
            tracee_thread_group: Arc::downgrade(tracee.thread_group()),
        }
    }

    /// Returns the tracee's current process group ID, if its thread group is still alive.
    fn tracee_pgid(&self) -> Option<Pid> {
        self.tracee_thread_group.upgrade().map(|thread_group| thread_group.pgid())
    }
}

/// The mutable state of the ThreadGroup.
pub struct ThreadGroupMutableState {
    /// The parent thread group.
    ///
    /// The value needs to be writable so that it can be re-parent to the correct subreaper if the
    /// parent ends before the child.
    pub parent: Option<ThreadGroupParent>,

    /// The signal this process generates on exit.
    pub exit_signal: Option<Signal>,

    /// Parent death [`Signal`] of this process, set by `prctl(PR_SET_PDEATHSIG)`.
    ///
    /// Cleared on `fork(2)`, upon changes to effective or filesystem UID/GID, and
    /// during `execve(2)` if the executed file is set-user-ID, set-group-ID, or
    /// has associated capabilities.
    parent_death_signal: Option<Signal>,

    /// The tasks in the thread group.
    ///
    /// The references to Task is weak to prevent cycles as Task have a Arc reference to their
    /// thread group.
    /// It is still expected that these weak references are always valid, as tasks must unregister
    /// themselves before they are deleted.
    tasks: HashSet<TaskPersistentInfo>,

    /// The children of this thread group.
    ///
    /// Holds `Pid` references to prevent cycles. Child thread groups must unregister
    /// themselves before they are deleted.
    pub children: HashSet<Pid>,

    /// Child tasks that have exited, but not yet been waited for.
    pub zombie_children: Vec<OwnedRef<ZombieProcess>>,

    /// ptracees of this process that have exited, but not yet been waited for.
    pub zombie_ptracees: ZombiePtracees,

    /// Child processes that have exited, but the zombie ptrace needs to be consumed
    /// before they can be waited for.
    pub deferred_zombie_ptracers: Vec<DeferredZombiePTracer>,

    /// Unified [WaitQueue] for all waited ThreadGroup events.
    pub lifecycle_waiters: TypedWaitQueue<ThreadGroupLifecycleWaitValue>,

    /// Whether this thread group will inherit from children of dying processes in its descendant
    /// tree.
    pub is_child_subreaper: bool,

    /// The session leader PID.
    pub session: Pid,

    /// The controlling terminal of the thread group.
    pub controlling_terminal: Option<ControllingTerminal>,

    /// Preserved controlling terminal device ID for an unreaped non-leader zombie whose
    /// `controlling_terminal` reference was released on exit so `/proc/<pid>/stat` still reports
    /// `tty_nr`.
    zombie_controlling_terminal_device: Option<DeviceId>,

    pub did_exec: bool,

    /// A signal that indicates whether the process is going to become waitable
    /// via waitid and waitpid for either WSTOPPED or WCONTINUED, depending on
    /// the value of `stopped`. If not None, contains the SignalInfo to return.
    pub last_signal: Option<SignalInfo>,

    /// Time statistics accumulated from the children.
    pub children_time_stats: TaskTimeStats,

    /// Thread groups allowed to trace tasks in this this thread group.
    pub allowed_ptracers: PtraceAllowedPtracers,

    /// Channel to message when this thread group exits.
    exit_notifier: Option<futures::channel::oneshot::Sender<()>>,

    /// Notifier for name changes.
    pub notifier: Option<std::sync::mpsc::Sender<MemoryAttributionLifecycleEvent>>,

    /// Process-wide OOM score adjustment (`-1000..=1000`), exposed via
    /// `/proc/<pid>/{oom_score_adj,oom_adj}` and inherited across `fork`/`clone`.
    pub oom_score_adj: i16,

    /// Minimum OOM score adjustment floor last set by a `CAP_SYS_RESOURCE`-capable writer
    /// (`-1000..=1000`), inherited across `fork`/`clone`. Unprivileged writers to
    /// `/proc/<pid>/oom_score_adj` may adjust down to this floor.
    pub oom_score_adj_min: i16,
}

/// Wrapper around a [`ThreadGroup`]'s process group [`PidEntry`] that allows lock-free RCU
/// reads while requiring both the [`PidTable`](crate::task::PidTable) and [`ThreadGroup`] mutable
/// state locks to be held when updating.
#[derive(Debug)]
struct ProcessGroup(RcuDroppableArc<PidEntry>);

impl ProcessGroup {
    fn new(process_group: Pid) -> Self {
        Self(RcuDroppableArc::new(process_group))
    }

    fn get(&self) -> Pid {
        self.0.to_arc()
    }

    fn update(&self, new_pgid: Pid, pids: &PidTableGuard<'_>, state: &ThreadGroupWriteGuard<'_>) {
        debug_assert!(
            std::ptr::eq(self, &state.base.process_group),
            "ThreadGroupWriteGuard must belong to the ThreadGroup whose process_group is being updated"
        );
        debug_assert!(
            std::ptr::eq(&**pids, &state.base.kernel.pids),
            "PidTableGuard must belong to the Kernel of the ThreadGroup being updated"
        );
        self.0.update(new_pgid);
    }
}

/// A collection of `Task` objects that roughly correspond to a "process".
///
/// Userspace programmers often think about "threads" and "process", but those concepts have no
/// clear analogs inside the kernel because tasks are typically created using `clone(2)`, which
/// takes a complex set of flags that describes how much state is shared between the original task
/// and the new task.
///
/// If a new task is created with the `CLONE_THREAD` flag, the new task will be placed in the same
/// `ThreadGroup` as the original task. Userspace typically uses this flag in conjunction with the
/// `CLONE_FILES`, `CLONE_VM`, and `CLONE_FS`, which corresponds to the userspace notion of a
/// "thread". For example, that's how `pthread_create` behaves. In that sense, a `ThreadGroup`
/// normally corresponds to the set of "threads" in a "process". However, this pattern is purely a
/// userspace convention, and nothing stops userspace from using `CLONE_THREAD` without
/// `CLONE_FILES`, for example.
///
/// In Starnix, a `ThreadGroup` corresponds to a Zircon process, which means we do not support the
/// `CLONE_THREAD` flag without the `CLONE_VM` flag. If we run into problems with this limitation,
/// we might need to revise this correspondence.
///
/// Each `Task` in a `ThreadGroup` has the same thread group ID (`tgid`). The task with the same
/// `pid` as the `tgid` is called the thread group leader.
///
/// Thread groups are destroyed when the last task in the group exits.
pub struct ThreadGroup {
    /// Weak reference to the `OwnedRef` of this `ThreadGroup`. This allows to retrieve the
    /// `TempRef` from a raw `ThreadGroup`.
    pub weak_self: Weak<ThreadGroup>,

    /// The kernel to which this thread group belongs.
    pub kernel: Arc<Kernel>,

    /// A handle to the underlying Zircon process object.
    ///
    /// Currently, we have a 1-to-1 mapping between thread groups and zx::process
    /// objects. This approach might break down if/when we implement CLONE_VM
    /// without CLONE_THREAD because that creates a situation where two thread
    /// groups share an address space. To implement that situation, we might
    /// need to break the 1-to-1 mapping between thread groups and zx::process
    /// or teach zx::process to share address spaces.
    pub process: ZirconProcess,

    /// A handle to the restricted address space for the Zircon process object.
    pub root_vmar: zx::Vmar,

    /// The lead task of this thread group.
    ///
    /// The lead task is typically the initial thread created in the thread group.
    pub leader: Pid,

    /// The process group used for job control and signal delivery.
    ///
    /// # Thread Safety
    ///
    /// Must only be modified while holding the `PidTable` and `mutable_state` locks.
    process_group: ProcessGroup,

    /// Current node in `PidEntry::pgid_thread_groups`. Protected by `PidTableLock`.
    pub(super) pgrp_node: RcuPtr<ThreadGroupLinkNode>,

    /// Current node in `PidEntry::sid_thread_groups`. Protected by `PidTableLock`.
    pub(super) session_node: RcuPtr<ThreadGroupLinkNode>,

    /// Signal actions registered for this process.
    ///
    /// Reads are lock-free via RCU; replacement on `execve(2)` is serialized under `mutable_state`.
    signal_actions: LockGuarded<RcuDroppableArc<SignalActions>, ThreadGroupMutableState>,

    /// The timers for this thread group (from timer_create(), etc.).
    pub timers: TimerTable,

    /// A mechanism to be notified when this `ThreadGroup` is destroyed.
    pub drop_notifier: DropNotifier,

    /// The lifecycle state of the thread group, which determines whether the thread group is
    /// running or exited.
    ///
    /// # Thread Safety
    ///
    /// Lock-free access to `lifecycle_state` (without holding the `mutable_state` lock) must be
    /// treated as a snapshot of the current state, as the thread group may exit (or transition to
    /// a further exit state) immediately after `lifecycle_state` is observed to be in a particular
    /// state.
    lifecycle_state: LockGuarded<RcuBox<ThreadGroupLifecycleState>, ThreadGroupMutableState>,

    /// Whether the process is currently stopped.
    stop_state: LockGuarded<AtomicStopState, ThreadGroupMutableState>,

    /// The mutable state of the ThreadGroup.
    mutable_state: LockDepRwLock<ThreadGroupMutableState, ThreadGroupMutableStateLock>,

    /// The resource limits for this thread group.  This is outside mutable_state
    /// to avoid deadlocks where the thread_group lock is held when acquiring
    /// the task lock, and vice versa.
    pub limits: LockDepMutex<ResourceLimits, ThreadGroupLimits>,

    /// The next unique identifier for a seccomp filter.  These are required to be
    /// able to distinguish identical seccomp filters, which are treated differently
    /// for the purposes of SECCOMP_FILTER_FLAG_TSYNC.  Inherited across clone because
    /// seccomp filters are also inherited across clone.
    pub next_seccomp_filter_id: AtomicCounter<u64>,

    /// Serializes credential transitions that depend on whether the process is ptraced (such as
    /// `execve`) against `ptrace_attach`.
    pub(in crate::task) creds_lock: RwQueue<TaskCredsLock>,

    /// Serializes `execve(2)` replacing the memory manager and committing new credentials against
    /// readers that need a consistent view of a task's credentials and exec-replaced state (`mm`,
    /// `files`, `fs`, `signal_actions`, `robust_list_head`).
    ///
    /// Ordered below `TaskCredsLock` and recursive filesystem locks so `FsNodeOps::create_file_ops`
    /// (including `overlayfs` copy-up) can call [`CurrentTask::mm_access`] or
    /// [`Task::exec_snapshot`] without lock-order inversions or `execve(2)` re-entrancy hazards.
    ///
    /// `execve(2)` holds this lock for writing only across the window in which the new memory
    /// manager is published and the new credentials are committed. Signal-action and
    /// file-descriptor table updates before that window (`reset_signal_actions_for_exec`,
    /// `unshare_files`, close-on-exec, and LSM revocation) replace shared `SignalActions` /
    /// `FdTable` `Arc`s and only reset caught handlers or close / remap-to-null descriptors from
    /// the old image rather than exposing state from the new program; state created by the new
    /// program can only appear after the new credentials are committed. Readers should use
    /// [`Task::exec_snapshot`] or [`Task::exec_snapshot_with`].
    pub(in crate::task) exec_update_lock: LockDepRwLock<(), TaskExecUpdateLock>,

    /// The signals that are currently pending for this thread group.
    pub pending_signals: LockDepMutex<QueuedSignals, ThreadGroupPendingSignalsLock>,

    /// Whether or not there are any pending signals available for tasks in this thread group.
    /// Used to avoid having to acquire the signal state lock in hot paths.
    pub has_pending_signals: LockGuarded<AtomicBool, QueuedSignals>,

    /// The monotonic time at which the thread group started.
    pub start_time: zx::MonotonicInstant,

    /// Whether to log syscalls at INFO level for this thread group.
    log_syscalls_as_info: LockGuarded<AtomicBool, Vec<SyscallLogFilter>>,

    /// Whether this process was created during shutdown, which only deferred shutdown processes
    /// may do. See `create_zircon_process()`.
    pub created_during_shutdown: AtomicBool,

    /// The number of tracees of the tasks in this thread group.
    ///
    /// `do_attach()` increments it before it releases the tracee's lock, and it is decremented
    /// after tracees are removed from a task's `ptracees`, so it is never less than the number of
    /// tracees that `get_ptracees_and()` can find. It lets `wait4()` and `waitid()` skip scanning
    /// the tasks of thread groups without tracees.
    ///
    /// It is not a `LockGuarded`, because no single lock serializes its updates: each task's
    /// `ptracees` lock only guards that task's tracees.
    num_ptracees: AtomicUsize,
}

impl fmt::Debug for ThreadGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}({})",
            self.process.get_name().unwrap_or(zx::Name::new_lossy("<unknown>")),
            self.leader
        )
    }
}

impl ThreadGroup {
    pub fn to_owned(&self) -> Arc<Self> {
        self.weak_self.upgrade().expect("ThreadGroup is alive")
    }

    pub fn sync_syscall_log_level(&self) {
        let command = self.read().leader_command();
        let filters = self.kernel.syscall_log_filters.lock();
        let should_log = filters.iter().any(|f| f.matches(&command));
        let prev_should_log =
            self.log_syscalls_as_info.write(&filters).swap(should_log, Ordering::Relaxed);
        let change_str = match (should_log, prev_should_log) {
            (true, false) => Some("Enabled"),
            (false, true) => Some("Disabled"),
            _ => None,
        };
        if let Some(change_str) = change_str {
            log_info!(
                "{change_str} info syscall logs for thread group {} (command: {command})",
                self.leader
            );
        }
    }

    #[inline]
    pub fn syscall_log_level(&self) -> starnix_logging::Level {
        if self.log_syscalls_as_info.load(Ordering::Relaxed) {
            starnix_logging::Level::Info
        } else {
            starnix_logging::Level::Trace
        }
    }
}

impl PartialEq for ThreadGroup {
    fn eq(&self, other: &Self) -> bool {
        self.leader == other.leader
    }
}

/// Non-reusable list node linking a [`ThreadGroup`] into a process group or session list.
///
/// Allocated per list attachment (`attach_pgid` / `attach_sid`) and retired via `rcu_drop`
/// upon detachment so moving a process between process groups or sessions never clobbers
/// `link.next` for concurrent lock-free RCU readers.
#[derive(Debug, RcuDroppable)]
pub(super) struct ThreadGroupLinkNode {
    pub(super) thread_group: Weak<ThreadGroup>,
    pub(super) link: Link,
}

impl ThreadGroupLinkNode {
    pub(super) fn new(thread_group: Weak<ThreadGroup>) -> Self {
        Self { thread_group, link: Link::default() }
    }
}

/// RCU intrusive list adapter for [`ThreadGroupLinkNode`].
#[derive(Debug, RcuDroppable)]
pub(super) struct ThreadGroupLinkAdapter;

impl RcuListAdapter<ThreadGroupLinkNode> for ThreadGroupLinkAdapter {
    rcu_list_adapter!(ThreadGroupLinkNode, link);
}

impl Drop for ThreadGroup {
    fn drop(&mut self) {
        assert_eq!(*self.num_ptracees.get_mut(), 0);
        let state = self.mutable_state.get_mut();
        assert!(state.tasks.is_empty());
        assert!(state.children.is_empty());
        assert!(state.zombie_children.is_empty());
        assert!(state.zombie_ptracees.is_empty());
        #[cfg(any(test, debug_assertions))]
        {
            let scope = fuchsia_rcu::RcuReadScope::new();
            assert!(self.pgrp_node.read(&scope).is_null());
            assert!(self.session_node.read(&scope).is_null());
            assert!(
                state
                    .parent
                    .as_ref()
                    .and_then(|p| p
                        .thread_group
                        .upgrade()
                        .map(|p| !p.read().children.contains(&self.leader)))
                    .unwrap_or(true)
            );
        }
    }
}

/// Parent process reference for a [`ThreadGroup`], tracking both the parent
/// [`ThreadGroup`] and, prior to reparenting, the specific [`Task`] within that
/// parent that created the child process.
///
/// Intentionally not `Clone` and has no standalone `upgrade()` method: callers
/// upgrade it through [`ThreadGroupMutableState::parent()`] (or
/// [`ThreadGroup::parent()`]), which requires holding the child's
/// [`ThreadGroup`] lock so the parent can't concurrently reparent the child
/// and drop before the weak reference is upgraded.
pub struct ThreadGroupParent {
    /// Weak reference to the current parent [`ThreadGroup`].
    thread_group: Weak<ThreadGroup>,

    /// Specific [`Task`] within the original parent [`ThreadGroup`] that created this child
    /// process, or `None` once the child has been reparented to an ancestor reaper.
    ///
    /// Used by `PR_SET_PDEATHSIG` and `PTRACE_TRACEME`.
    creator_task: Option<Weak<Task>>,
}

impl ThreadGroupParent {
    /// Creates a [`ThreadGroupParent`] referencing `thread_group`, defaulting `creator_task`
    /// to the leader [`Task`] of `thread_group`.
    pub fn new(thread_group: Weak<ThreadGroup>) -> Self {
        let upgraded = thread_group.upgrade();
        debug_assert!(upgraded.is_some());
        let creator_task =
            upgraded.and_then(|tg| tg.leader.get_task().ok()).map(|t| t.weak_self.clone());
        Self { thread_group, creator_task }
    }

    /// Creates a [`ThreadGroupParent`] for a child reparented to `thread_group` after its
    /// previous parent process terminated.
    ///
    /// Sets `creator_task` to `None` so that subsequent `PR_SET_PDEATHSIG` delivery is triggered
    /// only if `thread_group` is a subreaper and only when `thread_group` itself terminates as a
    /// process (rather than when individual threads within the reaper exit), and `PTRACE_TRACEME`
    /// attaches to the reaper's leader rather than a specific creator thread.
    pub(super) fn from_reaper(thread_group: Weak<ThreadGroup>) -> Self {
        debug_assert!(thread_group.upgrade().is_some());
        Self { thread_group, creator_task: None }
    }

    /// Returns the specific [`Task`] in the original parent [`ThreadGroup`] that created this
    /// process, or `None` if this process has been reparented.
    ///
    /// Used by `PR_SET_PDEATHSIG` and `PTRACE_TRACEME`.
    fn creator_task(&self) -> Option<&Weak<Task>> {
        self.creator_task.as_ref()
    }
}

/// A selector that can match a process. Works as a representation of the pid argument to syscalls
/// like wait and kill.
#[derive(Debug, Clone)]
pub enum ProcessSelector {
    /// Matches any process at all.
    Any,
    /// Matches only the process with the specified pid
    Pid(Pid),
    /// Matches all the processes in the given process group
    Pgid(Pid),
}

impl ProcessSelector {
    pub fn match_tid(&self, tid: &Pid) -> bool {
        match self {
            ProcessSelector::Pid(pid) => {
                if pid == tid {
                    true
                } else if let Ok(task_ref) = tid.get_task() {
                    &task_ref.pid == pid
                } else {
                    false
                }
            }
            ProcessSelector::Any => true,
            ProcessSelector::Pgid(pgid) => {
                if let Ok(task_ref) = tid.get_task() {
                    &task_ref.thread_group().pgid() == pgid
                } else {
                    false
                }
            }
        }
    }
}

/// Container for lifecycle-dependent [`ThreadGroup`] state.
///
/// The following state transitions are valid:
/// - `Running` -> `Exiting` upon exit initiation
/// - `Exiting` -> `Exited` upon exit notification and completion
#[derive(Clone, Debug, PartialEq, Eq, RcuDroppable)]
pub enum ThreadGroupLifecycleState {
    Running,
    Exiting(ExitStatus),
    Exited(ZombieState),
}

impl ThreadGroup {
    /// Creates an unpublished ThreadGroup for a regular userspace process, inheriting initial
    /// limits and process group/session defaults from `parent`.
    ///
    /// This does not link the new thread group into `parent`'s children set; callers creating a
    /// child process must link the parent and children set.
    pub fn new(
        kernel: Arc<Kernel>,
        process: zx::Process,
        root_vmar: zx::Vmar,
        parent: Option<&ThreadGroupReadGuard<'_>>,
        leader: Pid,
        exit_signal: Option<Signal>,
        signal_actions: Arc<SignalActions>,
    ) -> Arc<ThreadGroup> {
        debug_assert!(!process.is_invalid());
        debug_assert!(!root_vmar.is_invalid());
        Self::new_internal(
            kernel,
            process,
            root_vmar,
            parent.map(|p| (&*p.base, &**p)),
            leader,
            exit_signal,
            signal_actions,
        )
    }

    /// Creates a ThreadGroup for a kernel system task (e.g., kthreadd).
    pub fn for_system(kernel: Arc<Kernel>, leader: Pid) -> Arc<ThreadGroup> {
        Self::new_internal(
            kernel,
            zx::Process::invalid(),
            zx::Vmar::invalid(),
            None,
            leader,
            Some(SIGCHLD),
            SignalActions::default(),
        )
    }

    /// Creates a ThreadGroup suitable for use in tests.
    ///
    /// This function performs the minimal setup necessary to produce a valid `ThreadGroup`
    /// instance. It uses an invalid handle for the root VMAR, links to `parent`, and uses
    /// default signal actions with `SIGCHLD` as the exit signal.
    ///
    /// This should only be used in tests where a full process environment is not required.
    pub fn for_test(
        kernel: Arc<Kernel>,
        process: zx::Process,
        mut parent: ThreadGroupWriteGuard<'_>,
        leader: Pid,
    ) -> Arc<ThreadGroup> {
        let thread_group = Self::new_internal(
            kernel,
            process,
            zx::Vmar::invalid(),
            Some((&*parent.base, &*parent)),
            leader,
            Some(SIGCHLD),
            SignalActions::default(),
        );
        {
            // Locking parent then child follows top-down traversal of the thread group tree, which
            // cannot form cycles.
            let _token = allow_subclass();
            thread_group.write().parent =
                Some(ThreadGroupParent::new(parent.base.weak_self.clone()));
        }
        parent.children.insert(thread_group.leader.clone());
        thread_group
    }

    fn new_internal(
        kernel: Arc<Kernel>,
        process: zx::Process,
        root_vmar: zx::Vmar,
        parent: Option<(&ThreadGroup, &ThreadGroupMutableState)>,
        leader: Pid,
        exit_signal: Option<Signal>,
        signal_actions: Arc<SignalActions>,
    ) -> Arc<ThreadGroup> {
        Arc::new_cyclic(|weak_self| {
            let process = ZirconProcess::new(process);
            let process_group = parent.map(|(tg, _)| tg.pgid()).unwrap_or_else(|| leader.clone());
            let session =
                parent.map(|(_, state)| state.session.clone()).unwrap_or_else(|| leader.clone());
            ThreadGroup {
                weak_self: weak_self.clone(),
                kernel,
                process,
                root_vmar,
                leader,
                process_group: ProcessGroup::new(process_group),
                pgrp_node: RcuPtr::null(),
                session_node: RcuPtr::null(),
                signal_actions: LockGuarded::new(RcuDroppableArc::new(signal_actions)),
                timers: Default::default(),
                drop_notifier: Default::default(),
                // A child process created via fork(2) inherits its parent's
                // resource limits.  Resource limits are preserved across execve(2).
                // Root tasks without a parent (such as `init` and `kthreadd`) start
                // with the system default resource limits, with `RLIMIT_NPROC` and
                // `RLIMIT_SIGPENDING` scaled from the system's total physical memory.
                limits: LockDepMutex::new(
                    parent.map(|(tg, _)| tg.limits.lock().clone()).unwrap_or_else(|| {
                        ResourceLimits::from_total_ram(zx::system_get_physmem())
                    }),
                ),
                next_seccomp_filter_id: Default::default(),
                creds_lock: Default::default(),
                exec_update_lock: Default::default(),
                lifecycle_state: LockGuarded::new(RcuBox::new(ThreadGroupLifecycleState::Running)),
                stop_state: LockGuarded::new(AtomicStopState::new(StopState::Awake)),
                pending_signals: Default::default(),
                has_pending_signals: Default::default(),
                start_time: zx::MonotonicInstant::get(),
                mutable_state: ThreadGroupMutableState {
                    parent: None,
                    exit_signal,
                    // From <https://man7.org/linux/man-pages/man2/PR_SET_PDEATHSIG.2const.html>:
                    //
                    //   The parent-death signal setting is cleared for the child of a
                    //   fork(2).
                    parent_death_signal: None,
                    tasks: HashSet::new(),
                    children: HashSet::new(),
                    zombie_children: vec![],
                    zombie_ptracees: ZombiePtracees::new(),
                    deferred_zombie_ptracers: vec![],
                    lifecycle_waiters: TypedWaitQueue::<ThreadGroupLifecycleWaitValue>::default(),
                    is_child_subreaper: false,
                    session,
                    controlling_terminal: None,
                    zombie_controlling_terminal_device: None,
                    did_exec: false,
                    last_signal: None,
                    children_time_stats: Default::default(),
                    allowed_ptracers: PtraceAllowedPtracers::None,
                    exit_notifier: None,
                    notifier: None,
                    oom_score_adj: parent.map(|(_, state)| state.oom_score_adj).unwrap_or(0),
                    oom_score_adj_min: parent
                        .map(|(_, state)| state.oom_score_adj_min)
                        .unwrap_or(0),
                }
                .into(),
                log_syscalls_as_info: LockGuarded::new(AtomicBool::new(false)),
                created_during_shutdown: AtomicBool::new(false),
                num_ptracees: AtomicUsize::new(0),
            }
        })
    }

    state_accessor!(ThreadGroup, mutable_state);

    /// Returns a short-lived RCU-guarded reference to this thread group's active
    /// [`SignalActions`] table.
    ///
    /// # Thread Safety
    ///
    /// The returned guard holds an RCU read lock and must not be held across blocking operations.
    pub fn signal_actions(&self) -> RcuReadGuard<SignalActions> {
        self.signal_actions.read()
    }

    /// Returns a cloned [`Arc<SignalActions>`] for callers that need shared ownership (such as
    /// `CLONE_SIGHAND`).
    pub fn clone_signal_actions(&self) -> Arc<SignalActions> {
        self.signal_actions.to_arc()
    }

    /// Replaces this thread group's signal actions with a fresh table reset for `execve(2)`,
    /// leaving any `CLONE_SIGHAND` peers unaffected.
    pub fn reset_signal_actions_for_exec(&self) {
        let state = self.write();
        let replacement = self.signal_actions.read().fork_for_exec();
        self.signal_actions.write(&state).update(replacement);
    }

    /// Returns a snapshot of the thread group's current [`ThreadGroupLifecycleState`].
    ///
    /// # Thread Safety
    ///
    /// Unless the `mutable_state` lock is held, the thread group may transition to a further
    /// lifecycle state immediately after this returns. The returned guard holds an RCU read lock,
    /// so it should not be held for long.
    pub fn lifecycle_state(&self) -> RcuReadGuard<ThreadGroupLifecycleState> {
        self.lifecycle_state.read()
    }

    /// Determine whether the thread group is running.
    ///
    /// # Thread Safety
    ///
    /// Unless the `mutable_state` lock is held, the thread group may begin exiting immediately
    /// after [`is_running()`] returns `true`. To check the running state consistently with other
    /// fields of [`ThreadGroupMutableState`], acquire the lock before calling this method.
    pub fn is_running(&self) -> bool {
        matches!(*self.lifecycle_state(), ThreadGroupLifecycleState::Running)
    }

    /// Determine whether the thread group has exited.
    ///
    /// # Thread Safety
    ///
    /// Unless the `mutable_state` lock is held, the thread group may finish exiting immediately
    /// after [`is_exited()`] returns `false`.
    pub fn is_exited(&self) -> bool {
        matches!(*self.lifecycle_state(), ThreadGroupLifecycleState::Exited(_))
    }

    /// Returns the zombie state of the thread group, if it has exited.
    pub fn zombie_state(&self) -> Option<ZombieState> {
        match &*self.lifecycle_state() {
            ThreadGroupLifecycleState::Exited(state) => Some(state.clone()),
            _ => None,
        }
    }

    /// Returns the exit status of the thread group, if it is exiting or has exited.
    ///
    /// # Thread Safety
    ///
    /// Unless the `mutable_state` lock is held, the thread group may begin exiting immediately
    /// after [`exit_status()`] returns `None`.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        match &*self.lifecycle_state() {
            ThreadGroupLifecycleState::Running => None,
            ThreadGroupLifecycleState::Exiting(exit_status) => Some(exit_status.clone()),
            ThreadGroupLifecycleState::Exited(state) => Some(state.exit_status.clone()),
        }
    }

    pub fn load_stopped(&self) -> StopState {
        self.stop_state.load(Ordering::Relaxed)
    }

    /// Returns `true` if this [`ThreadGroup`] is the `init` process (PID 1).
    fn is_init(&self) -> bool {
        // TODO(https://fxbug.dev/519607444): Support per-PID-namespace `init` tasks once
        // `CLONE_NEWPID` is implemented.
        self.leader.id == INIT_PID
    }

    /// Returns `true` if `signal_info` should be ignored because this [`ThreadGroup`] is `init`
    /// (PID 1).
    pub(crate) fn ignores_signal(&self, signal_info: &SignalInfo) -> bool {
        // From <https://man7.org/linux/man-pages/man2/kill.2.html>:
        //
        //   The only signals that can be sent to process ID 1, the init
        //   process, are those for which init has explicitly installed
        //   signal handlers.
        //
        // Because `SIGKILL` and `SIGSTOP` cannot have signal handlers
        // installed, `init` ignores them unless forced by the kernel.
        // TODO(https://fxbug.dev/573154732): Also ignore other unhandled
        // default-fatal / default-stop signals sent to `init` once unit tests
        // that run as PID 1 install handlers or use child tasks.
        signal_info.signal.is_unblockable() && self.is_init() && !signal_info.force
    }

    /// Causes the thread group to exit.
    ///
    /// Transitions the thread group to exiting, marks and interrupts sibling tasks to initiate
    /// teardown, and delivers any `PTRACE_EVENT_EXIT` stop for `current_task`. When `current_task`
    /// is `None`, this delegates to [`ThreadGroupWriteGuard::kill()`] so any remaining running
    /// tasks (such as a tracee blocked in `PTRACE_EVENT_EXIT`) are also woken and terminated while
    /// preserving an existing [`ExitStatus`].
    ///
    /// If this is being called from a task that is part of the current thread group, the caller
    /// should pass `current_task` (or call [`CurrentTask::kill_thread_group()`]).
    pub fn kill(&self, exit_status: ExitStatus, current_task: Option<&mut CurrentTask>) {
        let state = self.write();
        let Some(current_task) = current_task else {
            state.kill(exit_status);
            return;
        };
        debug_assert!(std::ptr::eq(Arc::as_ptr(current_task.thread_group()), self));
        if !self.is_running() {
            current_task.write().set_exiting(exit_status);
            return;
        }

        // Mark and wake all sibling tasks while holding the thread-group write lock so no
        // sibling thread can execute in userspace once the thread group transitions to `Exiting`.
        // Keep `current_task` unexited (`!TaskFlags::EXITED`) until after `ptrace_event` so it can
        // block in `PTRACE_EVENT_EXIT`.
        let current_tid = current_task.tid.clone();
        state.terminate_tasks(exit_status.clone(), Some(&current_tid));

        // From <https://man7.org/linux/man-pages/man2/ptrace.2.html>:
        //
        //   PTRACE_O_TRACEEXIT (since Linux 2.5.60)
        //     The tracee is stopped early during process exit, when registers
        //     are still available, allowing the tracer to see where the exit
        //     occurred, whereas the normal exit notification is done after the
        //     process is finished exiting. Even though context is available,
        //     the tracer cannot prevent the exit from happening at this point.
        //
        // Because the thread group is already `Exiting` and all sibling threads
        // have been marked `TaskFlags::EXITED` and interrupted, `process_mrelease(2)`
        // can safely release memory while `current_task` is stopped in
        // `PTRACE_EVENT_EXIT`.
        current_task
            .ptrace()
            .on_event(PtraceOptions::TRACEEXIT, exit_status.signal_info_status() as u64);
        let mut task_state = current_task.write();
        task_state.set_exiting(exit_status);
        task_state.force_wake_for_exit();
    }

    /// Marks `task` as exiting with `exit_status`, and if no running tasks remain in this
    /// thread group, transitions the thread group to [`ThreadGroupLifecycleState::Exiting`]
    /// under the same thread-group write lock.
    pub fn mark_task_exiting(&self, task: &Task, exit_status: ExitStatus) {
        debug_assert!(std::ptr::eq(Arc::as_ptr(task.thread_group()), self));
        let mut state = self.write();
        task.write().set_exiting(exit_status);
        state.set_exiting_if_no_running_tasks(task);
    }

    /// Links this newly created thread group to `parent` and adds it to `parent`'s children set.
    ///
    /// Takes `_pids` to serialize against concurrent exits so `parent` can't exit or reparent its
    /// children before we lock it.
    pub(super) fn attach_to_parent(
        &self,
        parent: &Arc<ThreadGroup>,
        creator_task: Option<Weak<Task>>,
        _pids: &PidTableGuard<'_>,
    ) {
        let mut parent_state = parent.write();
        debug_assert!(!parent.is_exited());
        // Locking parent then child follows top-down traversal of the thread group tree, which
        // cannot form cycles.
        let _token = allow_subclass();
        self.write().parent =
            Some(ThreadGroupParent { thread_group: Arc::downgrade(parent), creator_task });
        parent_state.children.insert(self.leader.clone());
    }

    pub fn add(&self, task: Arc<Task>) -> Result<(), Errno> {
        self.write().add_task(&task)
    }

    /// Remove the exiting `current_task` from this `ThreadGroup`.
    ///
    /// Taking `&mut CurrentTask` guarantees the task's `Arc<Task>` remains valid while removed and
    /// proves removal runs on the exiting task's own thread.
    pub fn remove(&self, mut pids: PidTableGuard<'_>, current_task: &mut CurrentTask) {
        current_task.task.set_ptrace_zombie(&mut pids);

        // Disconnect under the PID table lock so a waiting tracer observes the task either as an
        // attached tracee or as a queued zombie ptracee, never as neither.
        current_task.task.ptrace_disconnect();

        current_task.detach_ptracees(&mut pids);
        let task = &current_task.task;

        let mut state = self.write();

        if !state.tasks.remove(&task.persistent_info) {
            // The task has never been added. The only expected case is that this thread group
            // is not running.
            debug_assert!(!state.base.is_running());
            pids.remove_task(&task.tid);
            return;
        }

        if state.tasks.is_empty() {
            let pgid = self.pgid();
            let sid = Arc::clone(&state.session);
            pids.detach_pgid(&pgid, self);
            pids.detach_sid(&sid, self);

            let exit_status = state.set_exiting_empty(task);

            // Detach from any ptraced zombie tasks.
            let zombie_notifications = state.zombie_ptracees.detach_all(&mut pids);

            // Replace PID table entry with a zombie before clearing `task.tid` so that
            // lock-free RCU readers calling `PidEntry::get_process_task()` never observe
            // an empty `ThreadGroup` before `ProcessEntry::Zombie` is published.
            let zombie = ZombieProcess::new(
                task.clone(),
                state.as_ref(),
                exit_status,
                state.exit_signal.clone(),
            );
            pids.kill_process(&self.leader, Arc::downgrade(task));
            pids.remove_task(&task.tid);

            let is_session_leader = state.session == self.leader;
            let controlling_terminal = state.controlling_terminal.take();
            if !is_session_leader {
                state.zombie_controlling_terminal_device =
                    controlling_terminal.as_ref().map(|t| t.terminal.device());
            }

            // I have no idea if dropping the lock here is correct, and I don't want to think about
            // it. If problems do turn up with another thread observing an intermediate state of
            // this exit operation, the solution is to unify locks. It should be sensible and
            // possible for there to be a single lock that protects all (or nearly all) of the
            // data accessed by both exit and wait. In gvisor and linux this is the lock on the
            // equivalent of the PidTable. This is made more difficult by rust locks being
            // containers that only lock the data they contain, but see
            // https://docs.google.com/document/d/1YHrhBqNhU1WcrsYgGAu3JwwlVmFXPlwWHTJLAbwRebY/edit
            // for an idea.
            std::mem::drop(state);

            // Disassociate the session when the session leader exits; this cannot be called while
            // holding the ThreadGroup state lock.
            if is_session_leader {
                if let Some(controlling_terminal) = &controlling_terminal {
                    controlling_terminal.terminal.disassociate_controlling_session_if(Some(&sid));
                }
            }
            // Explicitly drop the controlling terminal here (for both leaders and non-leaders) so
            // any terminal devpts node is released before CurrentTask::exit() drains its delayed
            // releaser, while non-leader zombies keep the DeviceId for /proc/<pid>/stat.
            std::mem::drop(controlling_terminal);

            for notification in zombie_notifications {
                notification.deliver(&mut pids);
            }

            // Remove the process from the cgroup2 pid table after TG lock is dropped.
            // This function will hold the CgroupState lock which should be before the TG lock. See
            // more in lock_cgroup2_pid_table comments.
            self.kernel.cgroups.lock_cgroup2_pid_table().remove_process(&self.leader);

            // We will need the immediate parent and the reaper. Once we have them, we can make
            // sure to take the locks in the right order: parent before child.
            let parent = self.parent();
            let reaper = self.find_reaper(&pids);

            // From <https://man7.org/linux/man-pages/man2/PR_SET_PDEATHSIG.2const.html>:
            //
            //   The parent-death signal is sent upon subsequent termination of the
            //   parent thread and also upon termination of each subreaper process
            //   (see PR_SET_CHILD_SUBREAPER(2const)) to which the caller is
            //   subsequently reparented.  If the parent thread and all ancestor
            //   subreapers have already terminated by the time of the
            //   PR_SET_PDEATHSIG operation, then no parent-death signal is sent to
            //   the caller.
            //
            //   The parent-death signal is process-directed (see signal(7)) and, if
            //   the child installs a handler using the sigaction(2) SA_SIGINFO flag,
            //   the si_pid field of the siginfo_t argument of the handler contains
            //   the PID of the terminating parent process.
            let mut children = Vec::new();
            {
                // Reparent the children.
                if let Some(reaper) = reaper {
                    {
                        let mut reaper_state = reaper.write();
                        // We hold `pids` from `find_reaper()` through reparenting, which
                        // serializes against `ThreadGroup::remove()`, so `reaper` can't exit
                        // in between.
                        debug_assert!(!reaper.is_exited());
                        let reparented_zombies = {
                            // Locking the reaper (an ancestor) before `self` and its children
                            // follows strictly top-down traversal in the process tree, avoiding
                            // cycles.
                            let _token = allow_subclass();
                            let mut state = self.write();
                            for child_pid in std::mem::take(&mut state.children) {
                                if let Ok(child) = child_pid.get_thread_group() {
                                    let signal = {
                                        // Locking the reaper (an ancestor) before `self` and its
                                        // children follows strictly top-down traversal in the
                                        // process tree, avoiding cycles.
                                        let _token = allow_subclass();
                                        let mut child_state = child.write();

                                        let signal = child_state
                                            .parent_death_signal_for_exiting_task(
                                                task,
                                                state.is_child_subreaper,
                                            );
                                        child_state.exit_signal = Some(SIGCHLD);
                                        child_state.parent = Some(ThreadGroupParent::from_reaper(
                                            Arc::downgrade(&reaper),
                                        ));
                                        signal
                                    };
                                    reaper_state.children.insert(child_pid);
                                    children.push((child, signal));
                                }
                            }
                            for zombie in &state.zombie_children {
                                let mut task_state = zombie.task.write();
                                if task_state.ptrace.as_ref().is_some_and(|ptrace| {
                                    Weak::ptr_eq(&ptrace.core_state.thread_group, &self.weak_self)
                                }) {
                                    task_state.clear_ptrace();
                                }
                            }
                            let has_zombies = !state.zombie_children.is_empty();
                            reaper_state.zombie_children.append(&mut state.zombie_children);
                            has_zombies
                        };
                        if !children.is_empty() || reparented_zombies {
                            // Wake waiters on the reaper in case a reparented child is already
                            // waitable (a zombie, or a child whose stop/continue notification went
                            // to `self` right before reparenting).
                            reaper_state
                                .lifecycle_waiters
                                .notify_value(ThreadGroupLifecycleWaitValue::ChildStatus);
                        }
                    }
                    ZombiePtracees::reparent(self, &reaper, &mut pids);

                    for (child, _) in &children {
                        child.kill_orphaned_pgrp(&pids, Some(self), None);
                    }
                } else {
                    // Without a reaper, drop the zombies directly.
                    let mut state = self.write();
                    for child_pid in std::mem::take(&mut state.children) {
                        if let Ok(child) = child_pid.get_thread_group() {
                            let signal = {
                                // Locking `self` (the parent) before its children follows strictly
                                // top-down traversal in the process tree, avoiding cycles.
                                let _token = allow_subclass();
                                let mut child_state = child.write();
                                let signal = child_state.parent_death_signal_for_exiting_task(
                                    task,
                                    state.is_child_subreaper,
                                );
                                child_state.parent = None;
                                signal
                            };
                            children.push((child, signal));
                        }
                    }
                    for zombie in state.zombie_children.drain(..) {
                        zombie.release(&mut pids);
                    }
                }
            }

            self.send_parent_death_signals(
                task,
                children.into_iter().filter_map(|(child, signal)| Some((child, signal?))),
            );

            // Clear the `parent` reference now that children have been re-`parent`ed.
            self.write().parent = None;

            #[cfg(any(test, debug_assertions))]
            {
                let state = self.read();
                assert!(state.zombie_children.is_empty());
                assert!(state.zombie_ptracees.is_empty());
            }

            if let Some(ref parent) = parent {
                let tracer_tg = task
                    .read()
                    .ptrace
                    .as_ref()
                    .and_then(|ptrace| ptrace.core_state.thread_group.upgrade());

                let maybe_zombie = match tracer_tg {
                    Some(tracer_tg) => {
                        tracer_tg.maybe_notify_tracer(task, &mut pids, parent, zombie)
                    }
                    None => Some(zombie),
                };

                if let Some(zombie) = maybe_zombie {
                    parent.do_zombie_notifications(zombie, &mut pids);
                }
            } else {
                zombie.release(&mut pids);
            }

            // TODO: Set the error_code on the Zircon process object. Currently missing a way
            // to do this in Zircon. Might be easier in the new execution model.

            // Once the last zircon thread stops, the zircon process will also stop executing.

            self.kill_orphaned_pgrp(&pids, parent.as_deref(), Some(self));

            self.write().set_exited();
        } else {
            pids.remove_task(&task.tid);
            // From <https://man7.org/linux/man-pages/man2/PR_SET_PDEATHSIG.2const.html>:
            //
            //   The "parent" in this case is considered to be the thread that created
            //   this process.  In other words, the signal will be sent when that thread
            //   terminates (via, for example, pthread_exit(3)), rather than after all of
            //   the threads in the parent process terminate.
            let mut children_to_signal = Vec::new();
            for child in state.children() {
                // This allow_subclass is safe because we lock `self` (the parent) before
                // locking its children.
                let _token = allow_subclass();
                let child_state = child.read();
                if let Some(signal) = child_state.parent_death_signal_for_exiting_task(
                    task, /* parent_is_subreaper = */ false,
                ) {
                    children_to_signal.push((child.clone(), signal));
                }
            }
            std::mem::drop(state);
            self.send_parent_death_signals(task, children_to_signal);
        }
    }

    fn send_parent_death_signals(
        &self,
        task: &Arc<Task>,
        children_to_signal: impl IntoIterator<Item = (Arc<ThreadGroup>, Signal)>,
    ) {
        let uid = task.real_creds().uid;
        for (child, signal) in children_to_signal {
            // `PR_SET_PDEATHSIG(2const)` requires `si_pid` in `siginfo_t` to contain the PID
            // of the terminating parent process. In `sigaction(2)`, `si_pid` and `si_uid`
            // reside in the `_kill` union variant (`SignalDetail::Kill`), which is decoded
            // when `si_code` is `SI_USER` (0), matching the `si_code` observed on Linux.
            child.write().send_signal(SignalInfo::with_detail(
                signal,
                SI_USER as i32,
                SignalDetail::Kill { pid: self.leader.clone(), uid },
            ));
        }
    }

    /// Returns whether any task in this thread group has tracees.
    pub(crate) fn has_ptracees(&self) -> bool {
        self.num_ptracees.load(Ordering::Acquire) != 0
    }

    /// Counts a tracee that a task in this thread group is attaching.
    ///
    /// Call this while holding the tracee's lock, before the tracee can report a stop, so that
    /// `wait4()` and `waitid()` look for the tracee as soon as it can be waited for.
    pub(crate) fn add_ptracee(&self) {
        // `Relaxed` is enough: the caller releases the tracee's lock afterwards, which publishes
        // the count before the tracee can report a stop.
        self.num_ptracees.fetch_add(1, Ordering::Relaxed);
    }

    /// Stops counting a tracee that a task in this thread group removed from its `ptracees`.
    pub(crate) fn remove_ptracee(&self) {
        // `Release` pairs with the `Acquire` load in `has_ptracees()`, so that a waiter that sees
        // the lower count also sees, e.g., the zombie that an exiting tracee queued before it
        // removed itself.
        let previous = self.num_ptracees.fetch_sub(1, Ordering::Release);
        assert!(previous >= 1, "removed a tracee, but none were counted");
    }

    pub fn do_zombie_notifications(
        &self,
        zombie: OwnedRef<ZombieProcess>,
        pids: &mut PidTableGuard<'_>,
    ) {
        let mut state = self.write();

        state.children.remove(&zombie.task.pid);
        state.deferred_zombie_ptracers.retain(|dzp| dzp.tracee_pid != zombie.task.pid);

        // Notifications can arrive after this thread group has exited; reap the zombie anyway so
        // we don't leak it.
        if self.is_exited() {
            drop(state);
            zombie.release(pids);
            return;
        }

        let exit_signal = zombie.exit_signal;
        let mut signal_info = zombie.to_wait_result().as_signal_info();

        // From https://man7.org/linux/man-pages/man2/sigaction.2.html
        //
        // > SA_NOCLDWAIT (since Linux 2.6)
        // >
        // >     If signum is SIGCHLD, do not transform children into
        // >     zombies when they terminate.  See also waitpid(2).  This
        // >     flag is meaningful only when establishing a handler for
        // >     SIGCHLD, or when setting that signal's disposition to
        // >     SIG_DFL.
        let should_make_zombie = if exit_signal == Some(SIGCHLD) {
            let action = self.signal_actions().get(SIGCHLD);
            action.sa_handler != SIG_IGN && (action.sa_flags & SA_NOCLDWAIT as u64) == 0
        } else {
            true
        };
        if should_make_zombie {
            state.zombie_children.push(zombie);
        } else {
            state.reap_zombie(zombie, pids);
        }

        state.lifecycle_waiters.notify_value(ThreadGroupLifecycleWaitValue::ChildStatus);

        // Send signals
        if let Some(exit_signal) = exit_signal {
            signal_info.signal = exit_signal;
            state.send_signal(signal_info);
        }
    }

    /// Notifies the tracer if appropriate.  Returns Some(zombie) if caller
    /// needs to notify the parent, None otherwise.  The caller should probably
    /// invoke parent.do_zombie_notifications(zombie) on the result.
    fn maybe_notify_tracer(
        &self,
        tracee: &Task,
        pids: &mut PidTableGuard<'_>,
        parent: &ThreadGroup,
        zombie: OwnedRef<ZombieProcess>,
    ) -> Option<OwnedRef<ZombieProcess>> {
        let mut state = self.write();
        if state.zombie_ptracees.has_tracee(&tracee.tid) {
            if self == parent {
                // The tracer is the parent and will reap the canonical zombie instead. Discard the
                // duplicate ptrace zombie entry without clearing `ptrace`, since the parent still
                // traces the child until it reaps the canonical zombie.
                state.zombie_ptracees.discard(pids, &tracee.tid);
                return Some(zombie);
            } else {
                // The tracer is not the parent and the tracer has not consumed
                // the notification.
                if self.is_exited() {
                    // The tracer exited concurrently. Notify the parent.
                    return Some(zombie);
                }

                // THREAD SAFETY: Release the tracer state lock before acquiring the parent state
                // lock to respect parent => child lock ordering.
                drop(state);
                {
                    // Tell the parent to expect a notification later.
                    let mut parent_state = parent.write();
                    parent_state
                        .deferred_zombie_ptracers
                        .push(DeferredZombiePTracer::new(self, tracee));
                    parent_state.children.remove(&tracee.pid);
                }

                // Tell the tracer that there is a notification pending.
                // THREAD SAFETY: Checking for concurrent exit with is_exited(), releasing the
                // tracer state lock, then reacquiring the lock introduces a TOCTOU race. This
                // hazard is safe because exit synchronizes on the PidTable lock, which is held
                // continuously.
                let mut state = self.write();
                state.zombie_ptracees.set_parent_of(&tracee.tid, Some(zombie), parent);
                tracee.write().notify_ptracers();
                return None;
            }
        } else if self == parent {
            // The tracer is the parent and has already consumed the parent
            // notification.  No further action required.
            state.children.remove(&tracee.pid);
            zombie.release(pids);
            return None;
        }
        // The tracer is not the parent and has already consumed the parent
        // notification.  Notify the parent.
        Some(zombie)
    }

    /// Find the task which will adopt our children after we die.
    ///
    /// Takes `_pids` to serialize against concurrent exits so the returned reaper can't exit
    /// before the caller locks it.
    fn find_reaper(&self, _pids: &PidTableGuard<'_>) -> Option<Arc<ThreadGroup>> {
        let mut parent = self.parent()?;
        loop {
            let next_parent = {
                let parent_state = parent.read();
                if parent_state.is_child_subreaper { None } else { parent_state.parent() }
            };
            match next_parent {
                Some(next) => parent = next,
                None => return Some(parent),
            }
        }
    }

    pub fn setsid(&self) -> Result<(), Errno> {
        let mut pids = self.kernel.pids.lock();
        let pid = self.leader.clone();

        // Calling thread group must not already be a process group or session leader.
        let scope = RcuReadScope::new();
        if self.leader.is_process_group(&scope) || self.leader.is_session(&scope) {
            return error!(EPERM);
        }

        let self_arc = self.to_owned();
        let (old_process_group, check_old_pgrp, child_pgrps) = {
            let mut state = self.write();
            if !self.is_running() {
                return error!(ESRCH);
            }
            let old_process_group = self.pgid();
            if state.session == self.leader || old_process_group == self.leader {
                return error!(EPERM);
            }
            self.process_group.update(pid.clone(), &pids, &state);
            let old_session = std::mem::replace(&mut state.session, pid.clone());
            state.controlling_terminal = None;

            pids.detach_pgid(&old_process_group, self);
            pids.detach_sid(&old_session, self);
            pids.attach_pgid(&pid, &self_arc);
            pids.attach_sid(&pid, &self_arc);

            let parent_tg = state.parent();
            let mut child_pgrps = HashSet::new();
            for child in state.children() {
                let _token = allow_subclass();
                let child_state = child.read();
                let child_pgid = child.pgid();
                if child_state.session == old_session && child_pgid != old_process_group {
                    child_pgrps.insert(child_pgid);
                }
            }
            std::mem::drop(state);

            let check_old_pgrp = parent_tg.is_some_and(|parent_tg| {
                let parent_state = parent_tg.read();
                parent_state.session == old_session && parent_tg.pgid() != old_process_group
            });

            (old_process_group, check_old_pgrp, child_pgrps)
        };
        std::mem::drop(scope);

        // Evaluate the vacated process group and any child process groups in the old session
        // that may have lost their job-controlling parent.
        if check_old_pgrp {
            Self::check_orphaned_pgrp(&pids, &old_process_group, None);
        }
        for child_pgrp in child_pgrps {
            Self::check_orphaned_pgrp(&pids, &child_pgrp, None);
        }

        Ok(())
    }

    /// Returns the thread group's process group ID, which is the PID of the process group's leader.
    pub fn pgid(&self) -> Pid {
        self.process_group.get()
    }

    pub fn setpgid(
        &self,
        current_task: &CurrentTask,
        target: &Task,
        pgid: &Pid,
    ) -> Result<(), Errno> {
        let mut pids = self.kernel.pids.lock();

        let (old_process_group, check_old_pgrp, check_new_pgrp) = {
            let current_session = Arc::clone(&self.read().session);

            // The target process must be either the current process or a child of the current process.
            let target_thread_group = target.thread_group().write();
            if !target.thread_group().is_running() {
                return error!(ESRCH);
            }
            let parent_tg = target_thread_group.parent();
            let is_target_current_process_child =
                parent_tg.as_ref().is_some_and(|tg| tg.leader == self.leader);
            if target_thread_group.base.leader != self.leader && !is_target_current_process_child {
                return error!(ESRCH);
            }

            // If the target process is a child of the current task, it must not have executed an exec function.
            if is_target_current_process_child && target_thread_group.did_exec {
                return error!(EACCES);
            }

            // The target process must not be a session leader and must be in the same session as the current process.
            if target_thread_group.base.leader == target_thread_group.session
                || current_session != target_thread_group.session
            {
                return error!(EPERM);
            }

            let old_process_group = target.thread_group().pgid();
            if *pgid == old_process_group {
                return Ok(());
            }

            // If joining an existing process group, it must be non-empty and belong to the same session.
            if *pgid != target_thread_group.base.leader {
                let scope = RcuReadScope::new();
                if !pgid.is_process_group_in_session(&target_thread_group.session, &scope) {
                    return error!(EPERM);
                }
            }
            security::check_setpgid_access(current_task, target)?;

            target.thread_group().process_group.update(pgid.clone(), &pids, &target_thread_group);
            pids.detach_pgid(&old_process_group, target.thread_group());
            pids.attach_pgid(pgid, target.thread_group());

            let check_new_pgrp = target_thread_group.children().any(|child| child.pgid() == *pgid);
            std::mem::drop(target_thread_group);

            let check_old_pgrp = parent_tg.is_some_and(|parent_tg| {
                let parent_state = parent_tg.read();
                parent_state.session == current_session && parent_tg.pgid() != old_process_group
            });

            (old_process_group, check_old_pgrp, check_new_pgrp)
        };

        // Evaluate the vacated and destination process groups for orphanhood if the move
        // removed an external job-controlling parent link.
        if check_old_pgrp {
            Self::check_orphaned_pgrp(&pids, &old_process_group, None);
        }
        if check_new_pgrp {
            Self::check_orphaned_pgrp(&pids, pgid, None);
        }

        Ok(())
    }

    fn itimer_real(&self) -> IntervalTimerHandle {
        self.timers.itimer_real()
    }

    pub fn set_itimer(
        &self,
        current_task: &CurrentTask,
        which: u32,
        value: itimerval,
    ) -> Result<itimerval, Errno> {
        if which == ITIMER_PROF || which == ITIMER_VIRTUAL {
            // We don't support setting these timers.
            // The gvisor test suite clears ITIMER_PROF as part of its test setup logic, so we support
            // clearing these values.
            if value.it_value.tv_sec == 0 && value.it_value.tv_usec == 0 {
                return Ok(itimerval::default());
            }
            track_stub!(TODO("https://fxbug.dev/322874521"), "Unsupported itimer type", which);
            return error!(ENOTSUP);
        }

        if which != ITIMER_REAL {
            return error!(EINVAL);
        }
        let itimer_real = self.itimer_real();
        let prev_remaining = itimer_real.time_remaining();
        if value.it_value.tv_sec != 0 || value.it_value.tv_usec != 0 {
            itimer_real.arm(current_task, itimerspec_from_itimerval(value), false)?;
        } else {
            itimer_real.disarm(current_task)?;
        }
        Ok(itimerval {
            it_value: timeval_from_duration(prev_remaining.remainder),
            it_interval: timeval_from_duration(prev_remaining.interval),
        })
    }

    pub fn get_itimer(&self, which: u32) -> Result<itimerval, Errno> {
        if which == ITIMER_PROF || which == ITIMER_VIRTUAL {
            // We don't support setting these timers, so we can accurately report that these are not set.
            return Ok(itimerval::default());
        }
        if which != ITIMER_REAL {
            return error!(EINVAL);
        }
        let remaining = self.itimer_real().time_remaining();
        Ok(itimerval {
            it_value: timeval_from_duration(remaining.remainder),
            it_interval: timeval_from_duration(remaining.interval),
        })
    }

    /// Check whether the stop state is compatible with `new_stopped`. If it is not, return the
    /// current stop state; otherwise return `None`.
    fn check_stopped_state(&self, new_stopped: StopState) -> Option<StopState> {
        let stopped = self.load_stopped();
        if stopped.is_illegal_transition(new_stopped) {
            return Some(stopped);
        }

        None
    }

    /// Sets the stop status of the process. If `siginfo` is `None`, does not update the signal.
    ///
    /// Returns the latest stop state after any changes.
    pub fn set_stopped(&self, new_stopped: StopState, siginfo: Option<SignalInfo>) -> StopState {
        // Perform an early return check to see if we can avoid taking the lock.
        if let Some(stopped) = self.check_stopped_state(new_stopped) {
            return stopped;
        }

        self.write().set_stopped(new_stopped, siginfo)
    }

    /// Notifies this [`ThreadGroup`] that a child status transition occurred.
    ///
    /// Callers must not hold the child's [`ThreadGroup`] or [`Task`] locks.
    pub(crate) fn notify_child_status(&self) {
        self.write().lifecycle_waiters.notify_value(ThreadGroupLifecycleWaitValue::ChildStatus);
    }

    /// Returns the parent [`ThreadGroup`], if any.
    pub fn parent(&self) -> Option<Arc<ThreadGroup>> {
        self.read().parent()
    }

    /// Returns the controlling terminal of this thread group, if any.
    pub fn controlling_terminal(&self) -> Option<ControllingTerminal> {
        self.read().controlling_terminal.clone()
    }

    /// Ensures |session| is the controlling session inside of |controlling_session|.
    fn check_controlling_session(
        session: &Pid,
        controlling_session: &Option<ControllingSession>,
    ) -> Result<(), Errno> {
        if controlling_session.as_ref().is_some_and(|cs| Arc::ptr_eq(session, &cs.session)) {
            Ok(())
        } else {
            error!(ENOTTY)
        }
    }

    pub fn get_controlling_session_id(&self, terminal: &Terminal) -> Result<pid_t, Errno> {
        let state = self.read();
        let terminal_state = terminal.read();

        if terminal_state.is_main_closed() {
            return error!(EIO);
        }
        Self::check_controlling_session(&state.session, &terminal_state.controlling_session)?;
        if !state.controlling_terminal.as_ref().is_some_and(|ct| ct.matches(terminal)) {
            return error!(ENOTTY);
        }
        Ok(state.session.id)
    }

    pub fn get_foreground_process_group(&self, terminal: &Terminal) -> Result<pid_t, Errno> {
        let state = self.read();
        let terminal_state = terminal.read();

        if terminal_state.is_main_closed() {
            return error!(EIO);
        }
        // "When fd does not refer to the controlling terminal of the calling
        // process, -1 is returned" - tcgetpgrp(3)
        Self::check_controlling_session(&state.session, &terminal_state.controlling_session)?;
        if !state.controlling_terminal.as_ref().is_some_and(|ct| ct.matches(terminal)) {
            return error!(ENOTTY);
        }
        let controlling_session =
            terminal_state.controlling_session.as_ref().ok_or_else(|| errno!(ENOTTY))?;
        Ok(controlling_session.foreground_pgid())
    }

    pub fn set_foreground_process_group(
        &self,
        current_task: &CurrentTask,
        terminal: &Terminal,
        pgid: &Pid,
    ) -> Result<(), Errno> {
        let process_group;
        let send_ttou;
        {
            // Keep locks to ensure atomicity.
            let state = self.read();
            process_group = self.pgid();
            let mut terminal_state = terminal.write();
            Self::check_controlling_session(&state.session, &terminal_state.controlling_session)?;
            if !state.controlling_terminal.as_ref().is_some_and(|ct| ct.matches(terminal)) {
                return error!(ENOTTY);
            }

            // Verify session membership lock-free under RcuReadScope.
            {
                let scope = RcuReadScope::new();
                if !pgid.is_process_group_in_session(&state.session, &scope) {
                    return error!(EPERM);
                }
            }

            let controlling_session =
                terminal_state.controlling_session.as_mut().ok_or_else(|| errno!(ENOTTY))?;

            // If the calling process is a member of a background group and not ignoring SIGTTOU, a
            // SIGTTOU signal is sent to all members of this background process group.
            send_ttou = process_group.id != controlling_session.foreground_pgid()
                && !current_task.read().signal_mask().has_signal(SIGTTOU)
                && self.signal_actions().get(SIGTTOU).sa_handler != SIG_IGN;

            if !send_ttou {
                controlling_session.set_foreground_process_group(pgid.clone());
            }
        }

        // Locks must not be held when sending signals.
        if send_ttou {
            process_group.send_signals_to_pgid(&[SIGTTOU]);
            return error!(EINTR);
        }

        Ok(())
    }

    pub fn set_controlling_terminal(
        &self,
        current_task: &CurrentTask,
        terminal: &Terminal,
        steal: bool,
        is_readable: bool,
    ) -> Result<(), Errno> {
        let steal_from_session;
        let new_controlling_terminal = ControllingTerminal::new(terminal);
        {
            // Keep locks to ensure atomicity.
            let mut state = self.write();
            let mut terminal_state = terminal.write();

            if terminal_state.is_main_closed() {
                return error!(EIO);
            }

            // "The calling process must be a session leader and not have a
            // controlling terminal already." - tty_ioctl(4)
            if state.session != self.leader {
                return error!(EPERM);
            }

            if let Some(ref current_ct) = state.controlling_terminal {
                if current_ct.matches(terminal) {
                    return Ok(());
                } else {
                    return error!(EPERM);
                }
            }

            let session_pid = state.session.clone();
            let other_session_pid = terminal_state.controlling_session().cloned();
            let mut has_admin_capability_determined = false;
            let mut stolen_session = None;

            if let Some(other_sid) = other_session_pid {
                if other_sid != session_pid {
                    // "If this terminal is already the controlling terminal of a different
                    // session group, then the ioctl fails with EPERM, unless the caller
                    // has the CAP_SYS_ADMIN capability and arg equals 1, in which case the
                    // terminal is stolen, and all processes that had it as controlling
                    // terminal lose it." - tty_ioctl(4)
                    if !steal {
                        return error!(EPERM);
                    }
                    security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
                    has_admin_capability_determined = true;
                    stolen_session = Some(other_sid);
                }
            }

            if !is_readable && !has_admin_capability_determined {
                security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
            }

            state.controlling_terminal = Some(new_controlling_terminal);
            terminal_state.controlling_session =
                Some(ControllingSession::new(&session_pid, &self.pgid()));
            steal_from_session = stolen_session;
        }

        // Steal the TTY away from the previous session's processes. Unlike TIOCNOTTY, don't send signals.
        if let Some(other_sid) = steal_from_session {
            other_sid.clear_controlling_terminal(terminal);
        }

        Ok(())
    }

    pub fn release_controlling_terminal(
        &self,
        _current_task: &CurrentTask,
        terminal: &Terminal,
    ) -> Result<(), Errno> {
        let controlling_session = {
            // Keep locks to ensure atomicity.
            let mut state = self.write();
            let is_session_leader = state.session == self.leader;
            let mut terminal_state = terminal.write();

            if terminal_state.is_main_closed() {
                return error!(EIO);
            }

            // tty must be the controlling terminal.
            Self::check_controlling_session(&state.session, &terminal_state.controlling_session)?;
            if !state.controlling_terminal.as_ref().is_some_and(|ct| ct.matches(terminal)) {
                return error!(ENOTTY);
            }

            state.controlling_terminal = None;
            is_session_leader.then(|| terminal_state.controlling_session.take()).flatten()
        };

        if let Some(controlling_session) = controlling_session {
            controlling_session.disassociate(terminal);
        }

        Ok(())
    }

    /// Checks whether `pgrp` is orphaned and has stopped jobs, sending `SIGHUP` and `SIGCONT` if
    /// so.
    fn check_orphaned_pgrp(
        _pids: &PidTableGuard<'_>,
        pgrp: &Pid,
        ignored_tg: Option<&ThreadGroup>,
    ) {
        let scope = RcuReadScope::new();
        if pgrp.will_become_orphaned_pgrp(&scope, ignored_tg) && pgrp.has_stopped_jobs(&scope) {
            pgrp.send_signals_to_pgid(&[SIGHUP, SIGCONT]);
        }
    }

    /// Evaluates whether this thread group's process group became newly orphaned
    /// due to process termination or reparenting, and sends SIGHUP + SIGCONT if stopped jobs exist.
    ///
    /// - `parent`: The parent thread group that was outside this group.
    /// - `ignored_tg`: An optional thread group to ignore during orphan checks.
    pub fn kill_orphaned_pgrp(
        &self,
        pids: &PidTableGuard<'_>,
        parent: Option<&ThreadGroup>,
        ignored_tg: Option<&ThreadGroup>,
    ) {
        let Some(parent_tg) = parent else {
            return;
        };

        let (pgrp, my_sid) = {
            let state = self.read();
            (self.pgid(), state.session.id)
        };

        let (parent_pgid, parent_sid) = {
            let parent_state = parent_tg.read();
            (parent_tg.pgid().id, parent_state.session.id)
        };

        // Filter: Did the exiting parent provide an external link in the same session?
        if parent_pgid == pgrp.id || parent_sid != my_sid {
            return;
        }

        Self::check_orphaned_pgrp(pids, &pgrp, ignored_tg);
    }

    pub fn get_rlimit(&self, resource: Resource) -> u64 {
        self.limits.lock().get(resource).rlim_cur
    }

    /// Adjusts the rlimits of the ThreadGroup to which `target_task` belongs to.
    pub fn adjust_rlimits(
        current_task: &CurrentTask,
        target_task: &Task,
        resource: Resource,
        maybe_new_limit: Option<rlimit>,
    ) -> Result<rlimit, Errno> {
        let thread_group = target_task.thread_group();
        let mut limit_state = thread_group.limits.lock();
        let old_limit = limit_state.get(resource);
        if let Some(new_limit) = maybe_new_limit {
            if new_limit.rlim_max > old_limit.rlim_max
                && !security::is_task_capable_noaudit(current_task, CAP_SYS_RESOURCE)
            {
                return error!(EPERM);
            }
            security::task_setrlimit(current_task, &target_task, old_limit, new_limit)?;
            limit_state.set(resource, new_limit)
        }
        Ok(old_limit)
    }

    pub fn time_stats(&self) -> TaskTimeStats {
        let process: &zx::Process = if self.process.as_handle_ref().is_invalid() {
            // `process` must be valid for all tasks, except `kthreads`. In that case get the
            // stats from starnix process.
            assert_eq!(
                self as *const ThreadGroup,
                Arc::as_ptr(&self.kernel.kthreads.system_thread_group())
            );
            &self.kernel.kthreads.starnix_process
        } else {
            &self.process
        };

        let info =
            zx::Task::get_runtime_info(process).expect("Failed to get starnix process stats");
        TaskTimeStats {
            user_time: zx::MonotonicDuration::from_nanos(info.cpu_time),
            // TODO(https://fxbug.dev/42078242): How can we calculate system time?
            system_time: zx::MonotonicDuration::default(),
        }
    }

    /// Attempts to send an unchecked signal to this thread group.
    ///
    /// - `current_task`: The task that is sending the signal.
    /// - `unchecked_signal`: The signal that is to be sent. Unchecked, since `0` is a sentinel value
    /// where rights are to be checked but no signal is actually sent.
    ///
    /// # Returns
    /// Returns Ok(()) if the signal was sent, or the permission checks passed with a 0 signal, otherwise
    /// the error that was encountered.
    pub fn send_signal_unchecked(
        &self,
        current_task: &CurrentTask,
        unchecked_signal: UncheckedSignal,
    ) -> Result<(), Errno> {
        if let Some(signal) = self.check_signal_access(current_task, unchecked_signal)? {
            let signal_info = SignalInfo::with_detail(
                signal,
                SI_USER as i32,
                SignalDetail::Kill {
                    pid: current_task.pid.clone(),
                    uid: current_task.current_creds().uid,
                },
            );

            self.write().send_signal(signal_info);
        }

        Ok(())
    }

    /// Sends a signal to this thread_group without performing any access checks.
    ///
    /// # Safety
    /// This is unsafe, because it should only be called by tools and tests.
    pub unsafe fn send_signal_unchecked_debug(
        &self,
        current_task: &CurrentTask,
        unchecked_signal: UncheckedSignal,
    ) -> Result<(), Errno> {
        let signal = Signal::try_from(unchecked_signal)?;
        let signal_info = SignalInfo::with_detail(
            signal,
            SI_USER as i32,
            SignalDetail::Kill {
                pid: current_task.pid.clone(),
                uid: current_task.current_creds().uid,
            },
        );

        self.write().send_signal(signal_info);
        Ok(())
    }

    /// Attempts to send an unchecked signal to this thread group, with the given `siginfo`.
    ///
    /// - `current_task`: The task that is sending the signal.
    /// - `unchecked_signal`: The signal that is to be sent. Unchecked, since `0` is a sentinel value
    /// where rights are to be checked but no signal is actually sent.
    /// - `siginfo`: The siginfo that will be enqueued. The caller is responsible for reading it
    ///   from userspace and for rejecting `si_code` values that userspace may not send to this
    ///   thread group.
    /// - `options`: Options for how to convert the siginfo into a signal info.
    ///
    /// # Returns
    /// Returns Ok(()) if the signal was sent, or the permission checks passed with a 0 signal, otherwise
    /// the error that was encountered.
    #[track_caller]
    pub fn send_signal_unchecked_with_info(
        &self,
        current_task: &CurrentTask,
        unchecked_signal: UncheckedSignal,
        siginfo: UncheckedSignalInfo,
        options: IntoSignalInfoOptions,
    ) -> Result<(), Errno> {
        if matches!(options, IntoSignalInfoOptions::CheckSigno)
            && siginfo.signo() as u64 != unchecked_signal.raw()
        {
            return error!(EINVAL);
        }

        if let Some(signal) = self.check_signal_access(current_task, unchecked_signal)? {
            self.write().send_signal(siginfo.into_signal_info(signal, options)?);
        }

        Ok(())
    }

    /// Checks whether or not `current_task` can signal this thread group with `unchecked_signal`.
    ///
    /// Returns:
    ///   - `Ok(Some(Signal))` if the signal passed checks and should be sent.
    ///   - `Ok(None)` if the signal passed checks, but should not be sent. This is used by
    ///   userspace for permission checks.
    ///   - `Err(_)` if the permission checks failed.
    fn check_signal_access(
        &self,
        current_task: &CurrentTask,
        unchecked_signal: UncheckedSignal,
    ) -> Result<Option<Signal>, Errno> {
        // Pick an arbitrary task in thread_group to check permissions.
        //
        // Tasks can technically have different credentials, but in practice they are kept in sync.
        let Some(target_task) = self.read().get_signalable_task() else {
            // If there are no signalable tasks in the thread group, all tasks have exited and the
            // process is terminating or a zombie. A signal sent to a terminating or zombie process
            // is ignored, matching the behavior for Zombie processes in sys_kill.
            return Ok(None);
        };
        current_task.can_signal(&target_task, unchecked_signal)?;

        // 0 is a sentinel value used to do permission checks.
        if unchecked_signal.is_zero() {
            return Ok(None);
        }

        let signal = Signal::try_from(unchecked_signal)?;
        security::check_signal_access(current_task, &target_task, signal)?;

        Ok(Some(signal))
    }

    pub fn has_signal_queued(&self, signal: Signal) -> bool {
        self.pending_signals.lock().has_queued(signal)
    }

    pub fn num_signals_queued(&self) -> usize {
        self.pending_signals.lock().num_queued()
    }

    pub fn get_pending_signals(&self) -> SigSet {
        self.pending_signals.lock().pending()
    }

    pub fn is_any_signal_allowed_by_mask(&self, mask: SigSet) -> bool {
        // Assert lock ordering upfront so LockDep catches callers holding higher-level locks even
        // when the queue is empty.
        assert_lock_level::<ThreadGroupPendingSignalsLock>();
        if !self.has_pending_signals.load(Ordering::Relaxed) {
            return false;
        }
        self.pending_signals.lock().is_any_allowed_by_mask(mask)
    }

    pub fn has_signal_queued_where<F>(&self, predicate: F) -> bool
    where
        F: Fn(&SignalInfo) -> bool,
    {
        self.pending_signals.lock().iter().any(predicate)
    }

    pub fn take_next_signal_where<F>(&self, predicate: F) -> Option<SignalInfo>
    where
        F: Fn(&SignalInfo) -> bool,
    {
        let mut signals = self.pending_signals.lock();
        let r = signals.take_next_where(predicate);
        self.has_pending_signals.write(&signals).store(!signals.is_empty(), Ordering::Relaxed);
        r
    }

    /// Removes all queued process-directed signals for which `predicate` returns `true`.
    pub fn remove_signals_where<F>(&self, predicate: F)
    where
        F: Fn(&SignalInfo) -> bool,
    {
        let mut signals = self.pending_signals.lock();
        signals.remove_where(predicate);
        self.has_pending_signals.write(&signals).store(!signals.is_empty(), Ordering::Relaxed);
    }

    /// Drive this `ThreadGroup` to exit, allowing it time to handle SIGTERM before sending SIGKILL.
    /// A deferred shutdown process (still handling a core-dump signal it got during shutdown, or
    /// created during shutdown) may run until `deferred_shutdown_deadline` before it is sent
    /// SIGKILL.
    ///
    /// Returns once `ThreadGroup::exit()` has completed.
    ///
    /// Must be called from the system task.
    pub async fn shut_down(this: Weak<Self>, deferred_shutdown_deadline: zx::MonotonicInstant) {
        const SHUTDOWN_SIGNAL_HANDLING_TIMEOUT: zx::MonotonicDuration =
            zx::MonotonicDuration::from_seconds(1);
        // How long after the deferred shutdown deadline a crashing process whose dumper was killed
        // may run to report its crash. Comes out of the margin left by `DEFERRED_SHUTDOWN_TIMEOUT`.
        const SHUTDOWN_CRASH_REPORT_TIMEOUT: zx::MonotonicDuration =
            zx::MonotonicDuration::from_millis(500);

        // Prepare for shutting down the thread group.
        let (tg_name, mut on_exited) = {
            // Nest this upgraded access so upgraded references aren't held across await-points.
            let Some(this) = this.upgrade() else {
                return;
            };

            let mut state = this.write();
            if state.base.is_exited() {
                // Do not set an exit notifier on an exited thread group. It will never be notified.
                return;
            }

            // Register a channel to be notified when exit() is complete.
            let (on_exited_send, on_exited) = futures::channel::oneshot::channel();
            state.exit_notifier = Some(on_exited_send);

            // We want to be able to log about this thread group without upgrading the `Weak`.
            let tg_name = format!("{this:?}");

            (tg_name, on_exited)
        };

        // Waits until the thread group exits or `deadline` passes. Returns whether it exited.
        async fn exited_by(
            on_exited: &mut futures::channel::oneshot::Receiver<()>,
            deadline: zx::MonotonicInstant,
        ) -> bool {
            let timeout = fuchsia_async::Timer::new(deadline);
            futures::pin_mut!(timeout);
            futures::select_biased! {
                _ = &mut *on_exited => true,
                _ = timeout => false,
            }
        }

        // A process created during shutdown (e.g. a crash dumper) is a deferred shutdown process, so
        // it isn't asked to exit before the deferred shutdown deadline.
        let created_during_shutdown =
            this.upgrade().is_some_and(|tg| tg.created_during_shutdown.load(Ordering::Relaxed));
        let mut exited = false;
        if !created_during_shutdown {
            log_debug!(tg:% = tg_name; "shutting down thread group, sending SIGTERM");
            this.upgrade().map(|tg| tg.write().send_signal(SignalInfo::kernel(SIGTERM)));

            // Give thread groups some time to handle SIGTERM, proceeding early if they exit.
            exited = exited_by(
                &mut on_exited,
                zx::MonotonicInstant::after(SHUTDOWN_SIGNAL_HANDLING_TIMEOUT),
            )
            .await;
        }

        // So is a running thread group that is still handling a core-dump signal it got during
        // shutdown: it is likely writing a crash dump (e.g. its handler forked a dumper).
        let deferred = created_during_shutdown
            || (!exited
                && this.upgrade().is_some_and(|tg| {
                    let state = tg.read();
                    tg.is_running() && state.is_handling_core_dump_signal()
                }));
        if deferred {
            if zx::MonotonicInstant::get() < deferred_shutdown_deadline {
                log_info!(tg:% = tg_name; "deferred shutdown process, deferring SIGKILL");
                exited = exited_by(&mut on_exited, deferred_shutdown_deadline).await;
            }
            if !exited {
                this.upgrade().map(|tg| tg.kernel.kill_processes_created_during_shutdown());
                // Give a crashing process whose dumper was just killed a moment to re-raise the
                // core-dump signal, so that Starnix files a crash report for it. See
                // `Kernel::kill_processes_created_during_shutdown()`.
                exited = exited_by(
                    &mut on_exited,
                    zx::MonotonicInstant::after(SHUTDOWN_CRASH_REPORT_TIMEOUT),
                )
                .await;
            }
        }

        if !exited {
            log_debug!(tg:% = tg_name; "sending SIGKILL");
            this.upgrade().map(|tg| tg.write().send_signal(SignalInfo::forced(SIGKILL)));
        }

        log_debug!(tg:% = tg_name; "waiting for exit");
        // It doesn't matter whether ThreadGroup::exit() was called or the process exited with
        // a return code and dropped the sender end of the channel.
        on_exited.await.ok();
        log_debug!(tg:% = tg_name; "thread group shutdown complete");
    }

    /// Returns the KOID of the process for this thread group.
    /// This method should be used to when mapping 32 bit linux process ids to KOIDs
    /// to avoid breaking the encapsulation of the zx::process within the ThreadGroup.
    /// This encapsulation is important since the relationship between the ThreadGroup
    /// and the Process may change over time. See [ThreadGroup::process] for more details.
    pub fn get_process_koid(&self) -> Result<Koid, Status> {
        self.process.koid()
    }
}

pub(crate) enum WaitableChildResult {
    ReadyNow(Box<WaitResult>),
    ShouldWait,
    NoneFound,
}

#[apply(state_implementation!)]
impl ThreadGroupMutableState<Base = ThreadGroup> {
    /// Returns the controlling terminal device ID of this thread group, including for unreaped
    /// non-leader zombies whose `ControllingTerminal` reference was released on exit.
    pub fn controlling_terminal_device(&self) -> Option<DeviceId> {
        self.controlling_terminal
            .as_ref()
            .map(|t| t.terminal.device())
            .or(self.zombie_controlling_terminal_device)
    }

    /// Returns the parent-death [`Signal`] configured for this process via `PR_SET_PDEATHSIG`.
    pub fn parent_death_signal(&self) -> Option<Signal> {
        self.parent_death_signal
    }

    /// Sets or clears the parent-death [`Signal`] for this process.
    pub fn set_parent_death_signal(&mut self, signal: Option<Signal>) {
        self.parent_death_signal = signal;
    }

    /// Returns the parent-death [`Signal`] to deliver to this child when `exiting_task` in its
    /// parent [`ThreadGroup`] terminates, or `None` if no signal should be delivered.
    ///
    /// Prior to reparenting (`creator_task` is `Some`), the signal is delivered only when the
    /// specific creating [`Task`] exits. Once reparented to an ancestor reaper (`creator_task` is
    /// `None`), the signal is delivered only if the terminating parent is a subreaper
    /// (`parent_is_subreaper` is `true` on final process exit).
    fn parent_death_signal_for_exiting_task(
        &self,
        exiting_task: &Arc<Task>,
        parent_is_subreaper: bool,
    ) -> Option<Signal> {
        let should_signal =
            self.parent.as_ref().is_some_and(|parent| match parent.creator_task() {
                Some(creator_task) => Weak::ptr_eq(creator_task, &exiting_task.weak_self),
                None => parent_is_subreaper,
            });
        should_signal.then_some(self.parent_death_signal).flatten()
    }

    pub fn leader(&self) -> pid_t {
        self.base.leader.id
    }

    pub fn leader_command(&self) -> TaskCommand {
        self.get_task(self.leader())
            .map(|l| l.command())
            .unwrap_or_else(|| TaskCommand::new(b"<leader exited>"))
    }

    /// Whether a task in this thread group is running a handler for a core-dump signal it got
    /// during shutdown. See `TaskFlags::IN_CORE_DUMP_SIGNAL_HANDLER`.
    pub fn is_handling_core_dump_signal(&self) -> bool {
        self.tasks().iter().any(|t| t.flags().contains(TaskFlags::IN_CORE_DUMP_SIGNAL_HANDLER))
    }

    /// Whether this is a deferred shutdown process, which may create processes during shutdown
    /// until the deferred shutdown deadline: it is handling a core-dump signal it got during
    /// shutdown (e.g. forking a crash dumper), or a deferred shutdown process created it during
    /// shutdown (e.g. the dumper forking). See `ThreadGroup::shut_down()`.
    pub fn is_deferred_shutdown_process(&self) -> bool {
        self.base.kernel.is_shutting_down()
            && (self.base.created_during_shutdown.load(Ordering::Relaxed)
                || self.is_handling_core_dump_signal())
    }

    /// Transitions the thread group to [`ThreadGroupLifecycleState::Exiting`], initiating the exit
    /// process.
    ///
    /// If the thread group is already exiting, the original exit status is preserved.
    fn set_exiting(&mut self, exit_status: ExitStatus) {
        match &*self.base.lifecycle_state() {
            ThreadGroupLifecycleState::Running => {}
            ThreadGroupLifecycleState::Exiting(_) => {
                // Preserve the original exit status.
                return;
            }
            ThreadGroupLifecycleState::Exited(_) => panic!("Invalid transition"),
        }
        self.base
            .lifecycle_state
            .write(self)
            .update(ThreadGroupLifecycleState::Exiting(exit_status));
    }

    /// Returns whether any member task other than `excluded_tid` (if given) is still running
    /// and not yet marked exiting.
    fn has_running_tasks_excluding(&self, excluded_tid: Option<&Pid>) -> bool {
        self.tasks
            .iter()
            .filter(|info| excluded_tid.is_none_or(|tid| &info.tid != tid))
            .filter_map(|info| info.tid.get_task().ok())
            .any(|task| !task.is_exitted() && task.is_running())
    }

    /// Returns whether any member task other than `task` is still running and not yet marked
    /// exiting.
    pub(crate) fn has_other_running_tasks(&self, task: &Task) -> bool {
        self.has_running_tasks_excluding(Some(&task.tid))
    }

    /// Transitions the thread group to [`ThreadGroupLifecycleState::Exiting`] if it is still
    /// running and none of its member tasks are still running.
    ///
    /// Serializes last-thread exit (`SYS_exit`) against concurrent `SIGKILL` delivery so that a
    /// `SIGKILL` arriving after the last thread commits to exiting cannot overwrite its exit
    /// status.
    pub(crate) fn set_exiting_if_no_running_tasks(&mut self, exiting_task: &Task) {
        if self.base.is_running()
            && !self.tasks.is_empty()
            && !self.has_running_tasks_excluding(None)
        {
            if let Some(exit_status) = exiting_task.exit_status() {
                self.set_exiting(exit_status);
            }
        }
    }

    /// Transitions the thread group to [`ThreadGroupLifecycleState::Exiting`] as a result of its
    /// last task exiting.
    ///
    /// When a thread group is forced to exit, by `SYS_exit_group()` or `SIGKILL`, it receives an
    /// exit status, calls [`Self::set_exiting()`], and is already in `Exiting` when its last task
    /// exits. Otherwise, [`Self::set_exiting_empty()`] is called when the last task exits and the
    /// exit status is taken from that task.
    ///
    /// Returns the canonical exit status.
    fn set_exiting_empty(&mut self, last_task: &Task) -> ExitStatus {
        // Use nested RCU read locks for reading both the thread group and task lifecycle states.
        let _scope = RcuReadScope::new();
        match &*self.base.lifecycle_state() {
            ThreadGroupLifecycleState::Running => {
                let exit_status = last_task.exit_status().unwrap_or_default();
                self.set_exiting(exit_status.clone());
                exit_status
            }
            ThreadGroupLifecycleState::Exiting(exit_status) => exit_status.clone(),
            ThreadGroupLifecycleState::Exited(_) => panic!("Invalid transition"),
        }
    }

    /// Transitions the thread group to [`ThreadGroupLifecycleState::Exited`], marking the process
    /// as exited.
    fn set_exited(&mut self) {
        let exit_status = match &*self.base.lifecycle_state() {
            ThreadGroupLifecycleState::Exiting(status) => status.clone(),
            _ => panic!("Invalid transition"),
        };
        let time_stats = self.base.time_stats() + self.children_time_stats;
        let state = ZombieState { exit_status, time_stats };
        self.base.lifecycle_state.write(self).update(ThreadGroupLifecycleState::Exited(state));

        if let Some(notifier) = self.exit_notifier.take() {
            let _ = notifier.send(());
        }
    }

    /// Returns the parent [`ThreadGroup`], if any.
    pub fn parent(&self) -> Option<Arc<ThreadGroup>> {
        self.parent.as_ref().map(|parent| {
            parent
                .thread_group
                .upgrade()
                .expect("ThreadGroupParent references must always be valid")
        })
    }

    /// Returns the parent [`ThreadGroup`] along with the specific [`Task`] in that parent that
    /// created this process, or `None` if this process has no parent.
    pub(crate) fn parent_with_creator_task(
        &self,
    ) -> Option<(Arc<ThreadGroup>, Option<Weak<Task>>)> {
        let creator_task = self.parent.as_ref()?.creator_task().cloned();
        Some((self.parent()?, creator_task))
    }

    /// Returns the running child thread groups.
    ///
    /// A `Pid` in `self.children` may not resolve to a `ThreadGroup` while a child is in the
    /// middle of task creation (before `PidTableGuard::add_task`) or exit (between
    /// `PidTableGuard::kill_process` and removing itself from `parent.children`).
    pub fn children(&self) -> impl Iterator<Item = Arc<ThreadGroup>> + '_ {
        self.children.iter().flat_map(|pid| pid.get_thread_group().ok())
    }

    pub fn tasks(&self) -> Vec<Arc<Task>> {
        self.tasks.iter().flat_map(|info| info.tid.get_task().ok()).collect()
    }

    pub fn first_task(&self) -> Option<Arc<Task>> {
        self.tasks.iter().find_map(|info| info.tid.get_task().ok())
    }

    pub fn task_ids(&self) -> impl Iterator<Item = tid_t> + '_ {
        self.tasks.iter().map(|info| info.tid.id)
    }

    pub fn contains_task(&self, tid: tid_t) -> bool {
        self.tasks.iter().any(|info| info.tid.id == tid)
    }

    pub fn get_task(&self, tid: tid_t) -> Option<Arc<Task>> {
        self.tasks.iter().find(|info| info.tid.id == tid).and_then(|info| info.tid.get_task().ok())
    }

    pub fn tasks_count(&self) -> usize {
        self.tasks.len()
    }

    pub(super) fn add_task(&mut self, task: &Task) -> Result<(), Errno> {
        if !self.base.is_running() {
            if self.tasks_count() == 0 {
                log_warn!(
                    "Task {} with leader {} not running while adding its first task",
                    task.tid,
                    self.base.leader
                );
            }
            return error!(EINVAL);
        }
        self.tasks.insert(task.persistent_info.clone());
        Ok(())
    }

    pub fn get_ppid(&self) -> pid_t {
        self.parent().map_or(0, |parent| parent.leader.id)
    }

    /// Reaps the given zombie, making its PID available for reuse.
    fn reap_zombie(&mut self, zombie: OwnedRef<ZombieProcess>, pids: &mut PidTableGuard<'_>) {
        self.children_time_stats += zombie.state.time_stats;
        zombie.release(pids);
    }

    /// Indicates whether the thread group is waitable via waitid and waitpid for
    /// either WSTOPPED or WCONTINUED.
    pub fn is_waitable(&self) -> bool {
        return self.last_signal.is_some() && !self.base.load_stopped().is_in_progress();
    }

    pub fn get_waitable_zombie(
        &mut self,
        zombie_list: &dyn Fn(&mut ThreadGroupMutableState) -> &mut Vec<OwnedRef<ZombieProcess>>,
        selector: &ProcessSelector,
        options: &WaitingOptions,
        pids: &mut PidTableGuard<'_>,
    ) -> Option<WaitResult> {
        // We look for the last zombie in the vector that matches pid selector and waiting options
        let selected_zombie_position = zombie_list(self)
            .iter()
            .rev()
            .position(|zombie| zombie.matches_selector_and_waiting_option(selector, options))
            .map(|position_starting_from_the_back| {
                zombie_list(self).len() - 1 - position_starting_from_the_back
            });

        selected_zombie_position.map(|position| {
            if options.keep_waitable_state {
                zombie_list(self)[position].to_wait_result()
            } else {
                let zombie = zombie_list(self).remove(position);
                let result = zombie.to_wait_result();
                self.reap_zombie(zombie, pids);
                result
            }
        })
    }

    pub fn is_correct_exit_signal(for_clone: bool, exit_code: Option<Signal>) -> bool {
        for_clone == (exit_code != Some(SIGCHLD))
    }

    fn get_waitable_running_children(
        &self,
        selector: &ProcessSelector,
        options: &WaitingOptions,
    ) -> WaitableChildResult {
        // The children whose pid matches the pid selector queried.
        let filter_children_by_pid_selector = |child: &ThreadGroup| match selector {
            ProcessSelector::Any => true,
            ProcessSelector::Pid(pid) => &child.leader == pid,
            ProcessSelector::Pgid(pgid) => &child.pgid() == pgid,
        };

        // The children whose exit signal matches the waiting options queried.
        let filter_children_by_waiting_options = |child: &ThreadGroup| {
            if options.wait_for_all {
                return true;
            }
            // This allow_subclass is safe because the lock is being acquired
            // in a strictly top-down traversal of the ThreadGroup tree (from parent
            // to child), so no lock ordering cycles can be formed.
            let _token = allow_subclass();
            Self::is_correct_exit_signal(options.wait_for_clone, child.read().exit_signal)
        };

        // If wait_for_exited flag is disabled or no exited children were found we look for running
        // children.
        let mut selected_children = self
            .children()
            .filter(|tg| filter_children_by_pid_selector(&tg))
            .filter(|tg| filter_children_by_waiting_options(&tg))
            .peekable();
        if selected_children.peek().is_none() {
            // There still might be a process that ptrace hasn't looked at yet.
            if self.deferred_zombie_ptracers.iter().any(|dzp| match selector {
                ProcessSelector::Any => true,
                ProcessSelector::Pid(pid) => &dzp.tracee_pid == pid,
                ProcessSelector::Pgid(pgid) => dzp.tracee_pgid().as_ref() == Some(pgid),
            }) {
                return WaitableChildResult::ShouldWait;
            }

            return WaitableChildResult::NoneFound;
        }
        for child in selected_children {
            // This allow_subclass is safe because the lock is being acquired
            // in a strictly top-down traversal of the ThreadGroup tree (from parent
            // to child), so no lock ordering cycles can be formed.
            let _token = allow_subclass();
            let child = child.write();
            if child.last_signal.is_some() {
                let build_wait_result = |mut child: ThreadGroupWriteGuard<'_>,
                                         exit_status: &dyn Fn(Signal) -> ExitStatus|
                 -> WaitResult {
                    let signal = if options.keep_waitable_state {
                        child.last_signal.as_ref().unwrap().signal
                    } else {
                        child.last_signal.take().unwrap().signal
                    };
                    let exit_status = if signal == SIGKILL {
                        // This overrides the stop/continue choice.
                        ExitStatus::Kill(signal)
                    } else {
                        exit_status(signal)
                    };
                    let info = child.tasks.iter().next().unwrap();
                    let uid = info.real_creds().uid;
                    WaitResult {
                        pid: child.base.leader.clone(),
                        uid,
                        zombie_state: ZombieState {
                            exit_status,
                            time_stats: child.base.time_stats() + child.children_time_stats,
                        },
                        exit_signal: child.exit_signal,
                    }
                };
                let child_stopped = child.base.load_stopped();
                if child_stopped == StopState::Awake && options.wait_for_continued {
                    return WaitableChildResult::ReadyNow(Box::new(build_wait_result(
                        child,
                        &|signal| ExitStatus::Continue(signal, PtraceEvent::None),
                    )));
                }
                if child_stopped == StopState::GroupStopped && options.wait_for_stopped {
                    return WaitableChildResult::ReadyNow(Box::new(build_wait_result(
                        child,
                        &|signal| ExitStatus::Stop(signal, PtraceEvent::None),
                    )));
                }
            }
        }

        WaitableChildResult::ShouldWait
    }

    /// Returns any waitable child matching the given `selector` and `options`. Returns None if no
    /// child matching the selector is waitable. Returns ECHILD if no child matches the selector at
    /// all.
    ///
    /// Will remove the waitable status from the child depending on `options`.
    pub(crate) fn get_waitable_child(
        &mut self,
        selector: &ProcessSelector,
        options: &WaitingOptions,
        pids: &mut PidTableGuard<'_>,
    ) -> WaitableChildResult {
        if options.wait_for_exited {
            if let Some(waitable_zombie) = self.get_waitable_zombie(
                &|state: &mut ThreadGroupMutableState| &mut state.zombie_children,
                selector,
                options,
                pids,
            ) {
                return WaitableChildResult::ReadyNow(Box::new(waitable_zombie));
            }
        }

        self.get_waitable_running_children(selector, options)
    }

    /// Returns a running task in the current thread group.
    pub fn get_running_task(&self) -> Result<Arc<Task>, Errno> {
        self.tasks
            .iter()
            .find_map(|info| info.tid.get_task().ok().filter(|task| task.is_running()))
            .ok_or_else(|| errno!(ESRCH))
    }

    /// Returns a running task with an intact file table in the current thread group, preferring
    /// the thread group leader.
    pub fn get_running_task_with_files(&self) -> Result<Arc<Task>, Errno> {
        if let Ok(task) = self.base.leader.get_task() {
            if task.is_running() && task.files().is_ok() {
                return Ok(task);
            }
        }
        self.tasks
            .iter()
            .find_map(|info| {
                info.tid.get_task().ok().filter(|task| task.is_running() && task.files().is_ok())
            })
            .ok_or_else(|| errno!(ESRCH))
    }

    /// Returns a task representative of the [`ThreadGroup`] for signal access checks.
    ///
    /// Prefers a running task, but falls back to the first available non-running task.
    /// Returns `None` if the task list is empty or no tasks can be upgraded.
    fn get_signalable_task(&self) -> Option<Arc<Task>> {
        let mut non_running = if let Ok(task) = self.base.leader.get_task() {
            if task.is_running() {
                return Some(task);
            }
            Some(task)
        } else {
            None
        };
        for container in &self.tasks {
            if let Ok(task) = container.tid.get_task() {
                if task.is_running() {
                    return Some(task);
                }
                if non_running.is_none() {
                    non_running = Some(task);
                }
            }
        }
        non_running
    }

    /// Transitions this [`ThreadGroup`] to `new_stopped` without releasing `self`.
    ///
    /// Returns the resulting stop state and the parent [`ThreadGroup`] to notify via
    /// [`ThreadGroup::notify_child_status`] after all locks are dropped.
    pub(crate) fn update_stopped_state(
        &mut self,
        new_stopped: StopState,
        siginfo: Option<SignalInfo>,
    ) -> (StopState, Option<Arc<ThreadGroup>>) {
        if let Some(stopped) = self.base.check_stopped_state(new_stopped) {
            return (stopped, None);
        }

        // TODO(https://g-issues.fuchsia.dev/issues/306438676): When thread
        // group can be stopped inside user code, tasks/thread groups will
        // need to be either restarted or stopped here.
        self.store_stopped(new_stopped);
        if let Some(signal) = &siginfo {
            // We don't want waiters to think the process was unstopped
            // because of a sigkill.  They will get woken when the
            // process dies.
            if signal.signal != SIGKILL {
                self.last_signal = siginfo;
            }
        }
        if new_stopped == StopState::Waking || new_stopped == StopState::ForceWaking {
            self.lifecycle_waiters.notify_value(ThreadGroupLifecycleWaitValue::Stopped);
        };

        let parent = if new_stopped.is_in_progress() { None } else { self.parent() };
        (new_stopped, parent)
    }

    /// Finalizes an in-progress group stop into [`StopState::GroupStopped`] without releasing
    /// `self`.
    ///
    /// If the [`ThreadGroup`] is no longer stopping or stopped, returns the current stop state
    /// unchanged. Otherwise returns the resulting stop state and any parent [`ThreadGroup`] to
    /// notify after all locks are dropped.
    pub(crate) fn finalize_group_stop(&mut self) -> (StopState, Option<Arc<ThreadGroup>>) {
        let stopped = self.base.load_stopped();
        if !stopped.is_stopping_or_stopped() {
            return (stopped, None);
        }
        self.update_stopped_state(StopState::GroupStopped, /* siginfo = */ None)
    }

    /// Sets the stop status of the process. If `siginfo` is `None`, does not update the signal.
    ///
    /// Returns the latest stop state after any changes.
    pub fn set_stopped(mut self, new_stopped: StopState, siginfo: Option<SignalInfo>) -> StopState {
        let (stopped, parent) = self.update_stopped_state(new_stopped, siginfo);
        // Drop the lock before locking the parent.
        std::mem::drop(self);
        if let Some(parent) = parent {
            parent.notify_child_status();
        }
        stopped
    }

    fn store_stopped(&mut self, state: StopState) {
        self.base.stop_state.write(self).store(state, Ordering::Relaxed)
    }

    /// Transitions this [`ThreadGroup`] to [`StopState::GroupStopping`] and interrupts all running
    /// member [`Task`]s (except `stopping_task`) so they enter group-stop, unless a concurrent
    /// `SIGCONT` arrived after `stopping_task` dequeued the stop signal.
    #[allow(unused_mut, reason = "needed for some but not all macro outputs")]
    pub(crate) fn stop_tasks(mut self, stopping_task: &Task, siginfo: SignalInfo) {
        if !stopping_task.stop_in_delivery.swap(false, Ordering::AcqRel)
            || self.base.check_stopped_state(StopState::GroupStopping).is_some()
        {
            return;
        }
        let tasks: Vec<Arc<Task>> = self
            .tasks()
            .into_iter()
            .filter(|task| task.is_running() && task.tid != stopping_task.tid)
            .collect();

        self.set_stopped(StopState::GroupStopping, Some(siginfo));
        for task in tasks {
            task.interrupt();
        }
    }

    fn conflicting_signal_predicate(signal: Signal) -> Option<fn(&SignalInfo) -> bool> {
        // From <https://man7.org/linux/man-pages/man7/signal.7.html>:
        //
        //   If SIGCONT is sent to a process that is stopped, it wakes the process up. If any
        //   of the stop signals (SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU) are pending for the
        //   process, they are discarded. Conversely, if any of the stop signals is sent to a
        //   process, any pending SIGCONT signals are discarded.
        if signal == SIGCONT {
            Some(|info| matches!(info.signal, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU))
        } else if matches!(signal, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU) {
            Some(|info| info.signal == SIGCONT)
        } else {
            None
        }
    }

    fn clear_conflicting_signals_on_task(
        task: &Task,
        task_state: &mut TaskWriteGuard<'_>,
        signal: Signal,
    ) {
        if let Some(predicate) = Self::conflicting_signal_predicate(signal) {
            task_state.remove_signals_where(predicate);
        }
        if signal == SIGCONT {
            task.stop_in_delivery.store(false, Ordering::Release);
        }
    }

    fn wake_task_if_group_stopped(task_state: &mut TaskWriteGuard<'_>) -> bool {
        let stopped = task_state.base.load_stopped();
        if matches!(stopped, StopState::GroupStopping | StopState::GroupStopped) {
            task_state.set_stopped(
                StopState::Waking,
                /* siginfo = */ None,
                /* current_task = */ None,
                /* event = */ None,
            );
            !task_state.is_ptrace_listening()
        } else {
            false
        }
    }

    fn for_each_running_task(&self, mut f: impl FnMut(&Task, &mut TaskWriteGuard<'_>)) {
        for task in self.tasks() {
            if task.is_running() {
                f(&task, &mut task.write());
            }
        }
    }

    #[allow(unused_mut, reason = "needed for some but not all macro outputs")]
    fn finish_sigcont_stop_state(mut self, woke_any: bool, signal_info: SignalInfo) {
        if woke_any {
            self.set_stopped(StopState::Waking, Some(signal_info));
        } else if self.base.load_stopped().is_stopping_or_stopped() {
            self.set_stopped(StopState::Awake, Some(signal_info));
        }
    }

    /// Clears pending signals across this [`ThreadGroup`] and all running member [`Task`]s that
    /// conflict with `signal` (`SIGCONT` when `signal` is a stop signal, or stop signals when
    /// `signal` is `SIGCONT`).
    pub(crate) fn clear_conflicting_stop_or_continue_signals(&self, signal: Signal) {
        let Some(predicate) = Self::conflicting_signal_predicate(signal) else {
            return;
        };

        self.base.remove_signals_where(predicate);
        self.for_each_running_task(|task, task_state| {
            Self::clear_conflicting_signals_on_task(task, task_state, signal);
        });
    }

    /// Discards pending stop signals (unless `SIGCONT` is ignored), wakes group-stopped member
    /// [`Task`]s, and updates this [`ThreadGroup`]'s stop state.
    #[allow(unused_mut, reason = "needed for some but not all macro outputs")]
    pub(crate) fn wake_for_sigcont(mut self, signal_info: SignalInfo) {
        if self.base.ignores_signal(&signal_info) {
            return;
        }
        if let Some(predicate) = Self::conflicting_signal_predicate(SIGCONT) {
            self.base.remove_signals_where(predicate);
        }
        let mut woke_any = false;
        self.for_each_running_task(|task, task_state| {
            Self::clear_conflicting_signals_on_task(task, task_state, SIGCONT);
            woke_any |= Self::wake_task_if_group_stopped(task_state);
        });
        self.finish_sigcont_stop_state(woke_any, signal_info);
    }

    /// Synchronously transitions this [`ThreadGroup`] to [`ThreadGroupLifecycleState::Exiting`] and marks
    /// all running member [`Task`]s (except `excluded_tid`, if specified) as
    /// [`TaskFlags::EXITED`] before waking and interrupting them.
    ///
    /// All targeted member tasks must have [`TaskFlags::EXITED`] set while the
    /// [`ThreadGroupWriteGuard`] is still held, before [`Self::set_stopped`] notifies
    /// `lifecycle_waiters` and drops the lock. This guarantees that stopped sibling threads cannot
    /// wake and return to userspace, and that `process_mrelease(2)` cannot observe a non-running
    /// [`ThreadGroup`] before all member tasks are marked [`TaskFlags::EXITED`].
    #[allow(unused_mut, reason = "needed for some but not all macro outputs")]
    fn terminate_tasks(mut self, exit_status: ExitStatus, excluded_tid: Option<&Pid>) {
        if self.base.is_running() {
            self.set_exiting(exit_status.clone());
        }

        let tasks: Vec<Arc<Task>> = self
            .tasks()
            .into_iter()
            .filter(|task| task.is_running() && excluded_tid != Some(&task.tid))
            .collect();
        for task in &tasks {
            let mut task_state = task.write();
            if !task.is_running() {
                continue;
            }
            task_state.set_exiting(exit_status.clone());
            task_state.force_wake_for_exit();
        }

        self.set_stopped(StopState::ForceWaking, /* siginfo = */ None);

        for task in tasks {
            task.interrupt();
        }
    }

    #[allow(unused_mut, reason = "needed for some but not all macro outputs")]
    pub(crate) fn force_exit_for_sigkill(mut self, signal_info: SignalInfo) {
        let exit_status = ExitStatus::Kill(signal_info.signal);
        self.terminate_tasks(exit_status, /* excluded_tid = */ None);
    }

    /// Sends the signal `signal_info` to this thread group.
    #[allow(unused_mut, reason = "needed for some but not all macro outputs")]
    pub fn send_signal(mut self, signal_info: SignalInfo) {
        let any_task_ptraced = self
            .tasks
            .iter()
            .filter_map(|info| info.tid.get_task().ok())
            .any(|task| task.is_running() && task.read().is_ptraced());
        let ignores_signal = self.base.ignores_signal(&signal_info);
        if ignores_signal && (signal_info.signal == SIGKILL || !any_task_ptraced) {
            return;
        }

        if signal_info.signal == SIGKILL {
            self.force_exit_for_sigkill(signal_info);
            return;
        }

        if !ignores_signal {
            if let Some(predicate) = Self::conflicting_signal_predicate(signal_info.signal) {
                self.base.remove_signals_where(predicate);
            }
        }

        let sigaction = self.base.signal_actions().get(signal_info.signal);
        let action = action_for_signal(&signal_info, sigaction);

        // Like `send_signal_prio` does for a single task, discard an ignored signal instead of
        // queueing it: no task would ever act on it, but it would still make interruptible syscalls
        // fail with EINTR. It must still be queued when a task blocks it with its current or its
        // saved mask, as it can be accepted later (see the `SigtimedwaitTest.IgnoredUnmaskedSignal`
        // gvisor test), or when a task is ptraced, for the signal-delivery-stop.
        let queue_on_group = action != DeliveryAction::Ignore
            || any_task_ptraced
            || self
                .tasks
                .iter()
                .filter_map(|info| info.tid.get_task().ok())
                .filter(|task| task.is_running())
                .any(|task| {
                    let task_state = task.read();
                    task_state.is_signal_masked(signal_info.signal)
                        || task_state.is_signal_masked_by_saved_mask(signal_info.signal)
                });

        let enqueued = if queue_on_group {
            let mut pending_signals = self.base.pending_signals.lock();
            let enqueued = pending_signals.enqueue(signal_info.clone());
            self.base
                .has_pending_signals
                .write(&pending_signals)
                .store(!pending_signals.is_empty(), Ordering::Relaxed);
            enqueued
        } else {
            false
        };

        let tasks: Vec<Arc<Task>> =
            self.tasks().into_iter().filter(|task| task.is_running()).collect();
        let mut task_to_interrupt = None;
        let mut interrupt_all = false;
        let mut woke_any = false;
        for task in &tasks {
            let mut task_state = task.write();

            if !ignores_signal {
                Self::clear_conflicting_signals_on_task(task, &mut task_state, signal_info.signal);
                if signal_info.signal == SIGCONT {
                    woke_any |= Self::wake_task_if_group_stopped(&mut task_state);
                }
            }

            let is_masked = task_state.is_signal_masked(signal_info.signal);
            let was_masked = task_state.is_signal_masked_by_saved_mask(signal_info.signal);

            let is_queued = enqueued
                && ((!ignores_signal
                    && (action != DeliveryAction::Ignore || is_masked || was_masked))
                    || task_state.is_ptraced());

            if is_queued {
                task_state.notify_signal_waiters(&signal_info.signal);

                let is_fatal = action == DeliveryAction::Terminate && !task_state.is_ptraced();

                if !is_masked && action.must_interrupt(Some(sigaction)) {
                    if is_fatal {
                        interrupt_all = true;
                    } else if task_to_interrupt.is_none() && !task_state.run_state().is_killable() {
                        task_to_interrupt = Some(Arc::clone(task));
                    }
                }
            }
        }

        // Transition the thread group to `Waking` after marking all member tasks as `Waking`
        // under `self` so no woken sibling thread can observe a `GroupStopped` task state
        // after another sibling has already finalized the thread group to `Awake`. If no task
        // was group-stopped while the group was stopping/stopped, finalize straight to `Awake`
        // so the group cannot wedge in `Waking` with no waking thread.
        if !ignores_signal && signal_info.signal == SIGCONT {
            self.finish_sigcont_stop_state(woke_any, signal_info);
        } else {
            drop(self);
        }

        if interrupt_all {
            for task in tasks {
                task.interrupt();
            }
        } else if let Some(task) = task_to_interrupt {
            task.interrupt();
        }
    }
}

impl ThreadGroupWriteGuard<'_> {
    /// Causes the thread group to exit while already holding its write guard, consuming the
    /// guard before interrupting member tasks.
    ///
    /// If the thread group is `Running`, this transitions it to `Exiting(exit_status)`. If it is
    /// already `Exiting` (for example, while an exiting task is blocked in `PTRACE_EVENT_EXIT`),
    /// the existing [`ExitStatus`] is preserved while any remaining running member tasks are marked
    /// exiting, woken, and interrupted. If the thread group has already `Exited`, this is a no-op.
    ///
    /// Callers killing their own thread group should call [`ThreadGroup::kill()`] (or
    /// [`CurrentTask::kill_thread_group()`]) so `current_task` receives `PTRACE_EVENT_EXIT`.
    pub fn kill(self, exit_status: ExitStatus) {
        if !self.base.is_exited() {
            self.terminate_tasks(exit_status, /* excluded_tid = */ None);
        }
    }
}

/// Waits on a child or ptracee matching `selector` to exit or change state according to
/// `options`.
///
/// Returns:
/// - `Ok(Some(result))` when a matching child or tracee is waitable.
/// - `Ok(None)` on a non-blocking wait (`!options.block`, e.g. `WNOHANG`) when at least one
///   matching child or tracee exists, but none is currently waitable.
/// - `Err(ECHILD)` when no child or tracee matches `selector` and `options`.
/// - `Err(ERESTARTSYS)` when a blocking wait is interrupted by a signal.
pub fn wait_on_pid(
    current_task: &mut CurrentTask,
    selector: &ProcessSelector,
    options: &WaitingOptions,
) -> Result<Option<WaitResult>, Errno> {
    let kernel = Arc::clone(current_task.kernel());
    loop {
        let waiter = options.block.then(Waiter::new);
        {
            let mut pids = kernel.pids.lock();
            // Waits and notifies on a given task need to be done atomically
            // with respect to changes to the task's waitable state; otherwise,
            // we see missing notifications. We do that by holding the task lock.
            // This next line checks for waitable traces without holding the
            // task lock, because constructing WaitResult objects requires
            // holding all sorts of locks that are incompatible with holding the
            // task lock.  We therefore have to check to see if a tracee has
            // become waitable again, after we acquire the lock.
            if let Some(tracee) =
                current_task.ptrace().get_waitable_ptracee(selector, options, &mut pids)
            {
                return Ok(Some(tracee));
            }

            // We could be racing with `ptrace::do_attach()` here. Both the `lifecycle_waiters`
            // registration below and `do_attach()`'s `notify_child_status()` lock
            // `thread_group.write()`, so either:
            // a) `do_attach()`'s `notify_child_status()` locked it first, publishing
            //    `add_ptracee()` and the `ptracees` insertion before `get_ptracees_and()` below
            //    checks `has_ptracees()`, so `get_ptracees_and()` will see the newly attached
            //    tracee and register on its `tracer_waiters`.
            // b) `lifecycle_waiters` registration locked it first, in which case `do_attach()`'s
            //    `notify_child_status()` is guaranteed to see our registration and wake us up so
            //    we don't miss the wakeup.
            if let Some(waiter) = &waiter {
                current_task
                    .thread_group()
                    .write()
                    .lifecycle_waiters
                    .wait_async_value(waiter, ThreadGroupLifecycleWaitValue::ChildStatus);
            }

            let mut has_waitable_tracee = false;
            let mut has_any_tracee = false;
            current_task.ptrace().get_ptracees_and(
                selector,
                &mut |task: &Task, task_state: &TaskMutableState| {
                    if let Some(ptrace) = &task_state.ptrace {
                        has_any_tracee = true;
                        if let Some(waiter) = &waiter {
                            ptrace.tracer_waiters().wait_async(waiter);
                        }
                        if ptrace.is_waitable(task.load_stopped(), options) {
                            has_waitable_tracee = true;
                        }
                    }
                },
            );
            if has_waitable_tracee {
                continue;
            }

            {
                let mut thread_group = current_task.thread_group().write();

                if thread_group.zombie_ptracees.has_zombie_matching(selector) {
                    continue;
                }
                match thread_group.get_waitable_child(selector, options, &mut pids) {
                    WaitableChildResult::ReadyNow(child) => {
                        return Ok(Some(*child));
                    }
                    WaitableChildResult::ShouldWait => (),
                    WaitableChildResult::NoneFound => {
                        if !has_any_tracee {
                            return error!(ECHILD);
                        }
                    }
                }
            }
        }

        let Some(waiter) = waiter else {
            return Ok(None);
        };
        waiter.wait(current_task).map_eintr(|| errno!(ERESTARTSYS))?;
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::ptrace::{PtraceAttachType, Tracee, ptrace_attach, ptrace_dispatch, ptrace_traceme};
    use crate::signals::{dequeue_signal, send_signal};
    use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use crate::testing::*;
    use starnix_syscalls::SUCCESS;
    use starnix_uapi::signals::SIGTRAP;
    use starnix_uapi::user_address::{UserAddress, UserRef};
    use starnix_uapi::{
        __WALL, CLONE_PARENT, CLONE_SIGHAND, CLONE_THREAD, CLONE_VM, PTRACE_CONT,
        PTRACE_EVENT_EXIT, PTRACE_KILL, PTRACE_O_EXITKILL, PTRACE_O_TRACEEXIT, SI_TKILL, WEXITED,
        WNOHANG, WNOWAIT,
    };
    use std::sync::{Barrier, mpsc};

    #[::fuchsia::test]
    async fn test_setsid() {
        spawn_kernel_and_run(async |current_task| {
            fn get_process_group(task: &Task) -> Pid {
                task.thread_group().pgid()
            }
            assert_eq!(current_task.thread_group().setsid(), error!(EPERM));

            let child_task = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(get_process_group(&current_task), get_process_group(&child_task));

            let old_process_group = child_task.thread_group().pgid();
            assert_eq!(child_task.thread_group().setsid(), Ok(()));
            assert_eq!(child_task.thread_group().read().session, child_task.pid);
            let scope = RcuReadScope::new();
            assert!(
                !old_process_group
                    .pgid_thread_groups(&scope)
                    .any(|tg| Arc::ptr_eq(&tg, child_task.thread_group()))
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_exit_status() {
        spawn_kernel_and_run(async |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            child.thread_group().kill(ExitStatus::Exit(42), None);
            assert_eq!(child.exit_status(), Some(ExitStatus::Exit(42)));
            std::mem::drop(child);
            assert_eq!(
                current_task.thread_group().read().zombie_children[0].state.exit_status,
                ExitStatus::Exit(42)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_thread_group_lifecycle_transitions() {
        spawn_kernel_and_run(async |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let thread_group = child.thread_group().clone();

            // Initially Running.
            assert!(matches!(*thread_group.lifecycle_state(), ThreadGroupLifecycleState::Running));
            assert!(thread_group.is_running());
            assert!(!thread_group.is_exited());
            assert_eq!(thread_group.exit_status(), None);
            assert!(thread_group.zombie_state().is_none());

            // Transition to Exiting.
            thread_group.write().set_exiting(ExitStatus::Exit(42));
            assert!(matches!(
                *thread_group.lifecycle_state(),
                ThreadGroupLifecycleState::Exiting(ExitStatus::Exit(42))
            ));
            assert!(!thread_group.is_running());
            assert!(!thread_group.is_exited());
            assert_eq!(thread_group.exit_status(), Some(ExitStatus::Exit(42)));
            assert!(thread_group.zombie_state().is_none());

            // Calling set_exiting() again preserves the original exit status.
            thread_group.write().set_exiting(ExitStatus::Exit(99));
            assert_eq!(thread_group.exit_status(), Some(ExitStatus::Exit(42)));

            // Transition to Exited when the last task is removed.
            std::mem::drop(child);
            assert!(matches!(
                *thread_group.lifecycle_state(),
                ThreadGroupLifecycleState::Exited(_)
            ));
            assert!(!thread_group.is_running());
            assert!(thread_group.is_exited());
            assert_eq!(thread_group.exit_status(), Some(ExitStatus::Exit(42)));
            assert_eq!(
                thread_group.zombie_state().map(|state| state.exit_status),
                Some(ExitStatus::Exit(42))
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_kill_thread_group_when_already_exiting() {
        spawn_kernel_and_run(async |current_task| {
            let clone_thread_flags = (CLONE_THREAD | CLONE_SIGHAND | CLONE_VM) as u64;
            let mut leader = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let mut sibling = leader.clone_task_for_test(clone_thread_flags, None);

            // Simulate the thread group having already transitioned to `Exiting(42)` while a
            // sibling thread concurrently calls `kill_thread_group` (e.g. `exit_group(99)`).
            leader.thread_group().write().set_exiting(ExitStatus::Exit(42));
            sibling.kill_thread_group(ExitStatus::Exit(99));
            assert!(sibling.is_exitted());

            leader.kill_thread_group(ExitStatus::Exit(0));
            assert!(leader.is_exitted());
            std::mem::drop(sibling);
            std::mem::drop(leader);
            assert_eq!(
                current_task.thread_group().read().zombie_children[0].state.exit_status,
                ExitStatus::Exit(42)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_task_exit_status_while_thread_group_exiting() {
        spawn_kernel_and_run(async |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_task = child.task.clone();

            // Simulate the thread group transitioning to `Exiting(42)` while the task is still
            // unexited, as `current_task` is while stopped in `PTRACE_EVENT_EXIT`.
            child.thread_group().write().set_exiting(ExitStatus::Exit(42));
            assert!(!child_task.is_exitted());
            assert_eq!(child_task.exit_status(), None);

            // A task that exits without an individual exit status takes the thread group's.
            std::mem::drop(child);
            assert_eq!(
                child_task.zombie_state().map(|state| state.exit_status),
                Some(ExitStatus::Exit(42))
            );
            assert_eq!(child_task.exit_status(), Some(ExitStatus::Exit(42)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unblockable_signals_to_init_ignored() {
        spawn_kernel_and_run(async |current_task| {
            assert!(current_task.thread_group().is_init());

            for signal in [SIGKILL, SIGSTOP] {
                // Process-directed SIGKILL and SIGSTOP from userspace to init (PID 1) are ignored.
                assert_eq!(
                    current_task.thread_group().send_signal_unchecked(current_task, signal.into()),
                    Ok(())
                );
                assert!(current_task.thread_group().is_running());
                assert!(!current_task.is_exitted());
                assert_eq!(current_task.read().queued_signal_count_for_test(signal), 0);

                // Task-directed SIGKILL and SIGSTOP from userspace to init (PID 1) are also
                // ignored.
                let user_signal_info = SignalInfo::with_sender(
                    signal,
                    SI_TKILL,
                    SignalDetail::Kill {
                        pid: current_task.pid.clone(),
                        uid: current_task.current_creds().uid,
                    },
                    Some(current_task.weak_self.clone()),
                );
                assert_eq!(send_signal(current_task, user_signal_info), Ok(()));
                assert!(current_task.thread_group().is_running());
                assert!(!current_task.is_exitted());
                assert_eq!(current_task.read().queued_signal_count_for_test(signal), 0);
            }

            // Ptrace operations (`PTRACE_KILL`, `PTRACE_CONT` with `SIGKILL` or `SIGSTOP`, and
            // `PTRACE_O_EXITKILL` on tracer exit) send unforced signals and must not terminate or
            // stop `init`.
            let mut tracer = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(
                ptrace_attach(
                    &mut tracer,
                    &current_task.tid,
                    PtraceAttachType::Seize,
                    UserAddress::from(PTRACE_O_EXITKILL as u64),
                ),
                Ok(SUCCESS)
            );

            for signal in [SIGKILL, SIGSTOP] {
                // Place `init` into a ptrace stop so `PTRACE_KILL` and `PTRACE_CONT` are accepted.
                current_task.write().set_stopped(
                    StopState::SignalDeliveryStopping,
                    Some(SignalInfo::kernel(SIGSTOP)),
                    None,
                    None,
                );
                current_task.write().set_stopped(
                    StopState::SignalDeliveryStopped,
                    None,
                    None,
                    None,
                );

                if signal == SIGKILL {
                    assert_eq!(
                        ptrace_dispatch(
                            Tracee::new(&mut tracer, &current_task.tid)
                                .expect("tracer is attached"),
                            PTRACE_KILL,
                            UserAddress::NULL,
                            UserAddress::NULL,
                        ),
                        Ok(SUCCESS)
                    );
                    assert!(current_task.thread_group().is_running());
                    assert!(!current_task.is_exitted());
                }

                // `PTRACE_KILL` does not wake the tracee; resume via `PTRACE_CONT` with `signal`
                // and verify `init` ignores it while waking from the ptrace stop.
                assert_eq!(
                    ptrace_dispatch(
                        Tracee::new(&mut tracer, &current_task.tid).expect("tracer is attached"),
                        PTRACE_CONT,
                        UserAddress::NULL,
                        UserAddress::from(signal.number() as u64),
                    ),
                    Ok(SUCCESS)
                );
                assert!(current_task.thread_group().is_running());
                assert!(!current_task.is_exitted());
                assert_eq!(current_task.load_stopped(), StopState::Waking);
                assert_eq!(current_task.read().queued_signal_count_for_test(signal), 0);
            }

            // When `init` is ptraced, `SIGSTOP` is still queued so the tracer can observe
            // signal-delivery-stop, and is ignored if delivered after detach.
            current_task.write().set_stopped(StopState::Awake, None, None, None);
            current_task.thread_group().set_stopped(StopState::Awake, None);
            assert_eq!(
                current_task.thread_group().send_signal_unchecked(current_task, SIGSTOP.into()),
                Ok(())
            );
            assert!(current_task.thread_group().has_signal_queued(SIGSTOP));
            dequeue_signal(current_task);
            assert_eq!(current_task.load_stopped(), StopState::SignalDeliveryStopping);
            current_task.write().set_stopped(StopState::Awake, None, None, None);

            assert_eq!(send_signal(current_task, SignalInfo::kernel(SIGSTOP)), Ok(()));
            assert_eq!(current_task.read().queued_signal_count_for_test(SIGSTOP), 1);

            // Dropping the tracer triggers `detach_ptracees` with `PTRACE_O_EXITKILL`, which must
            // also not terminate `init`.
            std::mem::drop(tracer);
            assert!(current_task.thread_group().is_running());
            assert!(!current_task.is_exitted());
            assert_eq!(current_task.read().queued_signal_count_for_test(SIGKILL), 0);

            // Dequeuing the `SIGSTOP` that was queued while ptraced now goes through
            // `deliver_signal`, which ignores it for `init`.
            dequeue_signal(current_task);
            assert_eq!(current_task.read().queued_signal_count_for_test(SIGSTOP), 0);
            assert_eq!(current_task.thread_group().load_stopped(), StopState::Awake);
            assert!(current_task.thread_group().is_running());
            assert!(!current_task.is_exitted());

            // Forced kernel SIGKILL (such as during container shutdown) is honored by `init`.
            current_task.thread_group().write().send_signal(SignalInfo::forced(SIGKILL));
            assert!(!current_task.thread_group().is_running());
            assert!(current_task.is_exitted());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sigkill_fast_path_exiting() {
        spawn_kernel_and_run(async |current_task| {
            let clone_thread_flags = (CLONE_THREAD | CLONE_SIGHAND | CLONE_VM) as u64;

            // Process-directed SIGKILL synchronously transitions the thread group and all tasks.
            let process_killed_leader = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let process_killed_thread =
                process_killed_leader.clone_task_for_test(clone_thread_flags, None);
            assert!(process_killed_leader.thread_group().is_running());
            assert!(!process_killed_leader.is_exitted());
            assert!(!process_killed_thread.is_exitted());

            assert_eq!(
                process_killed_leader
                    .thread_group()
                    .send_signal_unchecked(current_task, SIGKILL.into()),
                Ok(())
            );
            assert!(!process_killed_leader.thread_group().is_running());
            assert!(process_killed_leader.is_exitted());
            assert!(process_killed_thread.is_exitted());
            std::mem::drop(process_killed_thread);
            std::mem::drop(process_killed_leader);

            // Task-directed SIGKILL also synchronously transitions the thread group and all tasks.
            let task_killed_leader = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let task_killed_thread =
                task_killed_leader.clone_task_for_test(clone_thread_flags, None);
            let task_sigkill_info = SignalInfo::with_sender(
                SIGKILL,
                SI_TKILL,
                SignalDetail::Kill {
                    pid: current_task.pid.clone(),
                    uid: current_task.current_creds().uid,
                },
                Some(current_task.weak_self.clone()),
            );
            assert_eq!(send_signal(&task_killed_thread, task_sigkill_info), Ok(()));
            assert!(!task_killed_leader.thread_group().is_running());
            assert!(task_killed_leader.is_exitted());
            assert!(task_killed_thread.is_exitted());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sigkill_does_not_override_last_thread_exit_status() {
        spawn_kernel_and_run(async |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_tg = Arc::clone(child.thread_group());

            child_tg.mark_task_exiting(&child, ExitStatus::Exit(0));
            assert_eq!(
                *child_tg.lifecycle_state(),
                ThreadGroupLifecycleState::Exiting(ExitStatus::Exit(0))
            );

            assert_eq!(child_tg.send_signal_unchecked(current_task, SIGKILL.into()), Ok(()));
            assert_eq!(
                *child_tg.lifecycle_state(),
                ThreadGroupLifecycleState::Exiting(ExitStatus::Exit(0))
            );
            assert_eq!(child_tg.exit_status(), Some(ExitStatus::Exit(0)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sigkill_overrides_non_last_thread_exit_status() {
        spawn_kernel_and_run(async |current_task| {
            let clone_thread_flags = (CLONE_THREAD | CLONE_SIGHAND | CLONE_VM) as u64;
            let leader = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let sibling = leader.clone_task_for_test(clone_thread_flags, None);
            let child_tg = Arc::clone(leader.thread_group());

            // Exiting only the leader while another thread is still running must keep the
            // thread group running so a subsequent SIGKILL terminates the process.
            child_tg.mark_task_exiting(&leader, ExitStatus::Exit(0));
            assert!(child_tg.is_running());
            assert!(leader.is_exitted());
            assert!(!sibling.is_exitted());

            assert_eq!(child_tg.send_signal_unchecked(current_task, SIGKILL.into()), Ok(()));
            assert_eq!(
                *child_tg.lifecycle_state(),
                ThreadGroupLifecycleState::Exiting(ExitStatus::Kill(SIGKILL))
            );
            assert!(sibling.is_exitted());
            std::mem::drop(sibling);
            std::mem::drop(leader);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sigkill_does_not_override_multithreaded_last_thread_exit_status() {
        spawn_kernel_and_run(async |current_task| {
            let clone_thread_flags = (CLONE_THREAD | CLONE_SIGHAND | CLONE_VM) as u64;
            let leader = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let sibling = leader.clone_task_for_test(clone_thread_flags, None);
            let child_tg = Arc::clone(leader.thread_group());

            // Mark the leader exiting while keeping it in `tasks`, then exit the remaining
            // sibling. Once no running tasks remain, the thread group must transition to `Exiting`
            // and resist a subsequent SIGKILL.
            assert!(child_tg.read().has_other_running_tasks(&leader));
            child_tg.mark_task_exiting(&leader, ExitStatus::Exit(1));
            assert!(child_tg.is_running());
            assert_eq!(child_tg.read().tasks_count(), 2);
            assert!(!child_tg.read().has_other_running_tasks(&sibling));

            child_tg.mark_task_exiting(&sibling, ExitStatus::Exit(42));
            assert_eq!(
                *child_tg.lifecycle_state(),
                ThreadGroupLifecycleState::Exiting(ExitStatus::Exit(42))
            );

            assert_eq!(child_tg.send_signal_unchecked(current_task, SIGKILL.into()), Ok(()));
            assert_eq!(
                *child_tg.lifecycle_state(),
                ThreadGroupLifecycleState::Exiting(ExitStatus::Exit(42))
            );
            assert_eq!(child_tg.exit_status(), Some(ExitStatus::Exit(42)));
            std::mem::drop(sibling);
            std::mem::drop(leader);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_setgpid() {
        spawn_kernel_and_run(async |current_task| {
            assert_eq!(current_task.thread_group().setsid(), error!(EPERM));

            let child_task1 = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_task2 = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let execd_child_task = current_task.clone_task_for_test(0, Some(SIGCHLD));
            execd_child_task.thread_group().write().did_exec = true;
            let other_session_child_task = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(other_session_child_task.thread_group().setsid(), Ok(()));

            assert_eq!(
                child_task1.thread_group().setpgid(&current_task, &current_task, &current_task.pid),
                error!(ESRCH)
            );
            assert_eq!(
                current_task.thread_group().setpgid(
                    &current_task,
                    &execd_child_task,
                    &execd_child_task.pid
                ),
                error!(EACCES)
            );
            assert_eq!(
                current_task.thread_group().setpgid(
                    &current_task,
                    &current_task,
                    &current_task.pid
                ),
                error!(EPERM)
            );
            assert_eq!(
                current_task.thread_group().setpgid(
                    &current_task,
                    &other_session_child_task,
                    &other_session_child_task.pid
                ),
                error!(EPERM)
            );
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child_task1, &child_task2.pid),
                error!(EPERM)
            );
            assert_eq!(
                current_task.thread_group().setpgid(
                    &current_task,
                    &child_task1,
                    &other_session_child_task.pid
                ),
                error!(EPERM)
            );

            assert_eq!(
                child_task1.thread_group().setpgid(&current_task, &child_task1, &child_task1.pid),
                Ok(())
            );
            assert_eq!(child_task1.thread_group().read().session, current_task.tid);
            assert_eq!(child_task1.thread_group().pgid(), child_task1.tid);

            let old_process_group = child_task2.thread_group().pgid();
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child_task2, &child_task1.pid),
                Ok(())
            );
            assert_eq!(child_task2.thread_group().pgid(), child_task1.tid);
            let scope = RcuReadScope::new();
            assert!(
                !old_process_group
                    .pgid_thread_groups(&scope)
                    .any(|tg| Arc::ptr_eq(&tg, child_task2.thread_group()))
            );

            let child_task3 = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(
                child_task3.thread_group().setpgid(&current_task, &child_task3, &child_task3.pid),
                Ok(())
            );
            // Move child_task1 to child_task3's process group.
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child_task1, &child_task3.pid),
                Ok(())
            );
            assert_eq!(child_task1.thread_group().pgid(), child_task3.tid);

            // Rejoin child_task1's original process group (which still contains child_task2).
            assert_eq!(
                child_task1.thread_group().setpgid(&current_task, &child_task1, &child_task1.pid),
                Ok(())
            );
            assert_eq!(child_task1.thread_group().pgid(), child_task1.tid);
            let pg1 = child_task1.thread_group().pgid();
            let pg2 = child_task2.thread_group().pgid();
            assert_eq!(pg1, pg2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_adopt_children() {
        spawn_kernel_and_run(async |current_task| {
            let task1 = current_task.clone_task_for_test(0, None);
            let task2 = task1.clone_task_for_test(0, None);
            let task3 = task2.clone_task_for_test(0, None);

            assert_eq!(task3.thread_group().read().get_ppid(), task2.tid.id);
            assert!(current_task.thread_group().read().children.contains(&task1.pid));
            assert!(task1.thread_group().read().children.contains(&task2.pid));
            assert!(task2.thread_group().read().children.contains(&task3.pid));

            task2.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(task2);

            // Task3 parent should be current_task.
            assert_eq!(task3.thread_group().read().get_ppid(), current_task.tid.id);
            assert!(current_task.thread_group().read().children.contains(&task3.pid));
            assert!(!task1.thread_group().read().children.contains(&task3.pid));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_thread_group_children_lifecycle() {
        spawn_kernel_and_run(async |current_task| {
            let child1 = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child2 = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child1_pid = child1.pid.clone();
            let child2_pid = child2.pid.clone();

            assert!(current_task.thread_group().read().children.contains(&child1_pid));
            assert!(current_task.thread_group().read().children.contains(&child2_pid));

            let children_pids: HashSet<Pid> =
                current_task.thread_group().read().children().map(|tg| tg.leader.clone()).collect();
            assert!(children_pids.contains(&child1_pid));
            assert!(children_pids.contains(&child2_pid));

            child1.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(child1);

            assert!(child1_pid.get_thread_group().is_err());
            assert!(!current_task.thread_group().read().children.contains(&child1_pid));
            assert!(current_task.thread_group().read().children.contains(&child2_pid));
            let children_pids: HashSet<Pid> =
                current_task.thread_group().read().children().map(|tg| tg.leader.clone()).collect();
            assert!(!children_pids.contains(&child1_pid));
            assert!(children_pids.contains(&child2_pid));

            child2.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(child2);

            assert!(child2_pid.get_thread_group().is_err());
            assert!(current_task.thread_group().read().children.is_empty());
            assert_eq!(current_task.thread_group().read().children().count(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ptrace_unspawned_child_drop() {
        spawn_kernel_and_run(async |current_task| {
            let mut child = create_task(current_task.kernel(), "tracee");
            let child_pid = child.pid.clone();
            assert!(current_task.thread_group().read().children.contains(&child_pid));

            assert_eq!(ptrace_traceme(&mut child), Ok(SUCCESS));
            child.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(child);

            assert!(!current_task.thread_group().read().children.contains(&child_pid));
            assert!(current_task.thread_group().read().zombie_children.is_empty());

            // Also verify the case where an unspawned non-leader thread in a multi-threaded child
            // (`tracee.tid != tracee.pid`) is traced by its parent and exits last.
            let child_leader = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child_leader.pid.clone();
            let mut child_thread: AutoReleasableTask = child_leader
                .clone_task(
                    (CLONE_THREAD | CLONE_SIGHAND | CLONE_VM) as u64,
                    None,
                    UserRef::default(),
                    UserRef::default(),
                    UserRef::default(),
                )
                .expect("failed to create thread")
                .into();
            assert_ne!(child_thread.tid, child_pid);
            assert_eq!(child_thread.pid, child_pid);
            assert!(current_task.thread_group().read().children.contains(&child_pid));

            // Exit the leader thread first so `child_thread` is the last task in the thread group.
            child_leader.write().set_exiting(ExitStatus::Exit(0));
            std::mem::drop(child_leader);
            assert!(current_task.thread_group().read().children.contains(&child_pid));

            assert_eq!(ptrace_traceme(&mut child_thread), Ok(SUCCESS));
            child_thread.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(child_thread);

            assert!(!current_task.thread_group().read().children.contains(&child_pid));
            assert!(current_task.thread_group().read().zombie_children.is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_getppid_after_self_and_parent_exit() {
        spawn_kernel_and_run(async |current_task| {
            let task1 = current_task.clone_task_for_test(0, None);
            let task2 = task1.clone_task_for_test(0, None);

            // Take strong references to the ThreadGroups.
            let tg1 = task1.thread_group().clone();
            let tg2 = task2.thread_group().clone();

            assert_eq!(tg1.read().get_ppid(), current_task.tid.id);
            assert_eq!(tg2.read().get_ppid(), task1.tid.id);

            // Exit `task2` first, so that when `task1` exits, it will not be reparented to init.
            tg2.kill(ExitStatus::Exit(0), None);
            std::mem::drop(task2);

            // Exit `task1`, and drop the task and ThreadGroup.
            tg1.kill(ExitStatus::Exit(0), None);
            std::mem::drop(task1);
            std::mem::drop(tg1);

            // It should still be valid to call `get_ppid()` on `tg2`, though is parent ThreadGroup
            // no longer exists.
            let _ = tg2.read().get_ppid();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_thread_group_rcu_links_and_adapters() {
        spawn_kernel_and_run(async |current_task| {
            let scope = RcuReadScope::new();
            let tg = current_task.thread_group();
            let node_ptr = tg.pgrp_node.read(&scope);
            assert!(!node_ptr.is_null());
            let link_ptr = ThreadGroupLinkAdapter::to_link(node_ptr);
            assert_eq!(ThreadGroupLinkAdapter::from_link(link_ptr).as_ptr(), node_ptr.as_ptr());

            let init_pid = current_task.pid.clone();

            assert!(init_pid.is_process_group(&scope));
            assert!(init_pid.is_session(&scope));
            assert_eq!(init_pid.pgid_thread_groups(&scope).count(), 1);
            assert_eq!(init_pid.sid_thread_groups(&scope).count(), 1);

            let child = current_task.clone_task_for_test(0, None);
            assert_eq!(init_pid.pgid_thread_groups(&scope).count(), 2);
            assert_eq!(init_pid.sid_thread_groups(&scope).count(), 2);

            // Moving `child` into its own process group within the same session updates PGID
            // membership without detaching SID membership.
            child
                .thread_group()
                .setpgid(&current_task, &child, &child.pid)
                .expect("setpgid failed");
            assert_eq!(init_pid.pgid_thread_groups(&scope).count(), 1);
            assert_eq!(init_pid.sid_thread_groups(&scope).count(), 2);
            assert!(child.pid.is_process_group(&scope));
            assert!(!child.pid.is_session(&scope));
            assert_eq!(child.pid.pgid_thread_groups(&scope).count(), 1);

            // Move `child` back to `init_pid`'s process group so `setsid()` succeeds.
            child
                .thread_group()
                .setpgid(&current_task, &child, &init_pid)
                .expect("setpgid back to init failed");
            assert_eq!(init_pid.pgid_thread_groups(&scope).count(), 2);
            assert_eq!(init_pid.sid_thread_groups(&scope).count(), 2);

            child.thread_group().setsid().expect("setsid failed");
            assert_eq!(init_pid.pgid_thread_groups(&scope).count(), 1);
            assert_eq!(init_pid.sid_thread_groups(&scope).count(), 1);
            assert!(child.pid.is_process_group(&scope));
            assert!(child.pid.is_session(&scope));
            assert_eq!(child.pid.pgid_thread_groups(&scope).count(), 1);
            assert_eq!(child.pid.sid_thread_groups(&scope).count(), 1);

            // Clone a grandchild in `child`'s session, then exit and reap `child` (the session
            // leader). Calling `setpgid` on `grandchild` within that session must retain `child`'s
            // session `PidEntry` in `PidTable`.
            let grandchild = child.clone_task_for_test(0, None);
            let child_pid = child.pid.clone();
            child.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(child);
            {
                let mut pids = current_task.kernel().pids.lock();
                for zombie in current_task.thread_group().write().zombie_children.drain(..) {
                    zombie.release(&mut pids);
                }
            }
            assert!(child_pid.get_process().is_none());
            assert!(current_task.kernel().pids.get(child_pid.id).is_ok());

            grandchild
                .thread_group()
                .setpgid(&grandchild, &grandchild, &grandchild.pid)
                .expect("grandchild setpgid failed");
            assert!(!child_pid.is_process_group(&scope));
            assert!(child_pid.is_session(&scope));
            assert!(current_task.kernel().pids.get(child_pid.id).is_ok());
            assert!(grandchild.pid.is_process_group(&scope));

            grandchild.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(grandchild);
            {
                let mut pids = current_task.kernel().pids.lock();
                for zombie in current_task.thread_group().write().zombie_children.drain(..) {
                    zombie.release(&mut pids);
                }
            }

            assert!(!child_pid.is_process_group(&scope));
            assert!(!child_pid.is_session(&scope));
            assert!(current_task.kernel().pids.get(child_pid.id).is_err());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_orphaned_pgrp_signals_stopped_jobs() {
        spawn_kernel_and_run(async |init| {
            // 1. Exiting a job-controlling parent orphans the child's process group and sends
            // SIGHUP + SIGCONT to stopped jobs via `kill_orphaned_pgrp`.
            let parent = init.clone_task_for_test(0, Some(SIGCHLD));
            parent.thread_group().setsid().expect("setsid");
            let child = parent.clone_task_for_test(0, Some(SIGCHLD));
            child.thread_group().setpgid(&child, &child, &child.pid).expect("setpgid");

            child.thread_group().set_stopped(StopState::GroupStopped, None);
            assert_eq!(child.thread_group().load_stopped(), StopState::GroupStopped);
            assert!(!child.read().has_signal_pending(SIGHUP));

            parent.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(parent);

            assert!(child.read().has_signal_pending(SIGHUP));
            assert_ne!(child.thread_group().load_stopped(), StopState::GroupStopped);

            child.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(child);

            // 2. A parent leaving the session via `setsid` orphans its child's process group and
            // sends SIGHUP + SIGCONT to stopped jobs via `check_orphaned_pgrp`.
            let session_leader = init.clone_task_for_test(0, Some(SIGCHLD));
            session_leader.thread_group().setsid().expect("setsid");
            let middle = session_leader.clone_task_for_test(0, Some(SIGCHLD));
            let leaf = middle.clone_task_for_test(0, Some(SIGCHLD));
            leaf.thread_group().setpgid(&leaf, &leaf, &leaf.pid).expect("setpgid");

            leaf.thread_group().set_stopped(StopState::GroupStopped, None);
            assert_eq!(leaf.thread_group().load_stopped(), StopState::GroupStopped);
            assert!(!leaf.read().has_signal_pending(SIGHUP));

            middle.thread_group().setsid().expect("middle setsid");

            assert!(leaf.read().has_signal_pending(SIGHUP));
            assert_ne!(leaf.thread_group().load_stopped(), StopState::GroupStopped);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_setpgid_multithreaded_task_migration() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // Spawn a child process (thread group leader) and a secondary thread.
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.get_pid();
            let child_thread = child.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );

            let old_pgid_entry = kernel.pids.get(current_task.get_pid()).unwrap();
            let scope = RcuReadScope::new();

            // Verify child thread group starts in current_task's process group.
            let initial_members: Vec<_> =
                old_pgid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert!(initial_members.contains(&child_pid));

            // Move the multithreaded child process to its own process group (PGID = child.pid).
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child, &child.pid),
                Ok(())
            );

            // Verify child thread group was removed from the old process group.
            let old_members: Vec<_> =
                old_pgid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert!(!old_members.contains(&child_pid));

            // Verify child thread group and all its threads observe the new process group.
            let new_pgid_entry = kernel.pids.get(child_pid).unwrap();
            let new_members: Vec<_> =
                new_pgid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert_eq!(new_members, vec![child_pid]);
            assert_eq!(child_thread.thread_group().pgid(), child.pid);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_setsid_multithreaded_task_migration() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // Spawn a child process (thread group leader) and a secondary thread.
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.get_pid();
            let child_thread = child.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );

            let old_sid_entry = kernel.pids.get(current_task.get_pid()).unwrap();
            let scope = RcuReadScope::new();

            // Verify child thread group starts in parent's session.
            let initial_sid_members: Vec<_> =
                old_sid_entry.sid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert!(initial_sid_members.contains(&child_pid));

            // Call setsid on the multithreaded child thread group.
            assert_eq!(child.thread_group().setsid(), Ok(()));

            // Verify child thread group was removed from the parent's session.
            let old_sid_members: Vec<_> =
                old_sid_entry.sid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert!(!old_sid_members.contains(&child_pid));

            // Verify child thread group is attached to the new session and process group.
            let new_pid_entry = kernel.pids.get(child_pid).unwrap();
            let new_sid_members: Vec<_> =
                new_pid_entry.sid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert_eq!(new_sid_members, vec![child_pid]);

            let new_pgid_members: Vec<_> =
                new_pid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert_eq!(new_pgid_members, vec![child_pid]);
            assert_eq!(child_thread.thread_group().read().session, child.pid);
            assert_eq!(child_thread.thread_group().pgid(), child.pid);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_orphaned_pgrp_detection_and_signaling() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // Spawn a parent process (PID 2 != 1) so it is not treated as init.
            let parent_proc = current_task.clone_task_for_test(0, Some(SIGCHLD));

            // Spawn a child process from parent_proc and move to a new process group.
            let child = parent_proc.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(
                parent_proc.thread_group().setpgid(&parent_proc, &child, &child.pid),
                Ok(())
            );

            let child_pgid_entry = kernel.pids.get(child.get_pid()).unwrap();
            let scope = RcuReadScope::new();

            // Child's parent is parent_proc (PID != 1), which is in the same session but outside the group.
            // Therefore, the group is not orphaned.
            assert!(!child_pgid_entry.will_become_orphaned_pgrp(&scope, None));

            // If parent_proc is ignored (as if exiting), the child group becomes orphaned.
            assert!(
                child_pgid_entry
                    .will_become_orphaned_pgrp(&scope, Some(parent_proc.thread_group()))
            );

            // Verify has_stopped_jobs is initially false.
            assert!(!child_pgid_entry.has_stopped_jobs(&scope));

            // Set stopped state on child thread group.
            child.thread_group().set_stopped(StopState::GroupStopped, None);
            assert!(child_pgid_entry.has_stopped_jobs(&scope));

            // Verify kill_orphaned_pgrp delivers SIGHUP and SIGCONT.
            {
                let pids = kernel.pids.lock();
                child.thread_group().kill_orphaned_pgrp(
                    &pids,
                    Some(parent_proc.thread_group()),
                    Some(parent_proc.thread_group()),
                );
            }
            assert!(child.thread_group().has_signal_queued(SIGHUP));
            assert!(child.thread_group().has_signal_queued(SIGCONT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_setsid_rejected_on_process_group_leader() {
        spawn_kernel_and_run(async |current_task| {
            // PID 1 is already a session and process group leader.
            assert_eq!(current_task.thread_group().setsid(), error!(EPERM));

            // Spawn child 1.
            let child1 = current_task.clone_task_for_test(0, Some(SIGCHLD));

            // Move child 1 to its own process group (becomes process group leader).
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child1, &child1.pid),
                Ok(())
            );
            assert_eq!(child1.thread_group().pgid(), child1.tid);

            // setsid on process group leader must be rejected with EPERM.
            assert_eq!(child1.thread_group().setsid(), error!(EPERM));

            // Spawn child 2 in the same process group as child 1.
            let child2 = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child2, &child1.pid),
                Ok(())
            );
            // Child 2 is a member but not the leader of child 1's process group.
            assert_eq!(child2.thread_group().pgid(), child1.tid);

            // Child 2 is not a process group leader, so setsid must succeed.
            assert_eq!(child2.thread_group().setsid(), Ok(()));
            assert_eq!(child2.thread_group().pgid(), child2.tid);
            assert_eq!(child2.thread_group().read().session, child2.tid);

            // Child 2 is now a process group leader; subsequent setsid must fail with EPERM.
            assert_eq!(child2.thread_group().setsid(), error!(EPERM));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_setpgid_many_threads_stress_and_teardown() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // Spawn child process leader and 7 worker threads (8 threads total).
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.get_pid();
            let mut thread_tasks = vec![];
            for _ in 0..7 {
                let thread = child.clone_task_for_test(
                    (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                    Some(SIGCHLD),
                );
                thread_tasks.push(thread);
            }
            assert_eq!(child.thread_group().read().tasks_count(), 8);

            let old_pgid_entry = kernel.pids.get(current_task.get_pid()).unwrap();
            let scope = RcuReadScope::new();

            // Child thread group initially belongs to current_task's process group.
            let initial_members: Vec<_> =
                old_pgid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert!(initial_members.contains(&child_pid));

            // Move entire child thread group to its own process group.
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child, &child.pid),
                Ok(())
            );

            // Verify child thread group left the old process group and joined the new one once.
            let old_members_after: Vec<_> =
                old_pgid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert!(!old_members_after.contains(&child_pid));

            let new_pgid_entry = kernel.pids.get(child_pid).unwrap();
            let new_members: Vec<_> =
                new_pgid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert_eq!(new_members, vec![child_pid]);

            // Spawn another child process to act as target process group.
            let target_child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(
                current_task.thread_group().setpgid(
                    &current_task,
                    &target_child,
                    &target_child.pid
                ),
                Ok(())
            );

            // Migrate multithreaded child process to target_child's process group.
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child, &target_child.pid),
                Ok(())
            );

            // Verify child's vacated PGID list is empty.
            assert_eq!(new_pgid_entry.pgid_thread_groups(&scope).count(), 0);

            // Verify target PGID list contains target_child and child thread groups.
            let target_pgid_entry = kernel.pids.get(target_child.get_pid()).unwrap();
            let target_members: Vec<_> =
                target_pgid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert_eq!(target_members.len(), 2);
            assert!(target_members.contains(&child_pid));
            assert!(target_members.contains(&target_child.get_pid()));

            // Dropping worker threads one by one keeps child's thread group attached while its leader lives.
            for thread in thread_tasks {
                drop(thread);
                let updated_members: Vec<_> =
                    target_pgid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
                assert_eq!(updated_members.len(), 2);
                assert!(updated_members.contains(&child_pid));
            }

            // Dropping the final task in child detaches its thread group, leaving target_child.
            child.thread_group().kill(ExitStatus::Exit(0), None);
            drop(child);
            let remaining_members: Vec<_> =
                target_pgid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert_eq!(remaining_members, vec![target_child.get_pid()]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_multi_process_orphan_detection_and_signaling() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // Session leader P (PID 2 != 1).
            let leader = current_task.clone_task_for_test(0, Some(SIGCHLD));

            // C1 is child of leader.
            let c1 = leader.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(leader.thread_group().setpgid(&leader, &c1, &c1.pid), Ok(()));
            let c1_pid = c1.get_pid();
            let c1_pgid_entry = kernel.pids.get(c1_pid).unwrap();

            // C2 is also child of leader, moved into C1's process group.
            let c2 = leader.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(leader.thread_group().setpgid(&leader, &c2, &c1.pid), Ok(()));

            // C3 is child of C1, moved into C1's process group.
            let c3 = c1.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(c1.thread_group().setpgid(&c1, &c3, &c1.pid), Ok(()));

            let scope = RcuReadScope::new();

            // While leader is alive: C1 and C2 have parent `leader` (same session, outside PGID).
            // Group is not orphaned.
            assert!(!c1_pgid_entry.will_become_orphaned_pgrp(&scope, None));

            // Mark C1 as stopped. C2 and C3 remain running.
            c1.thread_group().set_stopped(StopState::GroupStopped, None);
            assert!(c1_pgid_entry.has_stopped_jobs(&scope));

            // When leader exits (ignored_tg = leader.thread_group()):
            // Neither C1 nor C2 nor C3 has a living parent in the session outside the group.
            assert!(c1_pgid_entry.will_become_orphaned_pgrp(&scope, Some(leader.thread_group())));

            // Trigger orphan killing as occurs during leader exit.
            {
                let pids = kernel.pids.lock();
                c1.thread_group().kill_orphaned_pgrp(
                    &pids,
                    Some(leader.thread_group()),
                    Some(leader.thread_group()),
                );
            }

            // Verify all member processes in the group received SIGHUP and SIGCONT.
            assert!(c1.thread_group().has_signal_queued(SIGHUP));
            assert!(c1.thread_group().has_signal_queued(SIGCONT));
            assert!(c2.thread_group().has_signal_queued(SIGHUP));
            assert!(c2.thread_group().has_signal_queued(SIGCONT));
            assert!(c3.thread_group().has_signal_queued(SIGHUP));
            assert!(c3.thread_group().has_signal_queued(SIGCONT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_orphan_prevented_by_sibling_external_parent() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // Session leader P (PID 2 != 1).
            let leader = current_task.clone_task_for_test(0, Some(SIGCHLD));

            // External parent P2 in same session, but different PGID.
            let p2 = leader.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(leader.thread_group().setpgid(&leader, &p2, &p2.pid), Ok(()));

            // C1 is child of leader, in PGID = C1's PID.
            let c1 = leader.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(leader.thread_group().setpgid(&leader, &c1, &c1.pid), Ok(()));
            let c1_pid = c1.get_pid();
            let c1_pgid_entry = kernel.pids.get(c1_pid).unwrap();

            // C2 is child of P2, but moved into C1's process group.
            let c2 = p2.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(p2.thread_group().setpgid(&p2, &c2, &c1.pid), Ok(()));

            let scope = RcuReadScope::new();

            // Mark C1 as stopped.
            c1.thread_group().set_stopped(StopState::GroupStopped, None);

            // Simulate leader exiting (ignored_tg = leader.thread_group()).
            // C1's parent is leader (exiting).
            // C2 is in the process group, and C2's parent is P2 (running, same session, outside PGID).
            // Therefore, C1's process group is not orphaned even though leader exited.
            assert!(!c1_pgid_entry.will_become_orphaned_pgrp(&scope, Some(leader.thread_group())));

            // If kill_orphaned_pgrp is invoked with leader, no signals should be queued.
            {
                let pids = kernel.pids.lock();
                c1.thread_group().kill_orphaned_pgrp(
                    &pids,
                    Some(leader.thread_group()),
                    Some(leader.thread_group()),
                );
            }
            assert!(!c1.thread_group().has_signal_queued(SIGHUP));
            assert!(!c2.thread_group().has_signal_queued(SIGHUP));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_setpgid_vacated_group_orphaned_and_signaled() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // Leader P (PID 2 != 1).
            let leader = current_task.clone_task_for_test(0, Some(SIGCHLD));

            // Child 1 in new process group PGID = C1's PID.
            let c1 = leader.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(leader.thread_group().setpgid(&leader, &c1, &c1.pid), Ok(()));
            let c1_pid = c1.get_pid();

            // Child 2 joined to C1's process group.
            let c2 = leader.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(leader.thread_group().setpgid(&leader, &c2, &c1.pid), Ok(()));

            // Mark C1 as stopped.
            c1.thread_group().set_stopped(StopState::GroupStopped, None);

            // Set C1's parent to None (as if C1 was reparented to init) and remove C1 from leader's children.
            leader.thread_group().write().children.remove(&c1.tid);
            c1.thread_group().write().parent = None;

            let scope = RcuReadScope::new();
            let c1_pgid_entry = kernel.pids.get(c1_pid).unwrap();

            // Because C2 is in C1's process group and C2's parent is leader (outside group),
            // C1's process group is not orphaned yet.
            assert!(!c1_pgid_entry.will_become_orphaned_pgrp(&scope, None));

            // Move C2 out of C1's process group into its own group.
            assert_eq!(leader.thread_group().setpgid(&leader, &c2, &c2.pid), Ok(()));

            // C1's process group now contains only C1 (whose parent is None/init).
            // Moving C2 out vacated the group's external parent link.
            // C1 was stopped, so C1's process group should now have received SIGHUP and SIGCONT.
            assert!(c1.thread_group().has_signal_queued(SIGHUP));
            assert!(c1.thread_group().has_signal_queued(SIGCONT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_lifecycle_stress_concurrent_rcu_traversal() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // Spawn child process leader in its own session and process group.
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            child.thread_group().setsid().expect("setsid");
            let child_pid = child.get_pid();

            let pgid_entry = kernel.pids.get(child_pid).unwrap();
            let running = Arc::new(AtomicBool::new(true));

            // Background reader 1: iterates pgid_thread_groups and dereferences member groups.
            let r1_entry = pgid_entry.clone();
            let r1_running = Arc::clone(&running);
            let reader1 = std::thread::spawn(move || {
                while r1_running.load(Ordering::Relaxed) {
                    let scope = RcuReadScope::new();
                    let mut count = 0;
                    for tg in r1_entry.pgid_thread_groups(&scope) {
                        count += 1;
                        let _pid = tg.leader.id;
                        let _is_running = tg.is_running();
                        assert!(count <= 20, "Cycle or unexpected count in pgid_thread_groups");
                    }
                }
            });

            // Background reader 2: iterates sid_thread_groups and dereferences member groups.
            let r2_entry = pgid_entry.clone();
            let r2_running = Arc::clone(&running);
            let reader2 = std::thread::spawn(move || {
                while r2_running.load(Ordering::Relaxed) {
                    let scope = RcuReadScope::new();
                    let mut count = 0;
                    for tg in r2_entry.sid_thread_groups(&scope) {
                        count += 1;
                        let _pid = tg.leader.id;
                        let _is_running = tg.is_running();
                        assert!(count <= 20, "Cycle or unexpected count in sid_thread_groups");
                    }
                }
            });

            // Background reader 3: repeatedly evaluates orphan status and stopped jobs.
            let r3_entry = pgid_entry.clone();
            let r3_running = Arc::clone(&running);
            let reader3 = std::thread::spawn(move || {
                while r3_running.load(Ordering::Relaxed) {
                    let scope = RcuReadScope::new();
                    let _orphaned = r3_entry.will_become_orphaned_pgrp(&scope, None);
                    let _has_stopped = r3_entry.has_stopped_jobs(&scope);
                }
            });

            // Background worker 4: repeatedly dispatches signals to the process group.
            let r4_entry = pgid_entry.clone();
            let r4_running = Arc::clone(&running);
            let signaler = std::thread::spawn(move || {
                while r4_running.load(Ordering::Relaxed) {
                    r4_entry.send_signals_to_pgid(&[SIGCONT]);
                }
            });

            // Writer loop: rapidly spawn, kill, and reap child processes while readers run.
            for _ in 0..15 {
                let mut procs = Vec::new();
                for _ in 0..4 {
                    let p = child.clone_task_for_test(0, Some(SIGCHLD));
                    procs.push(p);
                }

                for p in procs.drain(..2) {
                    p.thread_group().kill(ExitStatus::Exit(0), None);
                    drop(p);
                }

                let p = child.clone_task_for_test(0, Some(SIGCHLD));
                procs.push(p);

                for p in procs {
                    p.thread_group().kill(ExitStatus::Exit(0), None);
                    drop(p);
                }

                let mut pids = kernel.pids.lock();
                for zombie in child.thread_group().write().zombie_children.drain(..) {
                    zombie.release(&mut pids);
                }
            }

            running.store(false, Ordering::Relaxed);
            reader1.join().expect("Reader 1 failed");
            reader2.join().expect("Reader 2 failed");
            reader3.join().expect("Reader 3 failed");
            signaler.join().expect("Signaler failed");

            // Final state verification.
            let scope = RcuReadScope::new();
            let remaining: Vec<_> =
                pgid_entry.pgid_thread_groups(&scope).map(|tg| tg.leader.id).collect();
            assert_eq!(remaining, vec![child_pid]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_process_group_thread_groups_deduplicates_multithreaded() {
        spawn_kernel_and_run(async |current_task| {
            // Spawn child process 1 and move it into its own process group.
            let child1 = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child1, &child1.pid),
                Ok(())
            );
            let pgrp = child1.thread_group().pgid();

            // Spawn 3 additional threads in child1 (4 tasks total in child1).
            let _c1_t1 = child1.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );
            let _c1_t2 = child1.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );
            let _c1_t3 = child1.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );

            // Spawn child process 2, move it into child1's process group, and spawn 2 threads (3 tasks total in child2).
            let child2 = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child2, &child1.pid),
                Ok(())
            );
            let _c2_t1 = child2.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );
            let _c2_t2 = child2.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );

            // Verify PidEntry::pgid_thread_groups() yields each distinct ThreadGroup once.
            let scope = RcuReadScope::new();
            let groups: Vec<_> = pgrp.pgid_thread_groups(&scope).collect();
            assert_eq!(groups.len(), 2);
            assert!(groups.contains(child1.thread_group()));
            assert!(groups.contains(child2.thread_group()));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_thread_group_remove_detaches_last_task() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();

            // Spawn a child process in its own process group.
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(
                current_task.thread_group().setpgid(&current_task, &child, &child.pid),
                Ok(())
            );
            let child_pid = child.get_pid();
            let pgid_entry = kernel.pids.get(child_pid).unwrap();
            let sid_entry = kernel.pids.get(current_task.get_pid()).unwrap();

            // Spawn a second thread in the child process.
            let extra_thread = child.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );

            // Dropping the non-final thread leaves the thread group attached to PGID and SID.
            drop(extra_thread);
            let scope = RcuReadScope::new();
            assert!(pgid_entry.pgid_thread_groups(&scope).any(|tg| tg.leader.id == child_pid));
            assert!(sid_entry.sid_thread_groups(&scope).any(|tg| tg.leader.id == child_pid));

            // Killing and dropping the final task detaches the thread group from PGID and SID.
            child.thread_group().kill(ExitStatus::Exit(0), None);
            drop(child);
            assert!(!pgid_entry.pgid_thread_groups(&scope).any(|tg| tg.leader.id == child_pid));
            assert!(!sid_entry.sid_thread_groups(&scope).any(|tg| tg.leader.id == child_pid));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_notify_child_status_after_parent_exits() {
        spawn_kernel_and_run(async |current_task| {
            let parent = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child = parent.clone_task_for_test(0, Some(SIGCHLD));

            // Capture the parent to notify under the child's lock, then drop the lock before
            // notifying, mirroring `set_stopped` and `wake_or_wait_until_unstopped_async`.
            let (_, parent_to_notify) =
                child.thread_group().write().update_stopped_state(StopState::GroupStopped, None);
            let parent_to_notify = parent_to_notify.expect("child should have parent");

            // Parent exits and is reaped so only `parent_to_notify` keeps its ThreadGroup alive.
            parent.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(parent);
            {
                let mut pids = current_task.kernel().pids.lock();
                for zombie in current_task.thread_group().write().zombie_children.drain(..) {
                    zombie.release(&mut pids);
                }
            }
            assert_eq!(Arc::strong_count(&parent_to_notify), 1);

            parent_to_notify.notify_child_status();
            assert_eq!(child.thread_group().read().get_ppid(), current_task.tid.id);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_reparenting_stopped_child_wakes_reaper() {
        spawn_kernel_and_run(async |current_task| {
            // Build `current_task (init/reaper) -> middle -> parent -> child` so that when
            // `parent` exits, `parent`'s own zombie notification goes to `middle` rather than
            // `current_task`, isolating the wakeup on reparenting.
            let middle = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let parent = middle.clone_task_for_test(0, Some(SIGCHLD));
            let child = parent.clone_task_for_test(0, Some(SIGCHLD));

            let waiter = Waiter::new();
            current_task
                .thread_group()
                .write()
                .lifecycle_waiters
                .wait_async_value(&waiter, ThreadGroupLifecycleWaitValue::ChildStatus);

            // Simulate `child` stopping and capturing `parent` just before `parent` exits and
            // reparents `child` to `current_task`.
            let (_, parent_to_notify) =
                child.thread_group().write().update_stopped_state(StopState::GroupStopped, None);
            let parent_to_notify = parent_to_notify.expect("child should have parent");

            parent.thread_group().kill(ExitStatus::Exit(0), None);
            std::mem::drop(parent);
            parent_to_notify.notify_child_status();

            assert_eq!(child.thread_group().read().get_ppid(), current_task.tid.id);
            assert_eq!(waiter.wait_until(&current_task, zx::MonotonicInstant::ZERO), Ok(()));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_oom_score_adj_inheritance_on_fork_and_clone() {
        spawn_kernel_and_run(async |current_task| {
            // Root init thread group starts with oom_score_adj == 0 and oom_score_adj_min == 0.
            assert_eq!(current_task.thread_group().read().oom_score_adj, 0);
            assert_eq!(current_task.thread_group().read().oom_score_adj_min, 0);

            // Set init's oom_score_adj = -1000 (as Android init does for /proc/1/oom_score_adj)
            // and verify child processes inherit both oom_score_adj and oom_score_adj_min.
            {
                let mut state = current_task.thread_group().write();
                state.oom_score_adj = -1000;
                state.oom_score_adj_min = -1000;
            }

            let daemon = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(daemon.thread_group().read().oom_score_adj, -1000);
            assert_eq!(daemon.thread_group().read().oom_score_adj_min, -1000);

            // Update child's oom_score_adj/min and verify CLONE_PARENT inherits from the
            // calling process (700/200), not from the grandparent (-1000/-1000).
            {
                let mut state = daemon.thread_group().write();
                state.oom_score_adj = 700;
                state.oom_score_adj_min = 200;
            }

            let sibling = daemon.clone_task_for_test(CLONE_PARENT as u64, Some(SIGCHLD));
            {
                let sibling_state = sibling.thread_group().read();
                assert_eq!(sibling_state.oom_score_adj, 700);
                assert_eq!(sibling_state.oom_score_adj_min, 200);
                assert_eq!(
                    sibling_state.parent().map(|parent| parent.leader.id),
                    Some(current_task.get_pid())
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_ptrace_zombie_notifies_tracer_waiter() {
        spawn_kernel_and_run(async |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(
                ptrace_attach(
                    current_task,
                    &child.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                Ok(SUCCESS)
            );

            // Transition to `ForceAwake` first so `set_ptrace_zombie()`'s `set_stopped()` call is
            // a no-op and only the post-queue `notify_ptracers()` can wake `waiter`.
            child.write().set_stopped(StopState::ForceAwake, None, None, None);

            let waiter = Waiter::new();
            child
                .read()
                .ptrace
                .as_ref()
                .expect("ptrace state")
                .tracer_waiters()
                .wait_async(&waiter);

            {
                let mut pids = current_task.kernel().pids.lock();
                child.set_ptrace_zombie(&mut pids);
            }
            assert_eq!(
                waiter.wait_until(current_task, zx::MonotonicInstant::INFINITE_PAST),
                Ok(())
            );

            child.thread_group().kill(ExitStatus::Exit(0), None);
            drop(child);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_thread_group_write_guard_kill_under_lock() {
        spawn_kernel_and_run(async |current_task| {
            let victim_leader = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let victim_sibling = victim_leader
                .clone_task_for_test((CLONE_THREAD | CLONE_SIGHAND | CLONE_VM) as u64, None);
            victim_leader.thread_group().write().oom_score_adj = 900;

            // Verify eligibility and kill atomically while holding ThreadGroupWriteGuard without
            // self-deadlocking on ThreadGroupMutableStateLock.
            {
                let state = victim_leader.thread_group().write();
                assert!(state.base.is_running());
                assert_eq!(state.oom_score_adj, 900);
                state.kill(ExitStatus::Kill(SIGKILL));
            }

            assert!(!victim_leader.thread_group().is_running());
            assert_eq!(victim_leader.thread_group().exit_status(), Some(ExitStatus::Kill(SIGKILL)));
            assert!(victim_leader.is_exitted());
            assert!(victim_sibling.is_exitted());

            // Calling kill again under a fresh write guard is an idempotent no-op.
            victim_leader.thread_group().write().kill(ExitStatus::Exit(1));
            assert_eq!(victim_leader.thread_group().exit_status(), Some(ExitStatus::Kill(SIGKILL)));

            drop(victim_sibling);
            drop(victim_leader);
            assert_eq!(
                current_task.thread_group().read().zombie_children[0].state.exit_status,
                ExitStatus::Kill(SIGKILL)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_thread_group_external_kill_wakes_ptrace_event_exit() {
        spawn_kernel_and_run(async |current_task| {
            let options = WaitingOptions::new_for_wait4(__WALL).expect("WaitingOptions");

            for kill_via_write_guard in [true, false] {
                let attach_barrier = Arc::new(Barrier::new(2));
                let worker_attach_barrier = Arc::clone(&attach_barrier);
                let (details_sender, details_receiver) = mpsc::sync_channel(1);

                // Spawn a kernel thread that owns and exits a ptraced victim task so it blocks
                // deterministically in `PTRACE_EVENT_EXIT` until externally killed.
                let (worker_completion, spawn_request) = SpawnRequestBuilder::new()
                    .with_debug_name("ptrace_exit_victim_worker")
                    .with_sync_closure(move |worker_current_task| {
                        let mut victim =
                            create_task(worker_current_task.kernel(), "ptrace_exit_victim");
                        // Mark the test task as spawned so exit runs the full `set_ptrace_zombie`
                        // path.
                        victim.write().set_spawned();
                        let victim_pid = victim.get_pid();
                        let victim_tid = victim.tid.clone();
                        let victim_thread_group = Arc::clone(victim.thread_group());
                        let victim_task = Arc::clone(&victim.task);
                        details_sender
                            .send((victim_pid, victim_tid, victim_thread_group, victim_task))
                            .expect("send victim details");
                        worker_attach_barrier.wait();
                        victim.kill_thread_group(ExitStatus::Exit(42));
                    })
                    .build_with_async_result();
                current_task.kernel().kthreads.spawner().spawn_from_request(spawn_request);

                let (victim_pid, victim_tid, victim_thread_group, victim_task) =
                    details_receiver.recv().expect("receive victim details");
                let selector = ProcessSelector::Pid(
                    current_task.kernel().pids.get(victim_pid).expect("victim pid"),
                );
                assert_eq!(
                    ptrace_attach(
                        current_task,
                        &victim_tid,
                        PtraceAttachType::Seize,
                        UserAddress::from(PTRACE_O_TRACEEXIT as u64),
                    ),
                    Ok(SUCCESS)
                );
                attach_barrier.wait();

                // Block until the victim reports `PTRACE_EVENT_EXIT`, guaranteeing the
                // thread group is `Exiting(Exit(42))` while the victim task is still unexited.
                let stop_result = wait_on_pid(current_task, &selector, &options)
                    .expect("wait for ptrace stop")
                    .expect("wait result");
                assert_eq!(stop_result.pid.id, victim_pid);
                let wait_status = stop_result.zombie_state.exit_status.wait_status();
                assert_eq!(wait_status, ExitStatus::Stop(SIGTRAP, PtraceEvent::Exit).wait_status());
                assert_eq!((wait_status >> 16) as u32, PTRACE_EVENT_EXIT);
                assert!(!victim_thread_group.is_running());
                assert!(!victim_thread_group.is_exited());
                assert!(!victim_task.is_exitted());

                // Both external-kill entry points must mark the trapped tracee exited, wake it
                // from `PTRACE_EVENT_EXIT`, and preserve the original `ExitStatus::Exit(42)`.
                if kill_via_write_guard {
                    victim_thread_group.write().kill(ExitStatus::Kill(SIGKILL));
                } else {
                    victim_thread_group.kill(ExitStatus::Kill(SIGKILL), None);
                }

                assert!(victim_task.is_exitted());
                assert_eq!(victim_thread_group.exit_status(), Some(ExitStatus::Exit(42)));

                // Wait for the worker thread to finish exiting and dropping `victim`.
                worker_completion.await.expect("worker completes");
                assert!(victim_thread_group.is_exited());
                assert_eq!(victim_thread_group.exit_status(), Some(ExitStatus::Exit(42)));

                // Once `is_exited()` is true, subsequent external kills must remain safe no-ops.
                victim_thread_group.write().kill(ExitStatus::Exit(1));
                victim_thread_group.kill(ExitStatus::Exit(1), None);
                assert_eq!(victim_thread_group.exit_status(), Some(ExitStatus::Exit(42)));

                // Reap the exited child and verify the preserved exit status.
                let exit_result = wait_on_pid(current_task, &selector, &options)
                    .expect("wait for exit")
                    .expect("wait result");
                assert_eq!(exit_result.pid.id, victim_pid);
                assert_eq!(
                    exit_result.zombie_state.exit_status.wait_status(),
                    ExitStatus::Exit(42).wait_status()
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_do_zombie_notifications_on_exited_parent_reaps_zombie() {
        spawn_kernel_and_run(async |current_task| {
            let parent = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let parent_tg = parent.thread_group().clone();
            let child = parent.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.pid.clone();

            child.thread_group().kill(ExitStatus::Exit(0), None);
            drop(child);

            // Hold the child's zombie out of `parent` so it isn't reparented when `parent` exits.
            let zombie = parent_tg.write().zombie_children.pop().expect("child zombie");
            assert!(child_pid.get_process().is_some());

            parent_tg.kill(ExitStatus::Exit(0), None);
            drop(parent);
            assert!(parent_tg.is_exited());

            // Seed stale `children` and `deferred_zombie_ptracers` entries so we verify both are
            // cleaned up before reaping.
            {
                let mut parent_state = parent_tg.write();
                parent_state.children.insert(child_pid.clone());
                parent_state
                    .deferred_zombie_ptracers
                    .push(DeferredZombiePTracer::new(current_task.thread_group(), &zombie.task));
            }

            // Delivering a zombie notification to an already-exited parent reaps the zombie
            // immediately instead of queuing it on a dead thread group.
            {
                let mut pids = current_task.kernel().pids.lock();
                parent_tg.do_zombie_notifications(zombie, &mut pids);
            }
            {
                let parent_state = parent_tg.read();
                assert!(parent_state.children.is_empty());
                assert!(parent_state.deferred_zombie_ptracers.is_empty());
                assert!(parent_state.zombie_children.is_empty());
            }
            assert!(child_pid.get_process().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ptrace_zombie_reap_silently_reaps_dropped_deferred_parent() {
        spawn_kernel_and_run(async |current_task| {
            // If the deferred parent ThreadGroup has already been dropped, reaping the ptrace
            // zombie silently reaps the canonical zombie instead of leaking it.
            let parent = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child = parent.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.pid.clone();
            assert_eq!(
                ptrace_attach(
                    current_task,
                    &child.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                Ok(SUCCESS)
            );
            child.thread_group().kill(ExitStatus::Exit(0), None);
            drop(child);

            let parent_weak = Arc::downgrade(parent.thread_group());
            // Prevent `ZombiePtracees::reparent()` from rewriting the deferred notification's
            // recipient away from `parent` when `parent` exits.
            parent.thread_group().write().deferred_zombie_ptracers.clear();
            let parent_pid = parent.pid.clone();
            parent.thread_group().kill(ExitStatus::Exit(0), None);
            drop(parent);

            let reap = WaitingOptions::new_for_wait4(0).unwrap();
            // Reap `parent` so its `ThreadGroup` drops and the deferred `Weak<ThreadGroup>` fails
            // to upgrade.
            {
                let mut pids = current_task.kernel().pids.lock();
                let _ = current_task.thread_group().write().get_waitable_child(
                    &ProcessSelector::Pid(parent_pid),
                    &reap,
                    &mut pids,
                );
            }
            assert!(parent_weak.upgrade().is_none());

            {
                let kernel = current_task.kernel().clone();
                let mut pids = kernel.pids.lock();
                let wait_result = current_task
                    .ptrace()
                    .get_waitable_ptracee(
                        &ProcessSelector::Pid(child_pid.clone()),
                        &reap,
                        &mut pids,
                    )
                    .expect("wait result");
                assert_eq!(wait_result.zombie_state.exit_status, ExitStatus::Exit(0));
            }
            assert!(child_pid.get_process().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ptrace_zombie_release_clears_ptrace_while_discard_preserves_it() {
        #[track_caller]
        fn assert_wnowait_keeps_and_reap_clears_ptrace(
            current_task: &mut CurrentTask,
            pid: &Pid,
            task: &Task,
        ) {
            assert!(task.read().ptrace.is_some());
            let kernel = current_task.kernel().clone();
            let mut pids = kernel.pids.lock();
            let wnowait = WaitingOptions::new_for_waitid(WEXITED | WNOWAIT).unwrap();
            assert!(
                current_task
                    .ptrace()
                    .get_waitable_ptracee(&ProcessSelector::Pid(pid.clone()), &wnowait, &mut pids)
                    .is_some()
            );
            assert!(task.read().ptrace.is_some());

            let reap = WaitingOptions::new_for_wait4(0).unwrap();
            assert!(
                current_task
                    .ptrace()
                    .get_waitable_ptracee(&ProcessSelector::Pid(pid.clone()), &reap, &mut pids)
                    .is_some()
            );
            assert!(task.read().ptrace.is_none());
        }

        spawn_kernel_and_run(async |current_task| {
            // Non-parent tracer: reaping the ptrace zombie clears `ptrace`, while WNOWAIT keeps it.
            let parent = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child = parent.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.pid.clone();
            let child_task = Arc::clone(&child.task);

            assert_eq!(
                ptrace_attach(
                    current_task,
                    &child.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                Ok(SUCCESS)
            );
            child.thread_group().kill(ExitStatus::Exit(0), None);
            drop(child);

            assert_wnowait_keeps_and_reap_clears_ptrace(current_task, &child_pid, &child_task);

            parent.thread_group().kill(ExitStatus::Exit(0), None);
            drop(parent);

            // Traced non-leader exiting while a sibling keeps the group alive: reaping the
            // non-deferred ptrace zombie clears `ptrace`, while WNOWAIT keeps it.
            let multi_leader = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let multi_pid = multi_leader.pid.clone();
            let extra_thread = multi_leader.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );
            let extra_task = Arc::clone(&extra_thread.task);
            assert_eq!(
                ptrace_attach(
                    current_task,
                    &extra_thread.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                Ok(SUCCESS)
            );
            drop(extra_thread);

            assert_wnowait_keeps_and_reap_clears_ptrace(current_task, &multi_pid, &extra_task);
            multi_leader.thread_group().kill(ExitStatus::Exit(0), None);
            drop(multi_leader);

            // Parent is also the tracer: `maybe_notify_tracer()` discards the duplicate ptrace
            // zombie entry without clearing `ptrace` until the parent reaps the canonical zombie
            // or exits and reparents it.
            let mut tracer_parent = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let own_child = tracer_parent.clone_task_for_test(0, Some(SIGCHLD));
            let own_child_task = Arc::clone(&own_child.task);
            assert_eq!(
                ptrace_attach(
                    &mut tracer_parent,
                    &own_child.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                Ok(SUCCESS)
            );
            own_child.thread_group().kill(ExitStatus::Exit(0), None);
            drop(own_child);

            assert!(tracer_parent.thread_group().read().zombie_ptracees.is_empty());
            assert!(own_child_task.read().ptrace.is_some());

            // When the parent-tracer exits without reaping the child, reparenting clears the
            // stale ptrace state even while the parent remains an unreaped zombie.
            tracer_parent.thread_group().kill(ExitStatus::Exit(0), None);
            drop(tracer_parent);
            assert!(own_child_task.read().ptrace.is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_subreaper_tracer_reaps_leader_canonical_zombie_and_time_stats() {
        spawn_kernel_and_run(async |current_task| {
            // When a subreaper tracer becomes the real parent of a traced leader, reparenting
            // promotes the canonical zombie straight into `zombie_children`. Both WNOWAIT peeking
            // and reaping report its exit status and CPU time stats, and reaping accumulates
            // `children_time_stats`.
            let parent = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child = parent.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.pid.clone();
            let child_task = Arc::clone(&child.task);

            assert_eq!(
                ptrace_attach(
                    current_task,
                    &child.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                Ok(SUCCESS)
            );

            // Populate `children_time_stats` so the canonical zombie's stats are non-zero and
            // distinct from the artificial ptrace zombie (whose `time_stats` is always zero).
            let extra_stats = TaskTimeStats {
                user_time: zx::MonotonicDuration::from_millis(12),
                system_time: zx::MonotonicDuration::from_millis(34),
            };
            child.thread_group().write().children_time_stats = extra_stats;
            let expected_stats = child.thread_group().time_stats() + extra_stats;
            let before_stats = current_task.thread_group().read().children_time_stats;

            child.thread_group().kill(ExitStatus::Exit(42), None);
            drop(child);

            // Exit `parent` so `ZombiePtracees::reparent()` promotes `child`'s canonical zombie
            // into `current_task.zombie_children`.
            parent.thread_group().kill(ExitStatus::Exit(0), None);
            drop(parent);

            {
                let tg = current_task.thread_group().read();
                assert!(tg.zombie_ptracees.is_empty());
                assert!(tg.deferred_zombie_ptracers.iter().all(|dzp| dzp.tracee_pid != child_pid));
            }
            assert!(child_task.read().ptrace.is_some());

            let wnowait = WaitingOptions::new_for_waitid(WEXITED | WNOWAIT | WNOHANG).unwrap();
            let peek_result =
                wait_on_pid(current_task, &ProcessSelector::Pid(child_pid.clone()), &wnowait)
                    .expect("peek wait")
                    .expect("canonical zombie on peek");
            assert_eq!(peek_result.zombie_state.exit_status, ExitStatus::Exit(42));
            assert_eq!(peek_result.zombie_state.time_stats, expected_stats);
            assert_eq!(current_task.thread_group().read().children_time_stats, before_stats);
            assert!(child_task.read().ptrace.is_some());
            assert!(child_pid.get_process().is_some());

            let reap = WaitingOptions::new_for_wait4(WNOHANG).unwrap();
            let wait_result =
                wait_on_pid(current_task, &ProcessSelector::Pid(child_pid.clone()), &reap)
                    .expect("reap wait")
                    .expect("canonical zombie on reap");
            assert_eq!(wait_result.zombie_state.exit_status, ExitStatus::Exit(42));
            assert_eq!(wait_result.zombie_state.time_stats, expected_stats);
            assert_eq!(
                current_task.thread_group().read().children_time_stats,
                before_stats + expected_stats,
            );
            assert!(child_pid.get_process().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_subreaper_tracer_exit_clears_ptrace_on_reparented_leader() {
        spawn_kernel_and_run(async |current_task| {
            // If a subreaper tracer adopts an exited traced leader and then exits without reaping
            // it, reparenting clears stale ptrace state and passes the zombie to the next reaper.
            let mut subreaper = current_task.clone_task_for_test(0, Some(SIGCHLD));
            subreaper.thread_group().write().is_child_subreaper = true;
            let parent = subreaper.clone_task_for_test(0, Some(SIGCHLD));
            let child = parent.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.pid.clone();
            let child_task = Arc::clone(&child.task);

            assert_eq!(
                ptrace_attach(
                    &mut subreaper,
                    &child.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                Ok(SUCCESS)
            );
            child.thread_group().kill(ExitStatus::Exit(9), None);
            drop(child);

            parent.thread_group().kill(ExitStatus::Exit(0), None);
            drop(parent);
            assert!(subreaper.thread_group().read().zombie_ptracees.is_empty());
            assert!(child_task.read().ptrace.is_some());

            subreaper.thread_group().kill(ExitStatus::Exit(0), None);
            drop(subreaper);
            assert!(child_task.read().ptrace.is_none());

            let reap = WaitingOptions::new_for_wait4(WNOHANG).unwrap();
            let wait_result =
                wait_on_pid(current_task, &ProcessSelector::Pid(child_pid.clone()), &reap)
                    .expect("reap wait")
                    .expect("reparented zombie");
            assert_eq!(wait_result.zombie_state.exit_status, ExitStatus::Exit(9));
            assert!(child_pid.get_process().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_subreaper_tracer_delivers_canonical_zombie_for_non_leader_tracee() {
        spawn_kernel_and_run(async |current_task| {
            // Subreaper tracer reaping a traced non-leader thread that exited last must deliver
            // the deferred canonical process zombie separately instead of reaping it directly.
            let parent = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_leader = parent.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child_leader.pid.clone();
            let child_worker = child_leader.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                Some(SIGCHLD),
            );
            let child_worker_task = Arc::clone(&child_worker.task);
            assert_eq!(
                ptrace_attach(
                    current_task,
                    &child_worker.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                Ok(SUCCESS)
            );
            // Leader exits first; traced non-leader exits last and triggers group exit.
            drop(child_leader);
            child_worker.thread_group().kill(ExitStatus::Exit(7), None);
            drop(child_worker);

            // Parent exits, reparenting the deferred canonical zombie to `current_task`.
            parent.thread_group().kill(ExitStatus::Exit(0), None);
            drop(parent);

            let reap = WaitingOptions::new_for_wait4(WNOHANG).unwrap();
            let wait_result =
                wait_on_pid(current_task, &ProcessSelector::Pid(child_pid.clone()), &reap)
                    .expect("non-leader ptrace wait")
                    .expect("non-leader ptrace wait result");
            assert_eq!(wait_result.zombie_state.exit_status, ExitStatus::Exit(7));
            assert!(child_worker_task.read().ptrace.is_none());
            // Canonical zombie was delivered to `zombie_children`, not directly reaped yet.
            assert!(child_pid.get_process().is_some());

            let group_result =
                wait_on_pid(current_task, &ProcessSelector::Pid(child_pid.clone()), &reap)
                    .expect("group wait")
                    .expect("canonical group zombie");
            assert_eq!(group_result.zombie_state.exit_status, ExitStatus::Exit(7));
            assert!(child_pid.get_process().is_none());
        })
        .await;
    }
}
