// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::arch::task::handle_hardware_exception;
use crate::execution::{CreateDuringShutdown, TaskInfo, create_zircon_process};
use crate::mm::{
    AioContextInheritance, CompareExchangeResult, DumpPolicy, ExecOldMappings, MappingAccess,
    MemoryAccessor, MemoryAccessorExt, MemoryManager, TaskMemoryAccessor,
};
use crate::ptrace::{PtraceEvent, PtraceEventData, PtraceOptions, PtraceTracer, StopState, Tracee};
use crate::security;
use crate::signals::{SignalInfo, send_standard_signal};
use crate::task::loader::{
    ResolvedProgram, load_executable, resolve_elf_interpreter, resolve_executable,
};
use crate::task::{
    EventHandler, ExitStatus, PageFaultExceptionReport, PidTableGuard, RobustList, RobustListHead,
    RobustListHeadPtr, RunState, SeccompFilter, SeccompFilterContainer, SeccompState,
    SeccompStateValue, SignalHandler, SignalHandlerInner, Task, TaskExecReadScope,
    TaskExecSnapshot, TaskFlags, TaskRunningState, ThreadState, Waiter,
    confirm_fs_syscall_trace_if, register_delayed_call,
};
use crate::vfs::rw_queue::RwQueueWriteGuard;
use crate::vfs::{
    AccessCheck, CreationStatus, DirEntry, DirectoryMode, FdFlags, FdNumber, FdTable, FileHandle,
    FileMapping, FileWriteGuardMode, FsContext, FsNodeAttrFlags, FsStr, LookupContext, LookupVec,
    MAX_SYMLINK_FOLLOWS, NamespaceNode, OpenAccessCheck, ResolveBase, ResolvedSymlink, SymlinkMode,
    new_pidfd,
};
use futures::FutureExt;
use linux_uapi::CLONE_PIDFD;
use starnix_logging::{CATEGORY_STARNIX, log_error, log_warn, track_file_not_found, track_stub};
use starnix_registers::{HeapRegs, RegisterStorageEnum};
use starnix_sync::{
    EventWaitGuard, InterruptibleEvent, UninterruptibleLock, Unlocked, WakeReason,
    assert_lock_level,
};
use starnix_syscalls::SyscallResult;
use starnix_syscalls::decls::Syscall;
use starnix_task_command::TaskCommand;
use starnix_types::futex_address::FutexAddress;
use starnix_types::ownership::{Releasable, release_on_error};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::auth::{
    CAP_KILL, CAP_SYS_ADMIN, Credentials, FsCred, PTRACE_MODE_FSCREDS, PTRACE_MODE_REALCREDS,
    PtraceAccessMode,
};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::{Errno, ErrnoResultExt};
use starnix_uapi::file_mode::{Access, FileMode};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::signals::{
    SIGCHLD, SIGCONT, SIGILL, SIGKILL, SIGSEGV, SIGSYS, SIGTRAP, SigSet, Signal, UncheckedSignal,
};
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::ResolveFlags;
use starnix_uapi::{
    __O_TMPFILE, CLONE_CHILD_CLEARTID, CLONE_CHILD_SETTID, CLONE_CLEAR_SIGHAND, CLONE_FILES,
    CLONE_FS, CLONE_INTO_CGROUP, CLONE_NEWUTS, CLONE_PARENT, CLONE_PARENT_SETTID, CLONE_PTRACE,
    CLONE_SETTLS, CLONE_SIGHAND, CLONE_SYSVSEM, CLONE_THREAD, CLONE_VFORK, CLONE_VM,
    FUTEX_OWNER_DIED, FUTEX_TID_MASK, ROBUST_LIST_LIMIT, SECCOMP_FILTER_FLAG_LOG,
    SECCOMP_FILTER_FLAG_NEW_LISTENER, SECCOMP_FILTER_FLAG_TSYNC, SECCOMP_FILTER_FLAG_TSYNC_ESRCH,
    errno, error, from_status_like_fdio, pid_t, sock_filter, ucred,
};
use std::cell::{Ref, RefCell};
use std::ffi::CString;
use std::fmt;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::sync::{Arc, Weak};
use zx::sys::zx_restricted_state_t;

use super::{TaskWriteGuard, ThreadGroup, ThreadGroupLifecycleWaitValue, ThreadGroupWriteGuard};

pub struct TaskBuilder {
    /// The underlying task object.
    pub task: Arc<Task>,

    pub thread_state: ThreadState<HeapRegs>,

    pub security_state: security::CurrentTaskState,
}

impl TaskBuilder {
    pub fn new(task: Arc<Task>) -> Self {
        Self { task, thread_state: Default::default(), security_state: Default::default() }
    }

    #[inline(always)]
    pub fn release(self, _context: ()) {
        Releasable::release(self, ());
    }
}

/// A newly constructed [`TaskBuilder`] that has not yet been published to the PID table or added
/// to its thread group.
///
/// Consuming it via [`super::PidTableGuard::publish_task()`] turns it into a published
/// [`TaskBuilder`]. Dropping it before publication automatically tears down its running state
/// without going through [`CurrentTask::exit()`]. Do not drop an `UnpublishedTask` while holding
/// any kernel locks or after linking its thread group into a parent's children set.
#[must_use]
pub struct UnpublishedTask(Option<TaskBuilder>);

impl fmt::Debug for UnpublishedTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("UnpublishedTask")
            .field(&self.0.as_ref().map(|builder| &builder.task))
            .finish()
    }
}

impl UnpublishedTask {
    pub fn new(task: Arc<Task>) -> Self {
        Self(Some(TaskBuilder::new(task)))
    }

    pub(super) fn into_builder(mut self) -> TaskBuilder {
        self.0.take().expect("UnpublishedTask already published")
    }
}

impl std::ops::Deref for UnpublishedTask {
    type Target = TaskBuilder;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("UnpublishedTask already published")
    }
}

impl std::ops::DerefMut for UnpublishedTask {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("UnpublishedTask already published")
    }
}

impl Drop for UnpublishedTask {
    fn drop(&mut self) {
        if let Some(builder) = self.0.take() {
            assert_lock_level::<Unlocked>();
            let mut current_task = CurrentTask::from(builder);
            current_task.release_running_state();
            current_task.write().clear_running_state();
            current_task.trigger_delayed_releaser();
        }
    }
}

impl From<TaskBuilder> for CurrentTask {
    fn from(builder: TaskBuilder) -> Self {
        Self::new(builder.task, builder.thread_state.into(), builder.security_state)
    }
}

impl Releasable for TaskBuilder {
    type Context<'a> = ();

    fn release<'a>(self, _context: Self::Context<'a>) {
        // Build a temporary CurrentTask to run release actions that require ThreadState.
        let current_task = CurrentTask::from(self);
        current_task.exit();
    }
}

impl std::ops::Deref for TaskBuilder {
    type Target = Task;
    fn deref(&self) -> &Self::Target {
        &self.task
    }
}

/// The task object associated with the currently executing thread.
///
/// We often pass the `CurrentTask` as the first argument to functions if those functions need to
/// know contextual information about the thread on which they are running. For example, we often
/// use the `CurrentTask` to perform access checks, which ensures that the caller is authorized to
/// perform the requested operation.
///
/// The `CurrentTask` also has state that can be referenced only on the currently executing thread,
/// such as the register state for that thread. Syscalls are given a mutable references to the
/// `CurrentTask`, which lets them manipulate this state.
///
/// See also `Task` for more information about tasks.
pub struct CurrentTask {
    /// The underlying task object.
    pub task: Arc<Task>,

    pub thread_state: ThreadState<RegisterStorageEnum>,

    /// The cached running state of the task.
    ///
    /// Extracting `TaskRunningState` from a generic `Task` requires acquiring an RCU read lock.
    /// While this is a relatively inexpensive operation, it is unnecessary in most cases because
    /// `CurrentTask` always corresponds to a running `Task`, and every running `Task` has a
    /// `TaskRunningState`. As such, the `CurrentTask` can safely cache a reference to its
    /// `TaskRunningState`. This reference will only be invalidated during task exit.
    pub running_state: Option<Arc<TaskRunningState>>,

    /// The cached file descriptor table of the task.
    ///
    /// Extracting `FdTable` from a generic `Task` is a heavy operation with multiple levels of
    /// synchronization and reference counting. However, because `CurrentTask` always corresponds to
    /// a running `Task`, and every running `Task` has an `FdTable`, the `CurrentTask` can safely
    /// cache a reference to its `FdTable`.
    pub files: RefCell<Option<Arc<FdTable>>>,

    /// The cached memory manager of the task.
    pub mm: Option<Arc<MemoryManager>>,

    /// The current subjective credentials of the task.
    // TODO(https://fxbug.dev/433548348): Avoid interior mutability here by passing a
    // &mut CurrentTask around instead of &CurrentTask.
    pub current_creds: RefCell<CurrentCreds>,

    pub security_state: security::CurrentTaskState,

    /// Makes CurrentTask neither Sync not Send.
    _local_marker: PhantomData<*mut u8>,
}

/// Represents the current state of the task's subjective credentials.
pub enum CurrentCreds {
    /// The task does not have overridden credentials, the subjective creds are identical to the
    /// objective creds stored in the Task. Since credentials are often accessed from the current
    /// task, we hold a reference here that does not necessitate going through the RCU machinery to
    /// read.
    Cached(Arc<Credentials>),
    /// The task has overridden subjective credentials.
    Overridden(Arc<Credentials>),
}

impl CurrentCreds {
    fn creds(&self) -> &Arc<Credentials> {
        match self {
            CurrentCreds::Cached(creds) => creds,
            CurrentCreds::Overridden(creds) => creds,
        }
    }
}

impl Releasable for CurrentTask {
    type Context<'a> = ();

    fn release<'a>(self, _context: Self::Context<'a>) {
        self.exit();
    }
}

impl std::ops::Deref for CurrentTask {
    type Target = Task;
    fn deref(&self) -> &Self::Target {
        &self.task
    }
}

impl fmt::Debug for CurrentTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.task.fmt(f)
    }
}

impl CurrentTask {
    pub fn new(
        task: Arc<Task>,
        thread_state: ThreadState<RegisterStorageEnum>,
        security_state: security::CurrentTaskState,
    ) -> Self {
        let current_creds = RefCell::new(CurrentCreds::Cached(task.clone_creds()));
        let running_state = task.running_state().expect("CurrentTask must have TaskRunningState");
        let files = running_state.files().expect("CurrentTask must have FdTable");
        let mm = running_state.mm.upgrade();
        Self {
            task,
            thread_state,
            running_state: Some(running_state),
            files: RefCell::new(Some(files)),
            mm,
            current_creds,
            security_state,
            _local_marker: Default::default(),
        }
    }

    /// Releases resources owned by `running_state` (`files`, `mm`, `fs`, and
    /// `proc_pid_directory_cache`) on the current thread before clearing `Task::running_state`.
    fn release_running_state(&mut self) {
        if let Some(ref running_state) = self.running_state {
            *running_state.files.lock() = None;
            *self.files.borrow_mut() = None;
            running_state.mm.update_for_exit(self);
            running_state.fs.update(self, None);
            *running_state.proc_pid_directory_cache.lock() = None;
        }
        self.running_state = None;

        self.mm = None;
    }

    /// Exit the task by dropping its running state.
    pub fn exit(mut self) {
        // When this method returns, the following invariants must be met:
        // 1. No new references to running `Task` state must be obtainable.
        // 2. All externally-visible `Task` state must reflect that the `Task` has exited.
        // 3. All observers of `Task` exit events must be notified.

        self.notify_robust_list();
        let _ignored = self.clear_child_tid_if_needed();

        self.signal_vfork();

        // Release references to resources specific to the running task before the pre-detach
        // delayed releaser trigger. This schedules any RCU-guarded references retained solely by
        // this task for RCU reclamation. Triggering the delayed releaser runs RCU callbacks,
        // ensuring that:
        //
        // 1. Any delayed release actions registered by the resource being dropped during
        //    reclamation are applied during this pre-detach trigger.
        // 2. Any other drop side-effects happen before the thread group sends zombie notifications.
        //
        // A post-detach trigger also runs at the end of `exit()`, after zombie notifications and
        // once the task has been removed from its thread group and the pid table, to drain any
        // delayed releases queued during detachment.
        //
        // Specifically, the following resources require explicit release:
        //
        // 1. `files`: Drops `FileHandle` to close open file descriptors
        // 2. `mm`: Drops `FsNodeHandle` to remove memory-mapped filesystem nodes and drops
        //    `FileWriteGuard` for executable mappings
        // 3. `fs`: Drops active mount pins (`ActiveMount`) to allow unmounting and drops
        //    `FsNodeHandle` to remove namespace filesystem nodes
        // 4. `proc_pid_directory_cache`: Drops `FsNodeHandle` to remove /proc/<pid> nodes
        //
        // `files`, `mm`, `fs`, and `proc_pid_directory_cache` are released explicitly here rather
        // than by dropping `running_state`. Other threads may transiently hold a strong reference
        // to `TaskRunningState` (e.g. `Task::interrupt()` or `execute_task()`), and if such a
        // thread ends up dropping the last reference, it runs the destructors of everything still
        // owned by the `TaskRunningState`, possibly while holding locks or on a non-task worker
        // thread without an active delayed releaser. Dropping `fs` in particular may tear down an
        // entire mount namespace, which acquires `DirEntry` locks, and dropping
        // `proc_pid_directory_cache` registers an `FsNode` in the thread-local delayed releaser,
        // so both must happen here on the exiting thread before the pre-detach
        // `trigger_delayed_releaser()`.

        // Transition the thread group to `Exiting` before releasing files/FDs if no other
        // threads are still running, so a concurrent `SIGKILL` triggered by pipe/FD EOF cannot
        // overwrite this task's exit status.
        if self.thread_group().is_running() {
            self.thread_group().write().set_exiting_if_no_running_tasks(&self);
        }

        self.release_running_state();
        self.write().set_exited();

        self.trigger_delayed_releaser();

        // We remove from the thread group here because the Weak in the pid
        // table to this task must be valid until this task is removed from the
        // thread group, and the code below will invalidate it.
        // Passing `&mut self` keeps the task's `Arc` alive and proves this runs on
        // the exiting task's own thread. The thread group and the pid table lock
        // must not borrow from `self` to allow that.
        let thread_group = Arc::clone(self.task.thread_group());
        let kernel = Arc::clone(self.kernel());
        thread_group.remove(kernel.pids.lock(), &mut self);

        // Drain any delayed releases queued while detaching from the thread group or ptrace state
        // (for example, dropping the last reference to a controlling terminal's devpts node).
        // Release actions drained here run after the task has been removed from its thread group
        // and the PID table, so they must not rely on thread-group or PID membership.
        self.trigger_delayed_releaser();
    }

    /// Detach from any ptraced tasks, killing the ones that set `PTRACE_O_EXITKILL`.
    ///
    /// The `&mut self` `CurrentTask` receiver ensures that an exiting tracer task only detaches its
    /// own tracees, on its own thread.
    pub(super) fn detach_ptracees(&mut self, pids: &mut PidTableGuard<'_>) {
        assert!(self.is_exitted(), "only an exiting tracer detaches all its tracees");
        // Always lock `ptracees`, with no `has_ptracees()` fast path, to wait for any `do_attach()`
        // that checked `is_exitted()` before this task exited. Later attaches fail with ESRCH.
        let tracee_tids: Vec<_> =
            self.ptracees.lock().iter().map(|info| info.tid.clone()).collect();
        if tracee_tids.is_empty() {
            return;
        }
        for tracee_tid in tracee_tids {
            // `pids` is held by both `detach_ptracees()` and `ThreadGroup::remove()` (which calls
            // `ptrace_disconnect()` before removing the task from the PID table), so every tracee
            // still in `ptracees` must still be present in the PID table and traced by `self`.
            let tracee = Tracee::new(self, &tracee_tid)
                .expect("attached tracee must be present while PID table lock is held");

            let should_send_sigkill = tracee
                .task()
                .read()
                .ptrace
                .as_ref()
                .is_some_and(|p| p.has_option(PtraceOptions::EXITKILL));
            if should_send_sigkill {
                send_standard_signal(tracee.task(), SignalInfo::kernel(SIGKILL));
            }

            let detached = tracee.detach(pids, PtraceTracer::Exiting, 0);
            debug_assert_eq!(detached, Ok(()));
        }

        debug_assert!(self.ptracees.lock().is_empty());
    }

    /// Returns the [`TaskRunningState`] for the [`Task`].
    ///
    /// # Panics
    ///
    /// Calling `running_state()` on a [`CurrentTask`] for which the [`Task`] has no running state
    /// (i.e. exited tasks) panics. However, such tasks should not have a [`CurrentTask`].
    ///
    /// This is primarily a risk in delayed release actions, which receive `&CurrentTask` when its
    /// delayed releaser is triggered for the final time. At that point the task is mid-exit and its
    /// [`TaskRunningState`] has been dropped. As such, delayed releases must not use the following
    /// accessors:
    ///
    /// - [`Self::running_state()`]
    /// - [`Self::files()`]
    /// - [`Self::fs()`]
    ///
    /// If access to [`TaskRunningState`] is required in a delayed release action, use
    /// [`Task::running_state()`] or an equivalent fallible accessor.
    #[track_caller]
    pub fn running_state(&self) -> &Arc<TaskRunningState> {
        self.running_state.as_ref().expect("CurrentTask must have TaskRunningState")
    }

    /// Returns the [`FdTable`] for the [`Task`].
    ///
    /// # Panics
    ///
    /// Calling `files()` on a [`CurrentTask`] for which the [`Task`] has no file descriptor table
    /// (i.e. exited tasks) panics. However, such tasks should not have a `CurrentTask`.
    #[track_caller]
    pub fn files(&self) -> Arc<FdTable> {
        self.files.borrow().as_ref().expect("CurrentTask must have FdTable").clone()
    }

    /// Looks up a file descriptor in the cached [`FdTable`] without cloning the [`Arc<FdTable>`].
    #[inline]
    pub fn get_file(&self, fd: FdNumber) -> Result<FileHandle, Errno> {
        self.files.borrow().as_ref().expect("CurrentTask must have FdTable").get(fd)
    }

    /// Looks up a file descriptor (allowing `O_PATH`) in the cached [`FdTable`] without cloning
    /// the [`Arc<FdTable>`].
    #[inline]
    pub fn get_file_allowing_opath(&self, fd: FdNumber) -> Result<FileHandle, Errno> {
        self.files.borrow().as_ref().expect("CurrentTask must have FdTable").get_allowing_opath(fd)
    }

    /// Returns the cached [`MemoryManager`] for the [`CurrentTask`], avoiding RCU read-scope and
    /// [`Arc`] reference-count traffic on every user memory access.
    #[inline]
    pub fn mm(&self) -> Result<&Arc<MemoryManager>, Errno> {
        self.mm.as_ref().ok_or_else(|| errno!(EINVAL))
    }

    pub fn set_mm_for_test(&mut self, mm: Arc<MemoryManager>) {
        self.running_state().mm.update(mm.clone());
        self.mm = Some(mm);
    }

    /// Returns the [`FsContext`] for the [`Task`].
    ///
    /// # Panics
    ///
    /// Calling `fs()` on a [`CurrentTask`] for which the [`Task`] has no file system context
    /// (i.e. exited tasks) panics. However, such tasks should not have a `CurrentTask`.
    #[track_caller]
    pub fn fs(&self) -> Arc<FsContext> {
        self.running_state().fs().expect("CurrentTask must have FsContext")
    }

    /// Returns whether another running task shares this task's [`FsContext`].
    pub fn has_shared_fs(&self) -> bool {
        self.fs().is_shared()
    }

    /// Replaces this task's [`FsContext`] with an unshared copy.
    pub fn unshare_fs(&self) {
        let new_fs = self.fs().fork();
        self.running_state().fs.update(self, new_fs);
    }

    /// Returns the current subjective credentials of the task.
    ///
    /// The subjective credentials are the credentials that are used to check permissions for
    /// actions performed by the task.
    pub fn current_creds(&self) -> Ref<'_, Arc<Credentials>> {
        Ref::map(self.current_creds.borrow(), CurrentCreds::creds)
    }

    pub fn current_fscred(&self) -> FsCred {
        self.current_creds().as_fscred()
    }

    pub fn current_ucred(&self) -> ucred {
        let creds = self.current_creds();
        ucred { pid: self.get_pid(), uid: creds.uid, gid: creds.gid }
    }

    /// Save the current creds and security state, alter them by calling `alter_creds`, then call
    /// `callback`.
    /// The creds and security state will be restored to their original values at the end of the
    /// call. Only the "subjective" state of the CurrentTask, accessed with `current_creds()` and
    ///  used to check permissions for actions performed by the task, is altered. The "objective"
    ///  state, accessed through `Task::real_creds()` by other tasks and used to check permissions
    /// for actions performed on the task, is not altered, and changes to the credentials are not
    /// externally visible.
    pub async fn override_creds_async<R>(
        &self,
        new_creds: Arc<Credentials>,
        callback: impl AsyncFnOnce() -> R,
    ) -> R {
        let saved = self.current_creds.replace(CurrentCreds::Overridden(new_creds));
        let result = callback().await;
        self.current_creds.replace(saved);
        result
    }

    /// Save the current creds and security state, alter them by calling `alter_creds`, then call
    /// `callback`.
    /// The creds and security state will be restored to their original values at the end of the
    /// call. Only the "subjective" state of the CurrentTask, accessed with `current_creds()` and
    ///  used to check permissions for actions performed by the task, is altered. The "objective"
    ///  state, accessed through `Task::real_creds()` by other tasks and used to check permissions
    /// for actions performed on the task, is not altered, and changes to the credentials are not
    /// externally visible.
    pub fn override_creds<R>(
        &self,
        new_creds: Arc<Credentials>,
        callback: impl FnOnce() -> R,
    ) -> R {
        self.override_creds_async(new_creds, async move || callback())
            .now_or_never()
            .expect("Future should be ready")
    }

    pub fn has_overridden_creds(&self) -> bool {
        matches!(*self.current_creds.borrow(), CurrentCreds::Overridden(_))
    }

    pub fn trigger_delayed_releaser(&self) {
        self.kernel().delayed_releaser.apply(self);
    }

    pub fn weak_task(&self) -> Weak<Task> {
        Arc::downgrade(&self.task)
    }

    /// Locks the `CurrentTask`'s credentials for writing, allowing readers to coordinate by using
    /// [`Task::lock_creds`] where necessary. This is used to avoid ptrace attachment racing with
    /// critical security checks affecting the task's `Credentials` during `exec()`.
    pub fn write_creds(&self) -> Result<RwQueueWriteGuard<'_>, Errno> {
        assert!(!self.has_overridden_creds());
        self.task.write_current_task_creds(self)
    }

    /// Publishes `creds` as both the task's objective (`real_creds`) and subjective
    /// (`current_creds`) credentials.
    fn publish_creds(&self, creds: Arc<Credentials>) {
        assert!(!self.has_overridden_creds());
        self.persistent_info.creds.update(creds.clone());
        *self.current_creds.borrow_mut() = CurrentCreds::Cached(creds);
    }

    /// Updates the `/proc/<pid>` directory ownership to match the task's current `euid` and `egid`.
    fn update_proc_pid_directory_ownership(&self) {
        // The /proc/pid directory's ownership is updated when the task's euid
        // or egid changes. See proc(5).
        //
        // procfs also refreshes the owner of /proc/pid nodes when they are stat'ed, but some
        // ownership checks read the node's owner directly without refreshing it first, such as
        // the O_NOATIME check on open(). Updating the cached node here keeps those checks
        // correct for /proc/self after a task changes its own credentials.
        let maybe_node = self.running_state().proc_pid_directory_cache.lock().clone();
        if let Some(node) = maybe_node {
            let fscred = self.real_creds().euid_as_fscred();
            // SAFETY: The /proc/pid directory held by `proc_pid_directory_cache` represents the
            // current task. Its owner and group are supposed to track the current task's euid and
            // egid.
            unsafe {
                node.force_chown(fscred);
            }
        }
    }

    /// Change the current and real creds of the task. This is invalid to call while temporary
    /// credentials are present.
    pub fn set_creds(&self, creds: Credentials) {
        assert!(!self.has_overridden_creds());
        let prev = self.current_creds();
        let effective_or_fs_ugid_changed = creds.euid != prev.euid
            || creds.egid != prev.egid
            || creds.fsuid != prev.fsuid
            || creds.fsgid != prev.fsgid;
        std::mem::drop(prev);

        if effective_or_fs_ugid_changed {
            // From <https://man7.org/linux/man-pages/man2/PR_SET_PDEATHSIG.2const.html>:
            //
            //   The parent-death signal setting is also cleared upon changes
            //   to any of the following thread credentials: effective user ID,
            //   effective group ID, filesystem user ID, or filesystem group ID.
            self.thread_group().write().set_parent_death_signal(None);

            // From <https://man7.org/linux/man-pages/man2/PR_SET_DUMPABLE.2const.html>:
            //
            //   Normally, the "dumpable" attribute is set to 1. However, it is
            //   reset to the current value contained in the file
            //   /proc/sys/fs/suid_dumpable (which by default has the value 0),
            //   in the following circumstances:
            //
            //   - The process's effective user or group ID is changed.
            //   - The process's filesystem user or group ID is changed (see
            //     credentials(7)).
            //
            // Reset `dumpable` before publishing the new credentials so
            // concurrent `check_ptrace_access_mode` callers cannot see
            // downgraded credentials while the address space is still marked
            // dumpable.
            if let Ok(mm) = self.mm() {
                mm.dumpable.store(self.kernel().system_limits.suid_dumpable.load());
            }
        }

        self.publish_creds(Arc::new(creds));
        self.update_proc_pid_directory_ownership();
    }

    #[inline(always)]
    pub fn release(self, _context: ()) {
        Releasable::release(self, ());
    }

    pub fn set_syscall_restart_func<R: Into<SyscallResult>>(
        &mut self,
        f: impl FnOnce(&mut CurrentTask) -> Result<R, Errno> + Send + Sync + 'static,
    ) {
        self.thread_state.syscall_restart_func =
            Some(Box::new(|current_task| Ok(f(current_task)?.into())));
    }

    pub fn add_file(&self, file: FileHandle, flags: FdFlags) -> Result<FdNumber, Errno> {
        self.files().add(self, file, flags)
    }

    /// Sets the task's signal mask to `signal_mask` and runs `wait_function`.
    ///
    /// Signals are dequeued prior to the original signal mask being restored. This is done by the
    /// signal machinery in the syscall dispatch loop.
    ///
    /// The returned result is the result returned from the wait function.
    pub fn wait_with_temporary_mask<F, T>(
        &mut self,
        signal_mask: SigSet,
        wait_function: F,
    ) -> Result<T, Errno>
    where
        F: FnOnce(&CurrentTask) -> Result<T, Errno>,
    {
        self.write().set_temporary_signal_mask(signal_mask);
        wait_function(self)
    }

    /// If waking, promotes from waking to awake.  If not waking, make waiter async
    /// wait until woken.  Returns true if woken.
    pub fn wake_or_wait_until_unstopped_async(&self, waiter: &Waiter) -> bool {
        let mut group_state = self.thread_group().write();
        let mut task_state = self.write();

        // Wake up if
        //   a) the thread group is not stopping/stopped and either:
        //      i) we're in group stop (and the thread group has exited group stop), or
        //      ii) we're waking up,
        //   b) and ptrace isn't stopping us from waking up, or
        //   c) always wake up if we got a SIGKILL.
        let mut task_stop_state = self.load_stopped();
        let group_stop_state = group_state.base.load_stopped();
        if task_stop_state.is_force()
            || (!group_stop_state.is_stopping_or_stopped()
                && !task_state.is_ptrace_listening()
                && (task_stop_state == StopState::GroupStopped
                    || task_stop_state.is_waking_or_awake()))
        {
            let new_state = if task_stop_state.is_force() {
                StopState::ForceAwake
            } else if task_stop_state.is_waking_or_awake() {
                task_stop_state.finalize().unwrap_or(task_stop_state)
            } else {
                group_stop_state.finalize().unwrap_or(group_stop_state)
            };
            task_state.set_stopped(new_state, None, Some(self), None);
            let final_group_state =
                if group_stop_state.is_force() { StopState::ForceAwake } else { new_state };
            let (_, parent) =
                group_state.update_stopped_state(final_group_state, /* siginfo = */ None);
            drop(task_state);
            drop(group_state);
            if let Some(parent) = parent {
                parent.notify_child_status();
            }
            return true;
        }

        // If a sibling transitioned the thread group back into `GroupStopping` while this task
        // was still in `Waking` or `Awake`, finalize the task (and thread group if still stopping)
        // into `GroupStopped` before waiting so we don't miss a lifecycle notification.
        let (group_stop_state, parent_to_notify) = self.finalize_group_stop_locked(
            &mut group_state,
            &mut task_state,
            &mut task_stop_state,
        );

        // We will wait.
        if group_stop_state.is_stopped() || task_stop_state.is_stopped() {
            // If we've stopped or PTRACE_LISTEN has been sent, wait for a
            // signal or instructions from the tracer.
            group_state
                .lifecycle_waiters
                .wait_async_value(&waiter, ThreadGroupLifecycleWaitValue::Stopped);
            task_state.wait_on_ptracer(&waiter);
        } else if task_state.can_accept_ptrace_commands() {
            // If we're stopped because a tracer has seen the stop and not taken
            // further action, wait for further instructions from the tracer.
            task_state.wait_on_ptracer(&waiter);
        } else if task_state.is_ptrace_listening() {
            // A PTRACE_LISTEN is a state where we can get signals and notify a
            // ptracer, but otherwise remain blocked.
            if let Some(ptrace) = &mut task_state.ptrace {
                ptrace.set_last_signal(Some(SignalInfo::kernel(SIGTRAP)));
                ptrace.set_last_event(Some(PtraceEventData::new_from_event(PtraceEvent::Stop, 0)));
            }
            task_state.wait_on_ptracer(&waiter);
            task_state.notify_ptracers();
        }
        drop(task_state);
        drop(group_state);
        if let Some(parent) = parent_to_notify {
            parent.notify_child_status();
        }
        false
    }

    pub fn is_work_cancelled(&self) -> bool {
        self.flags().contains(TaskFlags::WORK_CANCELLED)
    }

    /// Set the RunState for the current task to the given value and then call the given callback.
    ///
    /// When the callback is done, the run_state is restored to `RunState::Running`.
    ///
    /// This function is typically used just before blocking the current task on some operation.
    /// The given `run_state` registers the mechanism for interrupting the blocking operation with
    /// the task and the given `callback` actually blocks the task.
    ///
    /// This function can only be called in the `RunState::Running` state and cannot set the
    /// run state to `RunState::Running` or `RunState::Event` (use [`Self::block_until`] for
    /// `InterruptibleEvent`). For this reason, this function cannot be reentered.
    pub fn run_in_state<F, T>(&self, run_state: RunState, callback: F) -> Result<T, Errno>
    where
        F: FnOnce() -> Result<T, Errno>,
    {
        assert!(!matches!(run_state, RunState::Event(_)), "use block_until for RunState::Event");
        // SAFETY: `run_state` is not `RunState::Event`.
        unsafe { self.run_in_state_internal(run_state, callback) }
    }

    /// Internal implementation of [`Self::run_in_state`] that also accepts [`RunState::Event`].
    ///
    /// # Safety
    /// If `run_state` is `RunState::Event(event_ref)`, `event_ref` must point to a live
    /// `InterruptibleEvent` that outlives this call.
    unsafe fn run_in_state_internal<F, T>(
        &self,
        run_state: RunState,
        callback: F,
    ) -> Result<T, Errno>
    where
        F: FnOnce() -> Result<T, Errno>,
    {
        assert_ne!(run_state, RunState::Running);

        // Check we do not hold any uninterruptible lock
        assert_lock_level::<UninterruptibleLock>();

        {
            let mut state = self.write();
            assert!(!state.is_blocked());

            // `SIGKILL` and `ThreadGroup::kill` mark tasks `EXITED` synchronously without queueing
            // a per-task signal, so check `is_exitted()` before blocking.
            if self.is_exitted() || self.is_work_cancelled() {
                return error!(EINTR);
            }
            if run_state.ignores_signals() {
                // Tasks frozen or stopped ignore all other signals except SIGKILL.
                if state.has_signal_pending(SIGKILL) {
                    return error!(EINTR);
                }
            } else if run_state.is_killable() {
                if state.has_fatal_signal_pending() {
                    return error!(EINTR);
                }
            } else if state.is_interrupt_pending() {
                return error!(EINTR);
            }
            // SAFETY: Upheld by the caller of `run_in_state_internal`.
            let _ = unsafe { state.set_run_state(run_state.clone()) };
        }

        let _reset_run_state = scopeguard::guard((), |()| {
            let mut state = self.write();
            // SAFETY: `RunState::Running` is always valid.
            let prev_run_state = unsafe { state.set_run_state(RunState::Running) };
            assert_eq!(prev_run_state, run_state, "SignalState run state changed while waiting!");
        });
        let _waiting_guard = crate::task::ThreadLockupDetector::pause_tracking();
        callback()
    }

    pub fn block_until(
        &self,
        guard: EventWaitGuard<'_>,
        deadline: zx::MonotonicInstant,
    ) -> Result<(), Errno> {
        self.block_with_optional_owner_until(guard, None, deadline)
    }

    pub fn block_with_owner_until(
        &self,
        guard: EventWaitGuard<'_>,
        new_owner: &zx::Thread,
        deadline: zx::MonotonicInstant,
    ) -> Result<(), Errno> {
        self.block_with_optional_owner_until(guard, Some(new_owner), deadline)
    }

    pub fn block_with_optional_owner_until(
        &self,
        guard: EventWaitGuard<'_>,
        new_owner: Option<&zx::Thread>,
        deadline: zx::MonotonicInstant,
    ) -> Result<(), Errno> {
        // SAFETY: `guard.event()` outlives this `run_in_state_internal` call, which resets
        // `run_state` back to `RunState::Running` under `self.write()` (via `scopeguard::guard`)
        // before returning.
        unsafe {
            let run_state = RunState::Event(crate::task::EventRef::new(guard.event()));
            self.run_in_state_internal(run_state, move || {
                guard.block_until(new_owner, deadline).map_err(|e| match e {
                    WakeReason::Interrupted => errno!(EINTR),
                    WakeReason::DeadlineExpired => errno!(ETIMEDOUT),
                })
            })
        }
    }

    pub fn notify_and_block_with_optional_owner_until(
        &self,
        guard: EventWaitGuard<'_>,
        wake_event: &InterruptibleEvent,
        new_owner: Option<&zx::Thread>,
        deadline: zx::MonotonicInstant,
    ) -> Result<(), Errno> {
        let mut notified = false;
        // SAFETY: `guard.event()` outlives this `run_in_state_internal` call, which resets
        // `run_state` back to `RunState::Running` under `self.write()` (via `scopeguard::guard`)
        // before returning.
        let result = unsafe {
            let run_state = RunState::Event(crate::task::EventRef::new(guard.event()));
            self.run_in_state_internal(run_state, || {
                notified = true;
                guard.notify_and_block_until(wake_event, new_owner, deadline).map_err(|e| match e {
                    WakeReason::Interrupted => errno!(EINTR),
                    WakeReason::DeadlineExpired => errno!(ETIMEDOUT),
                })
            })
        };
        if !notified {
            wake_event.notify();
        }
        result
    }

    /// Determine namespace node indicated by the dir_fd.
    ///
    /// Returns the namespace node and the path to use relative to that node.
    pub fn resolve_dir_fd<'a>(
        &self,
        dir_fd: FdNumber,
        mut path: &'a FsStr,
        flags: ResolveFlags,
    ) -> Result<(NamespaceNode, &'a FsStr), Errno> {
        let path_is_absolute = path.starts_with(b"/");
        if path_is_absolute {
            if flags.contains(ResolveFlags::BENEATH) {
                return error!(EXDEV);
            }
            while path.starts_with(b"/") {
                path = &path[1..];
            }
        }

        let dir = if path_is_absolute && !flags.contains(ResolveFlags::IN_ROOT) {
            self.fs().root()
        } else if dir_fd == FdNumber::AT_FDCWD {
            self.fs().cwd()
        } else {
            // O_PATH allowed for:
            //
            //   Passing the file descriptor as the dirfd argument of
            //   openat() and the other "*at()" system calls.  This
            //   includes linkat(2) with AT_EMPTY_PATH (or via procfs
            //   using AT_SYMLINK_FOLLOW) even if the file is not a
            //   directory.
            //
            // See https://man7.org/linux/man-pages/man2/open.2.html
            let file = self.get_file_allowing_opath(dir_fd)?;
            file.name.clone()
        };

        // `AT_EMPTY_PATH` is the only case where both `path_is_absolute` and `!path.is_empty()`
        // are false; `!path.is_empty()` alone is not sufficient because `/` strips to empty.
        let result = if (path_is_absolute || !path.is_empty()) && !dir.entry.node.is_dir() {
            error!(ENOTDIR)
        } else if !path.is_empty() {
            dir.check_access(self, AccessCheck::for_internal(Access::EXEC))
        } else {
            Ok(())
        };
        if let Err(e) = result {
            confirm_fs_syscall_trace_if(|| dir.entry.node.fs().is_storage_backed());
            return Err(e);
        }
        Ok((dir, path.into()))
    }

    /// A convenient wrapper for opening files relative to FdNumber::AT_FDCWD.
    ///
    /// Returns a FileHandle but does not install the FileHandle in the FdTable
    /// for this task.
    pub fn open_file(&self, path: &FsStr, flags: OpenFlags) -> Result<FileHandle, Errno> {
        if flags.contains(OpenFlags::CREAT) {
            // In order to support OpenFlags::CREAT we would need to take a
            // FileMode argument.
            return error!(EINVAL);
        }
        self.open_file_at(
            FdNumber::AT_FDCWD,
            path,
            flags,
            FileMode::default(),
            ResolveFlags::empty(),
        )
    }

    /// Opens an executable or interpreter file for binary execution.
    ///
    /// This method is intended for opening initial executables, script interpreters (`#!`),
    /// and ELF dynamic linkers (`PT_INTERP`).
    ///
    /// Resolves the target [`NamespaceNode`] and verifies that it is a regular file before opening
    /// it, avoiding unintended driver initialization on device nodes or blocking on FIFOs. Returns
    /// [`EACCES`] if the target is not a regular file, or [`ELOOP`] if [`OpenFlags::NOFOLLOW`] was
    /// specified and the target is a symbolic link.
    ///
    /// Opens the file for execution, verifying DAC execute permissions and filesystem mount
    /// `MS_NOEXEC`.
    ///
    /// Returns an [`Arc<FileMapping>`] with an execution write guard.
    pub fn open_file_for_exec(
        &self,
        dir_fd: FdNumber,
        path: &FsStr,
        flags: OpenFlags,
    ) -> Result<Arc<FileMapping>, Errno> {
        debug_assert!(
            (flags & !(OpenFlags::RDONLY | OpenFlags::NOFOLLOW)).is_empty(),
            "unexpected flags passed to open_file_for_exec: {flags:?}"
        );
        if !(flags & !(OpenFlags::RDONLY | OpenFlags::NOFOLLOW)).is_empty() {
            return error!(EINVAL);
        }

        let (dir, path) = self.resolve_dir_fd(dir_fd, path, ResolveFlags::empty())?;
        let nofollow = flags.contains(OpenFlags::NOFOLLOW);
        let mut context =
            LookupContext::new(if nofollow { SymlinkMode::NoFollow } else { SymlinkMode::Follow });
        context.update_for_path(path);
        let name = self.lookup_path(&mut context, dir, path)?;
        confirm_fs_syscall_trace_if(|| name.entry.node.fs().is_storage_backed());

        // From <https://man7.org/linux/man-pages/man2/execveat.2.html>:
        //
        //   ELOOP  flags includes AT_SYMLINK_NOFOLLOW and the file identified by
        //          dirfd and pathname is a symbolic link.
        if nofollow && name.entry.node.info().mode.is_lnk() {
            return error!(ELOOP);
        }

        // From <https://man7.org/linux/man-pages/man2/execve.2.html>:
        //
        //   EACCES The file or a script interpreter is not a regular file.
        if !name.entry.node.is_reg() {
            return error!(EACCES);
        }

        // From <https://man7.org/linux/man-pages/man2/execve.2.html>:
        //
        //   EACCES Execute permission is denied for the file or a script or ELF
        //          interpreter.
        //
        //   EACCES The filesystem is mounted noexec.
        let file = name.open(self, OpenAccessCheck::for_exec())?;
        let backing_files = file.backing_files();
        if !file.can_exec() || backing_files.iter().any(|backing| !backing.can_exec()) {
            return error!(EACCES);
        }
        FileMapping::new_with_backing_files(
            file,
            &backing_files,
            Some(FileWriteGuardMode::ExecMapping),
        )
    }

    /// Resolves a path for open.
    ///
    /// If the final path component points to a symlink, the symlink is followed (as long as
    /// the symlink traversal limit has not been reached).
    ///
    /// If the final path component (after following any symlinks, if enabled) does not exist,
    /// and `flags` contains `OpenFlags::CREAT`, a new node is created at the location of the
    /// final path component.
    ///
    /// Returns the resolved node together with its [`CreationStatus`] (`CreationStatus::Created`
    /// carries any mount write guard acquired during creation so callers can keep the mount
    /// writable through opening the node).
    fn resolve_open_path(
        &self,
        context: &mut LookupContext,
        dir: &NamespaceNode,
        path: &FsStr,
        mode: FileMode,
        flags: OpenFlags,
    ) -> Result<(NamespaceNode, CreationStatus), Errno> {
        context.update_for_path(path);
        let mut parent_content = context.with(SymlinkMode::Follow, context.directory_mode);
        let (parent, basename) = self.lookup_parent(&mut parent_content, dir, path)?;
        context.remaining_follows = parent_content.remaining_follows;

        let must_create = flags.contains(OpenFlags::CREAT) && flags.contains(OpenFlags::EXCL);

        // Lookup the child, without following a symlink or expecting it to be a directory.
        let mut child_context = context.with(SymlinkMode::NoFollow, DirectoryMode::AllowAny);

        let child = if flags.contains(OpenFlags::CREAT)
            && context.directory_mode != DirectoryMode::MustBeDirectory
            && !DirEntry::is_reserved_name(basename)
        {
            // When creating, look up and create the child in a single step under the parent's
            // children lock, like Linux's lookup_open(). A separate lookup first would just be
            // repeated under the lock, which costs an extra round trip on remote filesystems.
            match parent.open_create_node(
                self,
                basename,
                mode.with_type(FileMode::IFREG),
                DeviceId::NONE,
            ) {
                Ok((child, status @ CreationStatus::Created(_))) => {
                    confirm_fs_syscall_trace_if(|| child.entry.node.fs().is_storage_backed());
                    return Ok((child, status));
                }
                Ok((child, CreationStatus::Existed)) => {
                    // The child already exists. Resolve the node that was found rather than looking it
                    // up again, which would revalidate it a second time. O_EXCL is only checked below,
                    // after mounts have been entered, so that RESOLVE_NO_XDEV takes precedence over
                    // EEXIST, as in Linux.
                    parent.resolve_child(self, &mut child_context, child)
                }
                Err(e) => Err(e),
            }
        } else {
            parent.lookup_child(self, &mut child_context, basename)
        };

        match &child {
            Ok(name) => confirm_fs_syscall_trace_if(|| name.entry.node.fs().is_storage_backed()),
            Err(_) => confirm_fs_syscall_trace_if(|| parent.entry.node.fs().is_storage_backed()),
        }

        match child {
            Ok(name) => {
                if name.entry.node.is_lnk() {
                    if context.symlink_mode == SymlinkMode::NoFollow {
                        if flags.contains(OpenFlags::PATH) {
                            // When O_PATH is specified in flags, if pathname is a symbolic link
                            // and the O_NOFOLLOW flag is also specified, then the call returns
                            // a file descriptor referring to the symbolic link.
                            // See https://man7.org/linux/man-pages/man2/openat.2.html
                            //
                            // If the trailing component (i.e., basename) of
                            // pathname is a symbolic link, how.resolve contains
                            // RESOLVE_NO_SYMLINKS, and how.flags contains both
                            // O_PATH and O_NOFOLLOW, then an O_PATH file
                            // descriptor referencing the symbolic link will be
                            // returned.
                            // See https://man7.org/linux/man-pages/man2/openat2.2.html
                            return Ok((name, CreationStatus::Existed));
                        }
                        if must_create {
                            // Since `must_create` is set, and a node was found, this returns EEXIST
                            // instead of ELOOP.
                            return error!(EEXIST);
                        }
                        // flags specified O_NOFOLLOW, but not O_PATH.
                        return error!(ELOOP);
                    }

                    match name.resolve_symlink(self, context)? {
                        ResolvedSymlink::Path(dir, path) => {
                            self.resolve_open_path(context, &dir, path.as_ref(), mode, flags)
                        }
                        ResolvedSymlink::Node(target) => {
                            confirm_fs_syscall_trace_if(|| {
                                target.entry.node.fs().is_storage_backed()
                            });
                            if target.entry.node.is_lnk() {
                                return error!(ELOOP);
                            }
                            Ok((target, CreationStatus::Existed))
                        }
                    }
                } else {
                    if must_create {
                        return error!(EEXIST);
                    }
                    Ok((name, CreationStatus::Existed))
                }
            }
            Err(e)
                if e == errno!(ENOENT)
                    && flags.contains(OpenFlags::CREAT)
                    && context.directory_mode == DirectoryMode::MustBeDirectory =>
            {
                // A path that must be a directory is not created. Other children that did not
                // exist were created above.
                error!(EISDIR)
            }
            Err(e) => Err(e),
        }
    }

    /// The primary entry point for opening files relative to a task.
    ///
    /// Absolute paths are resolve relative to the root of the FsContext for
    /// this task. Relative paths are resolve relative to dir_fd. To resolve
    /// relative to the current working directory, pass FdNumber::AT_FDCWD for
    /// dir_fd.
    ///
    /// Returns a FileHandle but does not install the FileHandle in the FdTable
    /// for this task.
    pub fn open_file_at(
        &self,
        dir_fd: FdNumber,
        path: &FsStr,
        flags: impl Into<OpenAccessCheck>,
        mode: FileMode,
        resolve_flags: ResolveFlags,
    ) -> Result<FileHandle, Errno> {
        if path.is_empty() {
            return error!(ENOENT);
        }

        let (dir, path) = self.resolve_dir_fd(dir_fd, path, resolve_flags)?;
        self.open_namespace_node_at(dir, path, flags, mode, resolve_flags)
    }

    pub fn open_namespace_node_at(
        &self,
        dir: NamespaceNode,
        path: &FsStr,
        open_check: impl Into<OpenAccessCheck>,
        mode: FileMode,
        resolve_flags: ResolveFlags,
    ) -> Result<FileHandle, Errno> {
        let open_check = open_check.into();
        let flags = normalize_open_flags(open_check.open_flags());
        validate_tmpfile_flags(flags)?;

        let nofollow = flags.contains(OpenFlags::NOFOLLOW);
        let must_create = flags.contains(OpenFlags::CREAT) && flags.contains(OpenFlags::EXCL);

        let symlink_mode =
            if nofollow || must_create { SymlinkMode::NoFollow } else { SymlinkMode::Follow };

        let resolve_base = match (
            resolve_flags.contains(ResolveFlags::BENEATH),
            resolve_flags.contains(ResolveFlags::IN_ROOT),
        ) {
            (false, false) => ResolveBase::None,
            (true, false) => ResolveBase::Beneath(dir.clone()),
            (false, true) => ResolveBase::InRoot(dir.clone()),
            (true, true) => return error!(EINVAL),
        };

        let mut context = LookupContext {
            symlink_mode,
            remaining_follows: MAX_SYMLINK_FOLLOWS,
            directory_mode: if flags.contains(OpenFlags::DIRECTORY) {
                DirectoryMode::MustBeDirectory
            } else {
                DirectoryMode::AllowAny
            },
            resolve_flags,
            resolve_base,
        };
        let (name, creation_status) =
            match self.resolve_open_path(&mut context, &dir, path, mode, flags) {
                Ok(resolved) => resolved,
                Err(e) => {
                    let mut abs_path = dir.path(&self.fs());
                    abs_path.extend(&**path);
                    track_file_not_found(abs_path);
                    return Err(e);
                }
            };

        self.open_resolved_namespace_node(
            name,
            open_check,
            mode,
            context.directory_mode,
            creation_status,
        )
    }

    /// Opens a previously resolved [`NamespaceNode`], creating an unnamed temporary file if
    /// `OpenFlags::TMPFILE` is set and enforcing `O_EXCL`, node-type checks, DAC/LSM open checks,
    /// and deferred `O_TRUNC` semantics matching [`Self::open_namespace_node_at`]. `mode` is only
    /// used when `OpenFlags::TMPFILE` is set; non-`TMPFILE` checks inspect node type rather than
    /// file permission bits.
    pub(crate) fn open_resolved_namespace_node(
        &self,
        name: NamespaceNode,
        open_check: impl Into<OpenAccessCheck>,
        mode: FileMode,
        directory_mode: DirectoryMode,
        creation_status: CreationStatus,
    ) -> Result<FileHandle, Errno> {
        let open_check = open_check.into();
        let flags = normalize_open_flags(open_check.open_flags());
        validate_tmpfile_flags(flags)?;
        let opath = flags.contains(OpenFlags::PATH);

        // Strip `O_TRUNC` before opening the node so filesystems (e.g. FUSE without
        // `FUSE_ATOMIC_O_TRUNC`, OverlayFS) do not truncate or perform metadata-only copy-up
        // before `ETXTBSY` and `security::file_open()` checks complete; truncation is performed
        // explicitly below via `truncate_after_open()`.
        let open_flags = flags - OpenFlags::TRUNC;

        if flags.contains(OpenFlags::TMPFILE) {
            if !name.entry.node.is_dir() {
                return error!(ENOTDIR);
            }
            let _open_write_guard = name.mount.try_add_writer()?;
            let tmpfile = name.create_tmpfile(self, mode.with_type(FileMode::IFREG), flags)?;
            let file = tmpfile.open(self, OpenAccessCheck::skip(open_flags))?;
            security::file_open(self, &file)?;
            return Ok(file);
        }

        let is_created = matches!(creation_status, CreationStatus::Created(_));
        if !is_created && flags.contains(OpenFlags::CREAT | OpenFlags::EXCL) {
            return error!(EEXIST);
        }

        // Validate node type using lock-free helpers for both newly created and existing nodes so
        // direct callers passing non-regular created nodes still enforce symlink/directory checks.
        let node = &name.entry.node;
        if !opath && node.is_lnk() {
            return error!(ELOOP);
        }
        if node.is_dir() {
            if flags.can_write()
                || (!is_created && flags.contains(OpenFlags::CREAT))
                || flags.contains(OpenFlags::TRUNC)
            {
                return error!(EISDIR);
            }
            if flags.contains(OpenFlags::DIRECT) {
                return error!(EINVAL);
            }
        } else if directory_mode == DirectoryMode::MustBeDirectory
            || flags.contains(OpenFlags::DIRECTORY)
        {
            return error!(ENOTDIR);
        }

        let (open_access_check, should_truncate, _open_write_guard) = match creation_status {
            CreationStatus::Created(write_guard) => {
                // Newly created files skip open-time DAC checks and truncation:
                // From <https://man7.org/linux/man-pages/man2/open.2.html>
                //
                // > Note that mode applies only to future accesses of the newly created file; the
                // > open() call that creates a read-only file may well return a read/write file
                // > descriptor.
                (OpenAccessCheck::skip(open_flags), false, write_guard)
            }
            CreationStatus::Existed => {
                let should_truncate = flags.contains(OpenFlags::TRUNC) && node.is_reg();
                let open_access_check = match open_check.access_check() {
                    Some(mut access_check) => {
                        if should_truncate
                            && !access_check
                                .permission_flags()
                                .contains(security::PermissionFlags::WRITE)
                        {
                            // Require write access during open-time permission checks even for
                            // non-writable opens such as `O_RDONLY | O_TRUNC` (see
                            // `OpenTest.CanTruncateReadOnly`), while preserving `APPEND` on
                            // `O_WRONLY | O_APPEND | O_TRUNC` so open-time `append` checks still
                            // run before creating a file handle (with full `write` checked below
                            // via `check_setattr_access()`).
                            access_check =
                                access_check.with_permissions(security::PermissionFlags::WRITE);
                        }
                        OpenAccessCheck::new(open_flags, access_check)
                    }
                    None => OpenAccessCheck::skip(open_flags),
                };
                (open_access_check, should_truncate, None)
            }
        };
        let file = name.open(self, open_access_check)?;

        // If the new `FileHandle` represents an open file (rather than a handle to a location in
        // the virtual file system, as created with `O_PATH`), then LSM permission checks may be
        // required.
        if !opath {
            security::file_open(self, &file)?;
        }

        if should_truncate {
            // Defer `O_TRUNC` truncation until after open-time DAC, `O_NOATIME`, and
            // `security::file_open()` checks succeed so a failing `open()` never modifies file
            // size or clears privilege bits.
            //
            // Run `check_setattr_access()` with `Some(&file)` so LSM `setattr(SIZE)` `write`
            // checks still run for `O_WRONLY | O_APPEND | O_TRUNC`, OverlayFS mounter checks, and
            // filesystems like FUSE without `default_permissions` that skip `FsNode::check_access`.
            if open_check.access_check().is_some() {
                name.entry.node.check_setattr_access(
                    self,
                    FsNodeAttrFlags::SIZE,
                    Some(&file),
                    (&name.entry).into(),
                )?;
            }
            // You might think we should check `file.can_write()` at this point, which is what the
            // docs suggest, but apparently we are supposed to truncate the file if this task can
            // write to the underlying node, even if we are opening the file as read-only. See
            // `OpenTest.CanTruncateReadOnly`.
            name.truncate_after_open(self)?;
        }

        Ok(file)
    }

    /// A wrapper for FsContext::lookup_parent_at that resolves the given
    /// dir_fd to a NamespaceNode.
    ///
    /// Absolute paths are resolve relative to the root of the FsContext for
    /// this task. Relative paths are resolve relative to dir_fd. To resolve
    /// relative to the current working directory, pass FdNumber::AT_FDCWD for
    /// dir_fd.
    pub fn lookup_parent_at<'a>(
        &self,
        context: &mut LookupContext,
        dir_fd: FdNumber,
        path: &'a FsStr,
    ) -> Result<(NamespaceNode, &'a FsStr), Errno> {
        let (dir, path) = self.resolve_dir_fd(dir_fd, path, ResolveFlags::empty())?;
        self.lookup_parent(context, &dir, path)
    }

    /// Lookup the parent of a namespace node.
    ///
    /// Consider using Task::open_file_at or Task::lookup_parent_at rather than
    /// calling this function directly.
    ///
    /// This function resolves all but the last component of the given path.
    /// The function returns the parent directory of the last component as well
    /// as the last component.
    ///
    /// If path is empty, this function returns dir and an empty path.
    /// Similarly, if path ends with "." or "..", these components will be
    /// returned along with the parent.
    ///
    /// The returned parent might not be a directory.
    pub fn lookup_parent<'a>(
        &self,
        context: &mut LookupContext,
        dir: &NamespaceNode,
        path: &'a FsStr,
    ) -> Result<(NamespaceNode, &'a FsStr), Errno> {
        context.update_for_path(path);

        let components = split_path(path);
        if components.is_empty() {
            return Ok((dir.clone(), Default::default()));
        }
        let result = dir.lookup_children(self, context, &components[0..components.len() - 1])?;
        Ok((result, components.last().unwrap()))
    }

    /// Lookup a namespace node.
    ///
    /// Consider using Task::open_file_at or Task::lookup_parent_at rather than
    /// calling this function directly.
    ///
    /// This function resolves the component of the given path.
    pub fn lookup_path(
        &self,
        context: &mut LookupContext,
        dir: NamespaceNode,
        path: &FsStr,
    ) -> Result<NamespaceNode, Errno> {
        let components = split_path(path);
        dir.lookup_children(self, context, &components)
    }

    /// Lookup a namespace node starting at the root directory.
    ///
    /// Resolves symlinks.
    pub fn lookup_path_from_root(&self, path: &FsStr) -> Result<NamespaceNode, Errno> {
        let mut context = LookupContext::default();
        self.lookup_path(&mut context, self.fs().root(), path)
    }

    pub fn exec(
        &mut self,
        executable: Arc<FileMapping>,
        path: CString,
        mut argv: Vec<CString>,
        environ: Vec<CString>,
    ) -> Result<(), Errno> {
        // Match Linux `execve(2)` behavior: ensure `argv` is non-empty so `argc >= 1` and
        // `argv[0]` is never `NULL` directly adjacent to `envp[0]` on the initial user stack,
        // even for non-syscall callers.
        if argv.is_empty() {
            argv.push(CString::default());
        }

        // Declared before `writable_creds` so old address space mappings drop at `Unlocked` even
        // if `finish_exec` returns an error before committing credentials.
        let mut old_mappings = None;
        // Serialize against `ptrace_attach` (which holds `Task::lock_creds()` across
        // `check_ptrace_access_mode`, `do_attach`, and initial `SIGSTOP` delivery) by holding
        // the credentials write lock across the entire `exec` and `TRACEEXEC` ptrace event setup.
        let task = Arc::clone(&self.task);
        let writable_creds =
            task.write_current_task_creds(self).map_eintr(|| errno!(ERESTARTNOINTR))?;

        // Evaluate LSM access checks and domain transitions (`bprm_creds_for_exec`) against the
        // initial executable before resolving `#!` scripts, so that script execution transitions
        // to the domain determined by the script file rather than its interpreter. Once `#!`
        // scripts are resolved to the target ELF binary, apply SUID/SGID and file capabilities
        // (`bprm_creds_from_file`) and validate `PT_INTERP` before committing the exec.
        let mut resolved_program = ResolvedProgram::new(self, executable, path, argv, environ);
        security::bprm_creds_for_exec(self, &mut resolved_program)?;
        resolve_executable(self, &mut resolved_program)?;
        security::bprm_creds_from_file(self, &mut resolved_program)?;
        resolve_elf_interpreter(self, &mut resolved_program)?;

        if self.thread_group().read().tasks_count() > 1 {
            track_stub!(TODO("https://fxbug.dev/297434895"), "exec on multithread process");
            return error!(EINVAL);
        }

        // Commit the exec. Failures after this point are unrecoverable.
        let exec_result = self.finish_exec(resolved_program, &mut old_mappings);

        // Prepare the `TRACEEXEC` ptrace event while still holding `writable_creds` to serialize
        // `exec` and `ptrace` attach operations, then drop the lock and clean up the old address
        // space at `Unlocked` before delivering `SIGSEGV` or blocking.
        let block_for_ptrace = exec_result.map(|()| {
            let tid = self.get_tid() as u64;
            self.ptrace().prepare_event(PtraceOptions::TRACEEXEC, tid)
        });
        drop(writable_creds);

        // Flush any closed `O_CLOEXEC` or inaccessible descriptors before dropping the previous
        // address space's mappings (and joining any AIO workers) at `Unlocked`. Dropping
        // `old_mappings` outside `TaskExecUpdateLock` and `TaskCredsLock` ensures that releasing
        // the old `MemoryManager` (or its executable `DirEntry`) cannot invert lock ordering.
        self.trigger_delayed_releaser();
        drop(old_mappings);

        let block_for_ptrace = match block_for_ptrace {
            Ok(block_for_ptrace) => block_for_ptrace,
            Err(err) => {
                log_warn!("unrecoverable error in exec: {err:?}");
                send_standard_signal(self, SignalInfo::forced(SIGSEGV));
                return Err(err);
            }
        };

        if block_for_ptrace {
            self.block_if_stopped();
        }
        self.signal_vfork();
        self.task.thread_group.sync_syscall_log_level();

        Ok(())
    }

    /// After the memory is unmapped, any failure in exec is unrecoverable and results in the
    /// process crashing. This function is for that second half; any error returned from this
    /// function will be considered unrecoverable.
    fn finish_exec(
        &mut self,
        resolved_program: ResolvedProgram,
        old_mappings: &mut Option<ExecOldMappings>,
    ) -> Result<(), Errno> {
        // From <https://man7.org/linux/man-pages/man2/execve.2.html>:
        //
        //   The dispositions of any signals that are being caught are reset to the
        //   default (signal(7)).
        //
        // Unshare and reset signal actions before fallible steps and before committing new
        // credentials so that neither this reset, a subsequent SELinux `siginh` reset, nor a
        // forced `SIGSEGV` on unrecoverable exec failure can mutate a peer's table (when cloned
        // with `CLONE_SIGHAND` without `CLONE_THREAD`), and so signal actions are never shared
        // across `execve(2)`.
        self.thread_group().reset_signal_actions_for_exec();

        // Now that the exec will definitely finish (or crash), notify owners of
        // locked futexes for the current process, which will be impossible to
        // update after process image is replaced.  See get_robust_list(2).
        self.notify_robust_list();

        // Tear down the old address space and create a new one for the resolved ELF.
        let new_mm = MemoryManager::exec(
            self.thread_group().root_vmar.unowned(),
            self.mm().ok().cloned(),
            resolved_program.file.name().clone(),
            old_mappings,
        )?;

        // From <https://man7.org/linux/man-pages/man2/execve.2.html>:
        //
        //   The process's "dumpable" attribute is set to the value 1,
        //   unless a set-user-ID program, a set-group-ID program, or a
        //   program with capabilities is being executed, in which case the
        //   dumpable flag may instead be reset to the value in
        //   /proc/sys/fs/suid_dumpable, in the circumstances described
        //   under PR_SET_DUMPABLE in prctl(2).
        let dumpable = if resolved_program.secure_exec {
            self.kernel().system_limits.suid_dumpable.load()
        } else {
            DumpPolicy::User
        };
        new_mm.dumpable.store(dumpable);

        // From <https://man7.org/linux/man-pages/man2/execve.2.html>:
        //
        //   All threads other than the calling thread are destroyed during an
        //   execve(). Mutual exclusion locks, condition variables, and other
        //   pthreads objects are not preserved.
        //
        // TODO(https://fxbug.dev/297434895): Implement thread destruction.

        // Filesystem context sharing (via CLONE_FS with clone(2)) is preserved across
        // execve under Linux, as verified by `CloneAndExecTest.ExecDoesNotUnshareCloneFs`.

        // From <https://man7.org/linux/man-pages/man2/execve.2.html>:
        //
        //   If the calling process was sharing its file descriptor table (via
        //   the use of CLONE_FILES with clone(2)), then this sharing is undone.
        self.running_state().unshare_files(self);
        self.files().exec();

        // From <https://man7.org/linux/man-pages/man2/PR_SET_PDEATHSIG.2const.html>:
        //
        //   It is also (since Linux 2.4.36 / 2.6.23) cleared when
        //   executing a set-user-ID or set-group-ID binary, or a binary that
        //   has associated capabilities (see capabilities(7)); otherwise, this
        //   value is preserved across execve(2).
        if resolved_program.secure_exec {
            self.thread_group().write().set_parent_death_signal(None);
        }

        {
            let mut state = self.write();
            state.set_sigaltstack(None);
            state.robust_list_head = RobustListHeadPtr::default();
        }

        self.set_command_name(resolved_program.command_name());

        security::bprm_committing_creds(self, &resolved_program)?;

        let new_creds = Arc::new(resolved_program.creds.clone());
        {
            // Publish the new `MemoryManager` (with its updated `dumpable` policy) and new
            // credentials atomically with respect to `Task::exec_snapshot()` and
            // `CurrentTask::mm_access()`, so ptrace access checks never pair the old credentials
            // with the new address space (or vice versa).
            //
            // Signal-action and file-descriptor table changes above
            // (`reset_signal_actions_for_exec`, `unshare_files`, close-on-exec, and LSM
            // revocation) happen before this window; they replace shared `SignalActions` /
            // `FdTable` `Arc`s and only reset caught handlers or close / remap-to-null
            // descriptors from the old image rather than exposing state from the new program.
            //
            // Retaining an `Arc` in `old_mappings` until dropped after all exec locks are released
            // avoids running `Drop` for `MemoryManager` under `exec_update_lock`, and
            // `mm.update()` also skips `old_mm.exit_aio()` (which acquires `mm.state` locks)
            // because `MemoryManager::exec()` has already cleared `old_mm.has_aio_contexts`, so
            // updating `mm` here acquires no inner locks.
            let _exec_update_guard = self.thread_group().exec_update_lock.write();
            self.running_state().mm.update(new_mm.clone());
            self.publish_creds(new_creds);
        }
        self.mm = Some(new_mm);
        self.update_proc_pid_directory_ownership();

        // From <https://man7.org/linux/man-pages/man2/execve.2.html>:
        //
        //   POSIX timers (timer_create(2)) are not preserved.
        self.thread_group().timers.reset_for_exec(self);

        security::bprm_committed_creds(self)?;

        let start_info = load_executable(self, resolved_program)?;

        let regs: zx_restricted_state_t = start_info.into();
        self.thread_state.registers.load(regs);
        self.thread_state.extended_pstate.reset();

        // The exit signal (and that of the children) is reset to SIGCHLD.
        {
            let mut thread_group_state = self.thread_group().write();
            thread_group_state.exit_signal = Some(SIGCHLD);
            for child in thread_group_state.children() {
                // This allow_subclass is safe because locking parent then child strictly
                // follows the top-down traversal of the thread group tree, which cannot form
                // cycles.
                let _token = starnix_sync::allow_subclass();
                let mut child_state = child.write();
                child_state.exit_signal = Some(SIGCHLD);
            }
        }

        self.thread_group().write().did_exec = true;

        Ok(())
    }

    pub fn set_command_name(&self, new_name: TaskCommand) {
        if !self.task.set_command_name(new_name.clone()) {
            return;
        }
        let leader_command = if self.is_leader() {
            new_name.clone()
        } else {
            self.thread_group().read().leader_command()
        };
        starnix_logging::set_current_task_info(new_name, leader_command, self.pid.id, self.tid.id);
    }

    pub fn add_seccomp_filter(
        &mut self,
        code: Vec<sock_filter>,
        flags: u32,
    ) -> Result<SyscallResult, Errno> {
        let mut notifier = None;
        if flags & SECCOMP_FILTER_FLAG_NEW_LISTENER != 0 {
            notifier = Some(SeccompFilterContainer::create_notifier());
        }

        let new_filter = Arc::new(SeccompFilter::from_cbpf(
            &code,
            self.thread_group().next_seccomp_filter_id.add(1),
            flags & SECCOMP_FILTER_FLAG_LOG != 0,
            notifier.clone(),
        )?);

        let mut maybe_fd: Option<FdNumber> = None;
        if let Some(notifier) = notifier {
            maybe_fd = Some(SeccompFilterContainer::register_listener(self, notifier)?);
        }

        // We take the process lock here because we can't change any of the threads
        // while doing a tsync.  So, you hold the process lock while making any changes.
        let state = self.thread_group().write();

        if self.seccomp_filter_state.get() == SeccompStateValue::Strict {
            return error!(EINVAL);
        }

        if flags & SECCOMP_FILTER_FLAG_TSYNC != 0 {
            // TSYNC synchronizes all filters for all threads in the current process to
            // the current thread's

            // We collect the filters for the current task upfront to save us acquiring
            // the task's lock a lot of times below.
            let mut filters: SeccompFilterContainer = self.read().seccomp_filters.clone();

            // For TSYNC to work, all of the other thread filters in this process have to
            // be a prefix of this thread's filters, and none of them can be in
            // strict mode.
            let tasks = state.tasks();
            for task in &tasks {
                if task.tid.id == self.tid.id {
                    continue;
                }
                let other_task_state = task.read();

                // Target threads cannot be in SECCOMP_MODE_STRICT
                if task.seccomp_filter_state.get() == SeccompStateValue::Strict {
                    return Self::seccomp_tsync_error(task.tid.id, flags);
                }

                // Target threads' filters must be a subsequence of this thread's
                if !other_task_state.seccomp_filters.can_sync_to(&filters) {
                    return Self::seccomp_tsync_error(task.tid.id, flags);
                }
            }

            // Now that we're sure we're allowed to do so, add the filter to all threads.
            filters.add_filter(new_filter, code.len() as u16)?;

            for task in &tasks {
                let mut other_task_state = task.write();

                other_task_state.enable_no_new_privs();
                other_task_state.seccomp_filters = filters.clone();
                other_task_state.set_seccomp_user_defined(&state)?;
            }
        } else {
            let mut task_state = self.task.write();

            task_state.seccomp_filters.add_filter(new_filter, code.len() as u16)?;
            task_state.set_seccomp_user_defined(&state)?;
        }

        if let Some(fd) = maybe_fd { Ok(fd.into()) } else { Ok(().into()) }
    }

    #[inline]
    pub fn run_seccomp_filters(
        &mut self,
        syscall: &Syscall,
    ) -> Option<Result<SyscallResult, Errno>> {
        if self.seccomp_filter_state.is_syscall_always_allowed(syscall.decl.number) {
            return None;
        }
        self.run_seccomp_filters_slow(syscall)
    }

    #[cold]
    #[inline(never)]
    fn run_seccomp_filters_slow(
        &mut self,
        syscall: &Syscall,
    ) -> Option<Result<SyscallResult, Errno>> {
        // Implementation of SECCOMP_FILTER_STRICT, which has slightly different semantics
        // from user-defined seccomp filters.
        if self.seccomp_filter_state.get() == SeccompStateValue::Strict {
            return SeccompState::do_strict(self, syscall);
        }

        // Run user-defined seccomp filters
        let result = self.task.read().seccomp_filters.run_all(self, syscall);

        SeccompState::do_user_defined(result, self, syscall)
    }

    fn seccomp_tsync_error(id: i32, flags: u32) -> Result<SyscallResult, Errno> {
        // By default, TSYNC indicates failure state by returning the first thread
        // id not to be able to sync, rather than by returning -1 and setting
        // errno.  However, if TSYNC_ESRCH is set, it returns ESRCH.  This
        // prevents conflicts with fact that SECCOMP_FILTER_FLAG_NEW_LISTENER
        // makes seccomp return an fd.
        if flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH != 0 { error!(ESRCH) } else { Ok(id.into()) }
    }

    // Notify all futexes in robust list.  The robust list is in user space, so we
    // are very careful about walking it, and there are a lot of quiet returns if
    // we fail to walk it.
    // TODO(https://fxbug.dev/297374796): This only sets the FUTEX_OWNER_DIED bit; it does
    // not wake up a waiter.
    pub fn notify_robust_list(&self) {
        let task_state = self.write();
        let robust_list_addr = task_state.robust_list_head.addr();
        if robust_list_addr == UserAddress::NULL {
            // No one has called set_robust_list.
            return;
        }
        let robust_list_res =
            self.read_object(task_state.robust_list_head).map(RobustListHead::from);

        let head = if let Ok(head) = robust_list_res {
            head
        } else {
            return;
        };

        let offset = head.futex_offset;

        let mut entries_count = 0;
        let mut curr_ptr = head.list.next;
        while curr_ptr.addr() != robust_list_addr.into() && entries_count < ROBUST_LIST_LIMIT {
            let curr_ref = self.read_object(curr_ptr).map(RobustList::from);

            let curr = if let Ok(curr) = curr_ref {
                curr
            } else {
                return;
            };

            let Some(futex_base) = curr_ptr.addr().checked_add_signed(offset) else {
                return;
            };

            let futex_addr = match FutexAddress::try_from(futex_base) {
                Ok(addr) => addr,
                Err(_) => {
                    return;
                }
            };

            let Ok(mm) = self.mm() else {
                log_error!("Asked to notify robust list futexes in system task.");
                return;
            };
            let Ok(mut futex) = mm.atomic_load_u32_relaxed(futex_addr) else {
                return;
            };

            while (futex & FUTEX_TID_MASK) as i32 == self.tid.id {
                let owner_died = FUTEX_OWNER_DIED | futex;
                match mm.atomic_compare_exchange_weak_u32_acq_rel(futex_addr, futex, owner_died) {
                    CompareExchangeResult::Success => break,
                    CompareExchangeResult::Stale { observed } => futex = observed,
                    CompareExchangeResult::Error(_) => return,
                }
            }
            curr_ptr = curr.next;
            entries_count += 1;
        }
    }

    pub(crate) fn handle_page_fault(
        &self,
        decoded: PageFaultExceptionReport,
        status: zx::Status,
    ) -> ExceptionResult {
        if let Ok(mm) = self.mm() {
            mm.handle_page_fault(decoded, status)
        } else {
            panic!(
                "system task is handling a major page fault status={:?}, report={:?}",
                status, decoded
            );
        }
    }

    /// Processes a Zircon exception associated with this task.
    pub fn process_exception(&self, report: &zx::ExceptionReport) -> ExceptionResult {
        if let Some(result) = handle_hardware_exception(self, report) {
            return result;
        }

        match report.ty {
            zx::ExceptionType::General => {
                log_error!("Unrecognized general exception: {:?}", report);
                ExceptionResult::Signal(SignalInfo::kernel(SIGILL))
            }
            zx::ExceptionType::ProcessNameChanged => {
                log_error!("Received unexpected process name changed exception");
                ExceptionResult::Handled
            }
            zx::ExceptionType::ProcessStarting
            | zx::ExceptionType::ThreadStarting
            | zx::ExceptionType::ThreadExiting => {
                log_error!("Received unexpected task lifecycle exception");
                ExceptionResult::Signal(SignalInfo::kernel(SIGSYS))
            }
            zx::ExceptionType::PolicyError(zx::PolicyCode::SpinDetection { cpu }) => {
                // A diagnostic from the Zircon scheduler and not an error in the task: the
                // thread kept a CPU busy while other threads on it did not run. Resume it.
                // The syscall loop requests a backtrace of the thread.
                let registers = &self.thread_state.registers;
                log_warn!(
                    cpu;
                    "Zircon reported this thread for keeping a CPU busy (pc {:#x}, sp {:#x})",
                    registers.instruction_pointer_register(),
                    registers.stack_pointer_register()
                );
                ExceptionResult::Handled
            }
            zx::ExceptionType::PolicyError(policy_code) => {
                log_error!(policy_code:?; "Received Zircon policy error exception");
                ExceptionResult::Signal(SignalInfo::kernel(SIGSYS))
            }
            zx::ExceptionType::UnknownUserGenerated { code, data } => {
                log_error!(code:?, data:?; "Received unexpected unknown user generated exception");
                ExceptionResult::Signal(SignalInfo::kernel(SIGSYS))
            }
            zx::ExceptionType::Unknown { ty, code, data } => {
                log_error!(ty:?, code:?, data:?; "Received unexpected exception");
                ExceptionResult::Signal(SignalInfo::kernel(SIGSYS))
            }
            _ => {
                log_error!("Received unknown zircon exception: {:?}", report.ty);
                ExceptionResult::Signal(SignalInfo::kernel(SIGSYS))
            }
        }
    }

    /// Clone this task.
    ///
    /// Creates a new task object that shares some state with this task
    /// according to the given flags.
    ///
    /// Used by the clone() syscall to create both processes and threads.
    ///
    /// The exit signal is broken out from the flags parameter like clone3() rather than being
    /// bitwise-ORed like clone().
    pub fn clone_task(
        &self,
        flags: u64,
        child_exit_signal: Option<Signal>,
        user_parent_tid: UserRef<pid_t>,
        user_child_tid: UserRef<pid_t>,
        user_pidfd: UserRef<FdNumber>,
    ) -> Result<TaskBuilder, Errno> {
        const IMPLEMENTED_FLAGS: u64 = ((CLONE_VM
            | CLONE_FS
            | CLONE_FILES
            | CLONE_SIGHAND
            | CLONE_THREAD
            | CLONE_SYSVSEM
            | CLONE_SETTLS
            | CLONE_PARENT
            | CLONE_PARENT_SETTID
            | CLONE_PIDFD
            | CLONE_CHILD_CLEARTID
            | CLONE_CHILD_SETTID
            | CLONE_VFORK
            | CLONE_NEWUTS
            | CLONE_PTRACE) as u64)
            | CLONE_CLEAR_SIGHAND;

        // A mask with all valid flags set, because we want to return a different error code for an
        // invalid flag vs an unimplemented flag. Subtracting 1 from the largest valid flag gives a
        // mask with all flags below it set. Shift up by one to make sure the largest flag is also
        // set.
        const VALID_FLAGS: u64 = (CLONE_INTO_CGROUP << 1) - 1;

        // CLONE_SETTLS is implemented by sys_clone.

        let clone_files = flags & (CLONE_FILES as u64) != 0;
        let clone_fs = flags & (CLONE_FS as u64) != 0;
        let clone_parent = flags & (CLONE_PARENT as u64) != 0;
        let clone_parent_settid = flags & (CLONE_PARENT_SETTID as u64) != 0;
        let clone_pidfd = flags & (CLONE_PIDFD as u64) != 0;
        let clone_child_cleartid = flags & (CLONE_CHILD_CLEARTID as u64) != 0;
        let clone_child_settid = flags & (CLONE_CHILD_SETTID as u64) != 0;
        let clone_sysvsem = flags & (CLONE_SYSVSEM as u64) != 0;
        let clone_ptrace = flags & (CLONE_PTRACE as u64) != 0;
        let clone_thread = flags & (CLONE_THREAD as u64) != 0;
        let clone_vm = flags & (CLONE_VM as u64) != 0;
        let clone_sighand = flags & (CLONE_SIGHAND as u64) != 0;
        let clone_vfork = flags & (CLONE_VFORK as u64) != 0;
        let clone_newuts = flags & (CLONE_NEWUTS as u64) != 0;
        let clone_into_cgroup = flags & CLONE_INTO_CGROUP != 0;
        let clone_clear_sighand = flags & (CLONE_CLEAR_SIGHAND as u64) != 0;

        if clone_ptrace {
            track_stub!(TODO("https://fxbug.dev/322874630"), "CLONE_PTRACE");
        }

        if clone_sysvsem {
            track_stub!(TODO("https://fxbug.dev/322875185"), "CLONE_SYSVSEM");
        }

        if clone_into_cgroup {
            track_stub!(TODO("https://fxbug.dev/403612570"), "CLONE_INTO_CGROUP");
        }

        if clone_sighand && !clone_vm {
            return error!(EINVAL);
        }
        if clone_clear_sighand && clone_sighand {
            return error!(EINVAL);
        }
        if clone_thread && !clone_sighand {
            return error!(EINVAL);
        }

        if clone_pidfd && clone_thread {
            return error!(EINVAL);
        }
        if clone_pidfd && clone_parent_settid && user_parent_tid.addr() == user_pidfd.addr() {
            // `clone()` uses the same out-argument for these, so error out if they have the same
            // user address.
            return error!(EINVAL);
        }

        if flags & !VALID_FLAGS != 0 {
            return error!(EINVAL);
        }
        if clone_parent && self.thread_group().read().parent.is_none() {
            return error!(EINVAL);
        }

        if clone_vm && !clone_thread {
            // TODO(https://fxbug.dev/42066087) Implement CLONE_VM for child processes (not just child
            // threads). Currently this executes CLONE_VM (explicitly passed to clone() or as
            // used by vfork()) as a fork (the VM in the child is copy-on-write) which is almost
            // always OK.
            //
            // CLONE_VM is primarily as an optimization to avoid making a copy-on-write version of a
            // process' VM that will be immediately replaced with a call to exec(). The main users
            // (libc and language runtimes) don't actually rely on the memory being shared between
            // the two processes. And the vfork() man page explicitly allows vfork() to be
            // implemented as fork() which is what we do here.
            if !clone_vfork {
                track_stub!(
                    TODO("https://fxbug.dev/322875227"),
                    "CLONE_VM without CLONE_THREAD or CLONE_VFORK"
                );
            }
        } else if clone_thread && !clone_vm {
            track_stub!(TODO("https://fxbug.dev/322875167"), "CLONE_THREAD without CLONE_VM");
            return error!(ENOSYS);
        }

        if flags & !IMPLEMENTED_FLAGS != 0 {
            track_stub!(
                TODO("https://fxbug.dev/322875130"),
                "clone unknown flags",
                flags & !IMPLEMENTED_FLAGS
            );
            return error!(ENOSYS);
        }

        let fs = if clone_fs { self.fs() } else { self.fs().fork() };
        let files = if clone_files {
            self.running_state().share_files()
        } else {
            self.running_state().fork_files()
        }
        .expect("Task must have FdTable");

        let kernel = self.kernel();

        // Declare `pid` before `pids` so if an error occurs while `pids` is locked, `pids` drops
        // first before `ReservedPid::drop` re-acquires the PID table lock to release it.
        let pid;
        let mut pids = kernel.pids.lock();

        let command;
        let creds;
        let scheduler_state;
        let robust_list_head = RobustListHeadPtr::default();
        let child_signal_mask;
        let timerslack_ns;
        let personality;
        let uts_ns;

        let TaskInfo { thread_group, memory_manager } = {
            // Make sure to drop `caller_state` before taking locks on the child thread group or
            // parent thread group.
            let caller_state = self.thread_group().read();
            let create_during_shutdown = if caller_state.is_deferred_shutdown_process() {
                CreateDuringShutdown::UntilDeadline
            } else {
                CreateDuringShutdown::Never
            };
            let (parent, creator_task) = if clone_parent {
                // With the CLONE_PARENT flag, the parent of the new task is our parent instead of
                // ourselves.
                caller_state.parent_with_creator_task().ok_or_else(|| errno!(EINVAL))?
            } else {
                (Arc::clone(self.thread_group()), Some(self.weak_task()))
            };

            scheduler_state = self.scheduler_state.lock().fork();
            let state = self.read();

            child_signal_mask = state.signal_mask();

            pid = pids.allocate_pid()?;
            command = self.command();
            creds = self.current_creds().clone();
            timerslack_ns = state.timerslack_ns;
            personality = state.personality;

            uts_ns = if clone_newuts {
                security::check_task_capable(self, CAP_SYS_ADMIN)?;
                state.uts_ns.read().fork()
            } else {
                state.uts_ns.clone()
            };

            if clone_thread {
                TaskInfo {
                    thread_group: self.thread_group().clone(),
                    memory_manager: self.mm().ok().cloned(),
                }
            } else {
                // Drop the lock on this task before entering `create_zircon_process`, because it will
                // take a lock on the new thread group, and locks on thread groups have a higher
                // priority than locks on the task in the thread group.
                std::mem::drop(state);
                let signal_actions = if clone_sighand {
                    self.thread_group().clone_signal_actions()
                } else if clone_clear_sighand {
                    self.thread_group().signal_actions().fork_for_exec()
                } else {
                    self.thread_group().signal_actions().fork()
                };
                let exit_signal =
                    if clone_parent { caller_state.exit_signal } else { child_exit_signal };
                let task_info = {
                    fuchsia_trace::duration!(CATEGORY_STARNIX, "create_zircon_process");
                    create_zircon_process(
                        kernel,
                        Some(&caller_state),
                        pid.clone(),
                        exit_signal,
                        signal_actions,
                        command.clone(),
                        create_during_shutdown,
                    )?
                };
                std::mem::drop(caller_state);

                task_info.thread_group.attach_to_parent(&parent, creator_task, &pids);

                task_info
            }
        };

        // Only create the vfork event when the caller requested CLONE_VFORK.
        let vfork_event = if clone_vfork { Some(Arc::new(zx::Event::create())) } else { None };

        // Clone running state in a nested scope to ensure that the RCU read scope is not held
        // across the release_on_error block.
        let abstract_socket_namespace;
        let abstract_vsock_namespace;
        {
            let running_state = self.running_state();
            abstract_socket_namespace = running_state.abstract_socket_namespace.clone();
            abstract_vsock_namespace = running_state.abstract_vsock_namespace.clone();
        }

        let sid_pid = thread_group.read().session.clone();

        let mut child = TaskBuilder::new(Task::new(
            pid.clone(),
            command,
            thread_group,
            files,
            memory_manager,
            fs,
            creds,
            abstract_socket_namespace,
            abstract_vsock_namespace,
            child_signal_mask,
            vfork_event,
            scheduler_state,
            uts_ns,
            robust_list_head,
            timerslack_ns,
            personality,
            None,
        ));
        child.security_state = security::task_alloc_current_state(self);

        release_on_error!(child, {
            // Sync seccomp before `pids.add_task()` in both branches so lock-free readers (like
            // `/proc/<pid>/status`) never see `child` without its inherited `no_new_privs` and
            // seccomp state.
            //
            // Hold `cgroup2_pid_table` across publication so concurrent cgroup v2 migrations
            // can't miss `child`, race ahead of `inherit_cgroup`, or leave its `cpuset_path`
            // stale. Keep this guard inside `release_on_error!`: the macro runs its body in a
            // closure, so locals drop before `child.release()` calls `ThreadGroup::remove`
            // (which re-acquires `cgroup2_pid_table` and `pids`).
            //
            // Drop both locks as soon as possible after publishing the child.
            {
                let mut cgroup2_pid_table = kernel.cgroups.lock_cgroup2_pid_table();
                let cpuset_path = self.read().cpuset_path.clone();
                child.write().cpuset_path = cpuset_path;
                if clone_thread {
                    {
                        // Hold the thread group write lock across syncing seccomp and adding
                        // `child` to the thread group, so a concurrent `SECCOMP_FILTER_FLAG_TSYNC`
                        // either runs before the sync (and `child` inherits its filter) or sees
                        // `child` in the thread group.
                        let mut tg_state = self.thread_group().write();
                        child.sync_seccomp_from(&self.task, tg_state.as_ref());
                        pids.add_task(pid, Arc::clone(&child.task));
                        tg_state.add_task(&child.task)?;
                    }
                    cgroup2_pid_table.maybe_freeze_new_task(&child);
                } else {
                    {
                        let caller_state = self.thread_group().read();
                        child.sync_seccomp_from(&self.task, caller_state.as_ref());
                        // Copy `next_seccomp_filter_id` here under `caller_state` rather than in
                        // `ThreadGroup::new()`. `add_seccomp_filter()` allocates filter IDs before
                        // taking the thread group write lock, so reading it after
                        // `sync_seccomp_from()` keeps the child's counter ahead of any filter
                        // installed by a concurrent `TSYNC`.
                        child
                            .thread_group()
                            .next_seccomp_filter_id
                            .add(self.thread_group().next_seccomp_filter_id.get());
                    }

                    pids.add_task(pid, Arc::clone(&child.task));
                    #[cfg(any(test, debug_assertions))]
                    {
                        // Take the lock on the thread group and its child in the correct order to
                        // ensure any wrong ordering will trigger the tracing-mutex at the right
                        // call site.
                        let _l1 = self.thread_group().read();
                        // This allow_subclass is safe because locking parent then child strictly
                        // follows the top-down traversal of the thread group tree, which cannot
                        // form cycles.
                        let _token = starnix_sync::allow_subclass();
                        let _l2 = child.thread_group().read();
                    }

                    child.thread_group().add(Arc::clone(&child.task))?;
                    pids.attach_pgid(&child.thread_group().pgid(), child.thread_group());
                    pids.attach_sid(&sid_pid, child.thread_group());
                    cgroup2_pid_table.inherit_cgroup(
                        &kernel.cgroups.cgroup2,
                        self.thread_group(),
                        &child,
                    );
                }
            }
            std::mem::drop(pids);

            if !clone_thread {
                // Inherit `controlling_terminal` from the parent now that `child` is attached to
                // `sid_pid`. Holding `child.thread_group().write()` across `terminal.read()`
                // ensures any concurrent terminal disassociation or steal either already updated
                // `terminal.write()` before this check or visits `child` afterward in
                // `sid_thread_groups`.
                if let Some(ct) = self.thread_group().controlling_terminal() {
                    let mut child_state = child.thread_group().write();
                    if child_state.session == sid_pid
                        && ct.terminal.read().controlling_session() == Some(&sid_pid)
                    {
                        child_state.controlling_terminal = Some(ct);
                    }
                }

                // These manipulations of the signal handling state appear to be related to
                // CLONE_SIGHAND and CLONE_VM rather than CLONE_THREAD. However, Starnix does not
                // support all combinations of these flags, so performing these operations here
                // might be sufficient unless a test requires moving this logic.
                let (sigaltstack, signal_mask) = {
                    let state = self.read();
                    (state.sigaltstack(), state.signal_mask())
                };
                let mut child_state = child.write();
                child_state.set_sigaltstack(sigaltstack);
                child_state.set_signal_mask(signal_mask);
            }

            if !clone_vm {
                // Running threads in the same process with different MemoryManagers is not
                // supported.
                assert!(!clone_thread);
                let child_mm = MemoryManager::snapshot_of(
                    self.mm()?,
                    child.thread_group.root_vmar.unowned(),
                    AioContextInheritance::Skip,
                )?;
                child.running_state()?.mm.update(child_mm);
            }

            if clone_parent_settid {
                // Linux ignores faulting `parent_tid` writes rather than failing `clone()`.
                let _ = self.write_object(user_parent_tid, &child.tid.id);
            }

            if clone_child_cleartid {
                child.write().clear_child_tid = user_child_tid;
            }

            if clone_pidfd {
                let file = new_pidfd(self, child.pid.clone(), OpenFlags::empty())?;
                let pidfd = self.add_file(file, FdFlags::CLOEXEC)?;
                self.write_object(user_pidfd, &pidfd)?;
            }

            // TODO(https://fxbug.dev/42066087): We do not support running different processes with
            // the same MemoryManager. Instead, we implement a rough approximation of that behavior
            // by making a copy-on-write clone of the memory from the original process.
            //
            // With `AioContextInheritance::Inherit`, both address spaces reference the same
            // `Arc<AioContext>`, while in-flight read operations retain a reference to the
            // submitting `MemoryManager`. If the parent exits first, its `exit_aio()` unmaps only
            // its own copy, so an in-flight worker can still drop the final reference to the
            // parent `MemoryManager` on the kthread, and parent `io_destroy()` does not unmap the
            // child's copy.
            if clone_vm && !clone_thread {
                let child_mm = MemoryManager::snapshot_of(
                    self.mm()?,
                    child.thread_group.root_vmar.unowned(),
                    AioContextInheritance::Inherit,
                )?;
                child.running_state()?.mm.update(child_mm);
            }

            child.thread_state = self.thread_state.snapshot::<HeapRegs>();
            Ok(())
        });

        if clone_child_settid {
            // Linux ignores faulting `child_tid` writes rather than failing `clone()`.
            let _ = child.write_object(user_child_tid, &child.tid.id);
        }

        // Take the lock on thread group and task in the correct order to ensure any wrong ordering
        // will trigger the tracing-mutex at the right call site.
        #[cfg(any(test, debug_assertions))]
        {
            let _l1 = child.thread_group().read();
            let _l2 = child.read();
        }

        Ok(child)
    }

    /// Sets the stop state (per set_stopped), and also notifies all listeners,
    /// including the parent process and the tracer if appropriate.
    pub fn set_stopped_and_notify(&self, stopped: StopState, siginfo: Option<SignalInfo>) {
        let maybe_signal_info = {
            let mut state = self.write();
            state.set_stopped(stopped, siginfo, Some(self), None);
            state.prepare_signal_info(stopped)
        };

        if let Some((tracer, signal_info)) = maybe_signal_info {
            if let Some(tracer) = tracer.upgrade() {
                tracer.write().send_signal(signal_info);
            }
        }

        if !stopped.is_in_progress() {
            if let Some(parent) = self.thread_group().parent() {
                parent.notify_child_status();
            }
        }
    }

    /// Finalizes the stop state of the task, and if the task should be stopped,
    /// blocks the execution of `current_task` as long as the task is stopped and
    /// not terminated.
    ///
    /// Returns true if the task was stopped and blocked (and has now woken up),
    /// or false if it was not stopped and returned immediately.
    pub fn block_if_stopped(&mut self) -> bool {
        if !self.finalize_stop_state() {
            return false;
        }
        self.block_while_stopped();

        // When coming back from a stop, write modified register state to the ThreadState.
        let captured_state = self.write().take_captured_state();
        if let Some(captured) = captured_state {
            if captured.dirty {
                self.thread_state.replace_registers(&captured.thread_state);
            }
        }
        true
    }

    /// If the thread group is stopping or stopped and this task is not in a ptrace-only stop,
    /// finalizes the task (and thread group, if still stopping) into [`StopState::GroupStopped`].
    ///
    /// Returns the resulting thread-group stop state and any parent [`ThreadGroup`] to notify
    /// after dropping locks.
    fn finalize_group_stop_locked(
        &self,
        group_state: &mut ThreadGroupWriteGuard<'_>,
        task_state: &mut TaskWriteGuard<'_>,
        task_stop_state: &mut StopState,
    ) -> (StopState, Option<Arc<ThreadGroup>>) {
        let mut group_stop_state = group_state.base.load_stopped();
        if !group_stop_state.is_stopping_or_stopped()
            || task_stop_state.ptrace_only()
            || task_state.is_ptrace_listening()
        {
            return (group_stop_state, None);
        }
        let signal = group_state.last_signal.clone();
        let (updated_group_state, parent) = group_state.finalize_group_stop();
        group_stop_state = updated_group_state;
        if group_stop_state == StopState::GroupStopped
            && *task_stop_state != StopState::GroupStopped
        {
            let event = Some(PtraceEventData::new_from_event(PtraceEvent::Stop, 0));
            task_state.set_stopped(StopState::GroupStopped, signal, Some(self), event);
            *task_stop_state = StopState::GroupStopped;
        }
        (group_stop_state, parent)
    }

    /// If the task is stopping, set it as stopped. Return whether the caller should stop.
    fn finalize_stop_state(&self) -> bool {
        let stopped = self.load_stopped();
        if !stopped.is_stopping_or_stopped()
            && !self.thread_group().load_stopped().is_stopping_or_stopped()
        {
            return false;
        }

        let (task_stop_state, parent_to_notify) = {
            let mut group_state = self.thread_group().write();
            let mut task_state = self.write();
            let mut task_stop_state = self.load_stopped();
            let (_, parent) = self.finalize_group_stop_locked(
                &mut group_state,
                &mut task_state,
                &mut task_stop_state,
            );
            (task_stop_state, parent)
        };
        if let Some(parent) = parent_to_notify {
            parent.notify_child_status();
        }
        if task_stop_state == StopState::GroupStopped {
            return true;
        }

        // Stopping because the task is stopping
        if task_stop_state.is_stopping_or_stopped() {
            if let Ok(stopped) = task_stop_state.finalize() {
                self.set_stopped_and_notify(stopped, None);
            }
            return true;
        }

        false
    }

    /// Block the execution of `current_task` as long as the task is stopped and
    /// not terminated.
    fn block_while_stopped(&mut self) {
        let waiter = Waiter::new();
        loop {
            // If we've exited, unstop the threads and return without notifying
            // waiters.
            if self.is_exitted() {
                self.thread_group().set_stopped(StopState::ForceAwake, None);
                self.write().set_stopped(StopState::ForceAwake, None, Some(self), None);
                return;
            }

            if self.wake_or_wait_until_unstopped_async(&waiter) {
                return;
            }

            waiter.stop(self);

            // Maybe go from stopping to stopped, if we are currently stopping
            // again.
            self.finalize_stop_state();
        }
    }

    /// Causes the current thread's thread group to exit, terminating sibling
    /// tasks before notifying any ptracer of this task's exit.
    pub fn kill_thread_group(&mut self, exit_status: ExitStatus) {
        Arc::clone(self.thread_group()).kill(exit_status, Some(self));
    }

    /// Blocks the caller until the task has exited or executed execve(). This is used to implement
    /// vfork() and clone(... CLONE_VFORK, ...).
    pub fn wait_for_execve(&self, task_to_wait: Weak<Task>) -> Result<(), Errno> {
        let event = task_to_wait.upgrade().and_then(|t| t.vfork_event.clone());
        if let Some(event) = event {
            let waiter = Waiter::new();
            let signal_handler = SignalHandler {
                inner: SignalHandlerInner::None,
                event_handler: EventHandler::None,
                err_code: None,
            };
            let _canceler = waiter
                .wake_on_zircon_signals(event.as_ref(), zx::Signals::USER_0, signal_handler)
                .map_err(|status| from_status_like_fdio!(status))?;
            // `wake_on_zircon_signals` is edge-triggered, so check whether `USER_0` was
            // already asserted before the async wait was registered.
            if event.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST).to_result()
                == Err(zx::Status::TIMED_OUT)
            {
                waiter.wait_killable(self)?;
            }
        }
        Ok(())
    }

    /// The flags indicates only the flags as in clone3(), and does not use the low 8 bits for the
    /// exit signal as in clone().
    pub fn clone_task_builder_for_test(
        &self,
        flags: u64,
        exit_signal: Option<Signal>,
    ) -> TaskBuilder {
        let result = self
            .clone_task(
                flags,
                exit_signal,
                UserRef::default(),
                UserRef::default(),
                UserRef::default(),
            )
            .expect("failed to create task in test");
        result.task.write().set_spawned();
        result
    }

    /// The flags indicates only the flags as in clone3(), and does not use the low 8 bits for the
    /// exit signal as in clone().
    pub fn clone_task_for_test(
        &self,
        flags: u64,
        exit_signal: Option<Signal>,
    ) -> crate::testing::AutoReleasableTask {
        self.clone_task_builder_for_test(flags, exit_signal).into()
    }

    /// Checks whether `self` is permitted to access `target` under `mode`, returning the
    /// [`TaskExecSnapshot`] that the check was evaluated against.
    ///
    /// Callers that go on to access `target`'s `mm` or other exec-replaced state must read it from
    /// the returned snapshot (or capture it via [`Self::check_ptrace_access_with`]) rather than
    /// re-reading from `target`. If `target` calls `execve(2)` after the snapshot is taken, the
    /// snapshot still refers to the pre-exec address space (which `execve(2)` tears down) rather
    /// than the new program, so an authorization checked against the pre-exec credentials cannot
    /// grant access to the post-exec image.
    ///
    /// Taking the snapshot only waits for `execve(2)` to publish the new memory manager and
    /// credentials, whereas [`Task::lock_creds`] is held for the entire `execve(2)` including
    /// filesystem I/O. Callers that must block concurrent credential changes across the guarded
    /// operation should hold [`Task::lock_creds`] across both this call and the operation.
    ///
    /// See [`TaskExecSnapshot`] and "Ptrace access mode checking" in
    /// <https://man7.org/linux/man-pages/man2/ptrace.2.html>.
    pub fn check_ptrace_access_mode<'a>(
        &self,
        mode: PtraceAccessMode,
        target: &'a Task,
    ) -> Result<TaskExecSnapshot<'a>, Errno> {
        let snapshot = target.exec_snapshot();
        self.check_ptrace_access_snapshot(mode, &snapshot)?;
        Ok(snapshot)
    }

    /// Like [`Self::check_ptrace_access_mode`], but runs `capture` in a [`TaskExecReadScope`] and
    /// returns the captured value only if access is permitted.
    ///
    /// - When `self.pid == target.pid` (same thread group / TGID), access is always permitted and
    ///   `capture` runs without acquiring `exec_update_lock` or cloning credentials (still reading
    ///   from `target` in case it is a sibling thread, and lazily loading any requested resources).
    /// - Otherwise, runs `capture` while holding `target`'s exec update lock for reading (via
    ///   [`Task::exec_snapshot_with`]) and checks ptrace access against the captured snapshot after
    ///   releasing the lock.
    ///
    /// Use this when the guarded operation reads state that the new program can mutate after
    /// `execve(2)` commits new credentials (such as open file descriptors, `FsContext` namespaces,
    /// or `robust_list_head`). See [`Task::exec_snapshot_with`] for lock-ordering and drop-order
    /// constraints on `capture`.
    pub fn check_ptrace_access_with<R>(
        &self,
        mode: PtraceAccessMode,
        target: &Task,
        capture: impl FnOnce(&mut TaskExecReadScope<'_>) -> R,
    ) -> Result<R, Errno> {
        if self.pid == target.pid {
            return Ok(target.with_exec_read_scope_unlocked(capture));
        }
        let (snapshot, captured) = target.exec_snapshot_with(capture);
        self.check_ptrace_access_snapshot(mode, &snapshot)?;
        Ok(captured)
    }

    /// Resolves `target`'s [`MemoryManager`] while serializing against concurrent `execve(2)`
    /// address-space and credential publication via [`Task::exec_snapshot`], and enforces ptrace
    /// access checks against the same snapshot.
    ///
    /// - The `self.pid == target.pid` (same thread group / TGID) fast path skips
    ///   `exec_update_lock` and ptrace checks because `execve(2)` requires a single-threaded
    ///   thread group (or terminates sibling threads before `finish_exec()` swaps `mm` and
    ///   credentials).
    /// - Running kernel threads (which have no `MemoryManager`) skip the ptrace check and return
    ///   `Ok(None)`, matching procfs `open(2)` semantics for mm-backed entries.
    /// - Permitted exiting or zombie user tasks (and tasks whose `MemoryManager` has already been
    ///   torn down by `MemoryManager::exec()`) also return `Ok(None)`, while still enforcing
    ///   ptrace access checks.
    /// - All ptrace access denials are normalized to `EACCES` (unlike
    ///   [`Self::check_ptrace_access_mode`]).
    ///
    /// Callers that hold locks across this call must not synchronously drop the returned
    /// `Arc<MemoryManager>` before returning to `Unlocked` (for example, after downgrading to a
    /// `Weak<MemoryManager>`, defer the `Arc` drop via [`register_delayed_call`]), because
    /// dropping the final reference to a `MemoryManager` tears down its `executable_node`,
    /// file mappings, and AIO contexts.
    pub fn mm_access(
        &self,
        mode: PtraceAccessMode,
        target: &Task,
    ) -> Result<Option<Arc<MemoryManager>>, Errno> {
        if self.pid == target.pid {
            return Ok(target.mm().ok().and_then(MemoryManager::into_live));
        }
        let snapshot = target.exec_snapshot();
        // proc-pid nodes for running kthreads do not require ptrace access checks.
        let access_result = if snapshot.mm().is_ok() || !snapshot.is_kthread() {
            self.check_ptrace_access_snapshot(mode, &snapshot).map_err(|_| errno!(EACCES))
        } else {
            Ok(())
        };
        let target_mm = snapshot.into_mm().ok();
        if let Err(err) = access_result {
            if let Some(mm) = target_mm {
                register_delayed_call(move |_| drop(mm));
            }
            return Err(err);
        }
        Ok(target_mm.and_then(MemoryManager::into_live))
    }

    /// Resolves `targetfd` from `target`'s file descriptor table while serializing against
    /// concurrent `execve(2)` address-space and credential publication via
    /// [`Self::check_ptrace_access_with`], and enforces ptrace access checks against the same
    /// snapshot.
    ///
    /// - The `self.pid == target.pid` (same thread group / TGID) fast path skips
    ///   `exec_update_lock` and ptrace checks because `execve(2)` requires a single-threaded
    ///   thread group (or terminates sibling threads before `finish_exec()` swaps `mm` and
    ///   credentials).
    /// - Samples `running_state.mm` before `running_state.files` (paired with
    ///   `release_running_state()`, which clears `files` under `TaskFilesLock` before detaching
    ///   `mm` with an `AcqRel` swap) and looks up `targetfd` before sampling credentials and
    ///   running the ptrace access check (via [`Task::exec_snapshot_with`]).
    /// - Returns the ptrace access error (`EPERM`/`EACCES`) before `EBADF`/`ESRCH` from the file
    ///   lookup, matching Linux `pidfd_getfd(2)` error precedence without revealing whether a
    ///   descriptor is open in an inaccessible task.
    /// - Allows `O_PATH` descriptors (matching Linux `pidfd_getfd(2)`) and drops `Arc<FdTable>`,
    ///   `FileHandle`, and (via [`TaskExecSnapshot`]'s destructor) the final `Arc<MemoryManager>`
    ///   after releasing `exec_update_lock`, so no resource teardown runs while holding
    ///   `TaskExecUpdateLock`.
    pub fn file_access(
        &self,
        mode: PtraceAccessMode,
        target: &Task,
        targetfd: FdNumber,
    ) -> Result<FileHandle, Errno> {
        self.check_ptrace_access_with(mode, target, |scope| {
            scope.files()?.get_allowing_opath(targetfd)
        })?
    }

    /// Checks whether `self` has ptrace access to `target` with the given `mode` using the
    /// credentials and memory manager already captured in `target`.
    ///
    /// Useful when the caller needs the [`TaskExecSnapshot`] regardless of whether ptrace access is
    /// granted (for example, `/proc/<pid>/stat` reading public memory stats while gating restricted
    /// address fields on ptrace access).
    pub fn check_ptrace_access_snapshot(
        &self,
        mode: PtraceAccessMode,
        target: &TaskExecSnapshot<'_>,
    ) -> Result<(), Errno> {
        let target_task = target.task();
        let target_creds = target.creds();
        let target_mm = target.mm();

        // (1)  If the calling thread and the target thread are in the same
        //      thread group, access is always allowed.
        if self.pid == target_task.pid {
            return Ok(());
        }

        // (2)  If the access mode specifies PTRACE_MODE_FSCREDS, then, for
        //      the check in the next step, employ the caller's filesystem
        //      UID and GID.  (As noted in credentials(7), the filesystem
        //      UID and GID almost always have the same values as the
        //      corresponding effective IDs.)
        //
        //      Otherwise, the access mode specifies PTRACE_MODE_REALCREDS,
        //      so use the caller's real UID and GID for the checks in the
        //      next step.  (Most APIs that check the caller's UID and GID
        //      use the effective IDs.  For historical reasons, the
        //      PTRACE_MODE_REALCREDS check uses the real IDs instead.)
        let (uid, gid) = if mode.contains(PTRACE_MODE_FSCREDS) {
            let fscred = self.current_creds().as_fscred();
            (fscred.uid, fscred.gid)
        } else if mode.contains(PTRACE_MODE_REALCREDS) {
            let creds = self.current_creds();
            (creds.uid, creds.gid)
        } else {
            unreachable!();
        };

        // (3)  Deny access if neither of the following is true:
        //
        //      -  The real, effective, and saved-set user IDs of the target
        //         match the caller's user ID, and the real, effective, and
        //         saved-set group IDs of the target match the caller's
        //         group ID.
        //
        //      -  The caller has the CAP_SYS_PTRACE capability in the user
        //         namespace of the target.
        if !(target_creds.uid == uid
            && target_creds.euid == uid
            && target_creds.saved_uid == uid
            && target_creds.gid == gid
            && target_creds.egid == gid
            && target_creds.saved_gid == gid)
        {
            security::check_task_ptrace_capable(self, mode)?;
        }

        // (4)  Deny access if the target process "dumpable" attribute has a
        //      value other than 1 (SUID_DUMP_USER; see the discussion of
        //      PR_SET_DUMPABLE in prctl(2)), and the caller does not have
        //      the CAP_SYS_PTRACE capability in the user namespace of the
        //      target process.
        //      Kernel threads and zombies do not have an `mm`, and are treated
        //      as dumpable.
        //
        // `dumpable` is read from `target_mm` after `target_creds` was captured. `execve(2)` sets
        // `dumpable` on the new `mm` before publishing it with the new credentials, and
        // `CurrentTask::set_creds` resets `dumpable` before updating credentials on effective/fs
        // UID/GID changes, so exec and UID/GID updates never pair the new credentials with a stale
        // `DumpPolicy::User`. `PR_SET_DUMPABLE` (and currently non-exec capability/SELinux
        // updates) may still change concurrently.
        if let Ok(mm) = target_mm {
            let dumpable = mm.dumpable.load();
            match dumpable {
                DumpPolicy::User => (),
                DumpPolicy::Disable => {
                    security::check_task_ptrace_capable(self, mode)?;
                }
            }
        }

        // (5)  The kernel LSM security_ptrace_access_check() interface is
        //      invoked to see if ptrace access is permitted.
        //
        // Pass the same `target_creds` snapshot evaluated in step (3) so that LSM hooks
        // (`common_cap` and `selinux`) check the exact same credentials.
        security::ptrace_access_check(self, target_task, target_creds, mode)?;

        // (6)  If access has not been denied by any of the preceding steps,
        //      then access is allowed.
        Ok(())
    }

    pub fn can_signal(
        &self,
        target: &Task,
        unchecked_signal: UncheckedSignal,
    ) -> Result<(), Errno> {
        // If both the tasks share a thread group the signal can be sent. This is not documented
        // in kill(2) because kill does not support task-level granularity in signal sending.
        if self.thread_group == target.thread_group {
            return Ok(());
        }

        let self_creds = self.current_creds();
        let target_creds = target.real_creds();
        // From https://man7.org/linux/man-pages/man2/kill.2.html:
        //
        // > For a process to have permission to send a signal, it must either be
        // > privileged (under Linux: have the CAP_KILL capability in the user
        // > namespace of the target process), or the real or effective user ID of
        // > the sending process must equal the real or saved set- user-ID of the
        // > target process.
        //
        // Returns true if the credentials are considered to have the same user ID.
        if self_creds.euid == target_creds.saved_uid
            || self_creds.euid == target_creds.uid
            || self_creds.uid == target_creds.uid
            || self_creds.uid == target_creds.saved_uid
        {
            return Ok(());
        }

        if Signal::try_from(unchecked_signal) == Ok(SIGCONT) {
            let target_session = target.thread_group().read().session.clone();
            let self_session = self.thread_group().read().session.clone();
            if target_session == self_session {
                return Ok(());
            }
        }

        security::check_task_capable(self, CAP_KILL)
    }
}

impl MemoryAccessor for CurrentTask {
    fn read_memory<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        self.mm()?.unified_read_memory(self, addr, bytes)
    }

    fn read_memory_partial_until_null_byte<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        self.mm()?.unified_read_memory_partial_until_null_byte(self, addr, bytes)
    }

    fn read_memory_partial<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        self.mm()?.unified_read_memory_partial(self, addr, bytes)
    }

    fn write_memory(&self, addr: UserAddress, bytes: &[u8]) -> Result<usize, Errno> {
        self.mm()?.unified_write_memory(self, addr, bytes)
    }

    fn write_memory_partial(&self, addr: UserAddress, bytes: &[u8]) -> Result<usize, Errno> {
        self.mm()?.unified_write_memory_partial(self, addr, bytes)
    }

    fn zero(&self, addr: UserAddress, length: usize) -> Result<usize, Errno> {
        self.mm()?.unified_zero(self, addr, length)
    }
}

impl TaskMemoryAccessor for CurrentTask {
    fn maximum_valid_address(&self) -> Option<UserAddress> {
        self.mm().ok().map(|mm| mm.maximum_valid_user_address)
    }

    fn ensure_buffers_mapped_in_user_vmar(
        &self,
        buffers: &[UserBuffer],
        access: MappingAccess,
    ) -> Result<(), Errno> {
        let mut ranges = buffers
            .iter()
            .filter(|b| !b.is_empty())
            .map(|b| (b.address, Some(b.length)))
            .peekable();
        if ranges.peek().is_some() {
            self.mm()?.ensure_ranges_mapped_in_user_vmar_for_access(ranges, access)?;
        }
        Ok(())
    }
}

pub enum ExceptionResult {
    /// The exception was handled and no further action is required.
    Handled,

    // The exception generated a signal that should be delivered.
    Signal(SignalInfo),
}

fn normalize_open_flags(flags: OpenFlags) -> OpenFlags {
    // 64-bit kernels force the O_LARGEFILE flag to be on.
    let mut flags = flags | OpenFlags::LARGEFILE;
    if flags.contains(OpenFlags::PATH) {
        // When O_PATH is specified in flags, flag bits other than O_CLOEXEC,
        // O_DIRECTORY, and O_NOFOLLOW are ignored.
        const ALLOWED_FLAGS: OpenFlags = OpenFlags::from_bits_truncate(
            OpenFlags::PATH.bits()
                | OpenFlags::CLOEXEC.bits()
                | OpenFlags::DIRECTORY.bits()
                | OpenFlags::NOFOLLOW.bits(),
        );
        flags &= ALLOWED_FLAGS;
    }
    flags
}

fn validate_tmpfile_flags(flags: OpenFlags) -> Result<(), Errno> {
    // In Linux UAPI, `O_TMPFILE` is a compound flag (`__O_TMPFILE | O_DIRECTORY`); reject bare
    // `__O_TMPFILE` without `O_DIRECTORY`.
    if (flags.bits() & __O_TMPFILE) != 0 && !flags.contains(OpenFlags::TMPFILE) {
        return error!(EINVAL);
    }
    // `O_TMPFILE` requires write access and is incompatible with `O_CREAT`.
    if flags.contains(OpenFlags::TMPFILE)
        && (!flags.can_write() || flags.contains(OpenFlags::CREAT))
    {
        return error!(EINVAL);
    }
    Ok(())
}

fn split_path(path: &FsStr) -> LookupVec<&FsStr> {
    path.split(|c| *c == b'/').filter(|p| !p.is_empty()).map(<&FsStr>::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::tmpfs::TmpFs;
    use crate::mm::{DesiredAddress, MappingOptions, PAGE_SIZE, ProtectionFlags};
    use crate::ptrace::{PtraceAttachType, ptrace_attach};
    use crate::signals::KernelSignal;
    use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use crate::task::{CgroupOps, FreezerOps};
    use crate::testing::{create_task, spawn_kernel_and_run};
    use crate::vfs::aio::AioContext;
    use crate::vfs::buffers::VecInputBuffer;
    use crate::vfs::{Namespace, new_memfd};
    use assert_matches::assert_matches;
    use linux_uapi::{BPF_K, BPF_RET, SECCOMP_RET_ALLOW};
    use starnix_sync::{
        DirEntryChildrenRecursiveLevel, FsNodeInfoRecursiveLevel, LockDepRwLock, OverlayFsStateLock,
    };
    use starnix_uapi::CLONE_FS;
    use starnix_uapi::auth::{Credentials, PTRACE_MODE_ATTACH_REALCREDS, PTRACE_MODE_READ_FSCREDS};
    use starnix_uapi::seal_flags::SealFlags;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};

    // This test will run `override_creds` and check it doesn't crash. This ensures that the
    // delegation to `override_creds_async` is correct.
    #[::fuchsia::test]
    async fn test_override_creds_can_delegate_to_async_version() {
        spawn_kernel_and_run(async move |current_task| {
            assert_eq!(current_task.override_creds(Credentials::root(), || 0), 0);
        })
        .await;
    }

    // Another thread may hold a transient strong reference to the `TaskRunningState` of a task
    // while it exits (e.g. `Task::interrupt()`). The `FsContext` must still be released by
    // `exit()` itself rather than by whoever drops the last `TaskRunningState` reference, since
    // dropping it can tear down a whole mount namespace and acquire `DirEntry` locks.
    #[::fuchsia::test]
    async fn test_exit_releases_fs_while_running_state_is_referenced() {
        spawn_kernel_and_run(async move |current_task| {
            let task = create_task(current_task.kernel(), "task");
            let running_state = task.task.running_state().expect("task should be running");
            let fs = Arc::downgrade(&task.fs());

            // Releasing the `AutoReleasableTask` calls `CurrentTask::exit()`.
            std::mem::drop(task);

            assert!(running_state.fs().is_err());
            assert!(fs.upgrade().is_none(), "FsContext should be dropped by exit()");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_has_shared_fs_ignores_transient_refs() {
        spawn_kernel_and_run(async move |current_task| {
            assert!(!current_task.has_shared_fs());

            let transient_fs = current_task.fs();
            assert!(!current_task.has_shared_fs());
            std::mem::drop(transient_fs);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_has_shared_fs_clone_and_unshare() {
        spawn_kernel_and_run(async move |current_task| {
            let child = current_task.clone_task_for_test(CLONE_FS as u64, Some(SIGCHLD));
            assert!(current_task.has_shared_fs());
            assert!(child.has_shared_fs());

            child.unshare_fs();
            assert!(!current_task.has_shared_fs());
            assert!(!child.has_shared_fs());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_has_shared_fs_cleared_on_peer_exit() {
        spawn_kernel_and_run(async move |current_task| {
            let child = current_task.clone_task_for_test(CLONE_FS as u64, Some(SIGCHLD));
            let child_running_state =
                child.task.running_state().expect("child task should be running");
            assert!(current_task.has_shared_fs());

            std::mem::drop(child);
            assert!(!current_task.has_shared_fs());
            std::mem::drop(child_running_state);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_check_ptrace_access_mode() {
        spawn_kernel_and_run(async move |current_task| {
            let system_tg = current_task.kernel().kthreads.system_thread_group();
            let system_task = system_tg.leader.get_task().unwrap();
            let mode = PTRACE_MODE_READ_FSCREDS;

            // Even root cannot ptrace_attach to the kernel system_task (which has no mm).
            assert_eq!(
                ptrace_attach(
                    current_task,
                    &system_tg.leader,
                    PtraceAttachType::Attach,
                    UserAddress::NULL
                ),
                error!(EPERM)
            );

            // Root has CAP_SYS_PTRACE and passes check_ptrace_access_mode on a kernel thread.
            assert!(current_task.check_ptrace_access_mode(mode, &system_task).is_ok());

            // Unprivileged caller cannot access a root-owned kernel thread.
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));
            let res = current_task.override_creds(unpriv_creds.clone(), || {
                current_task.check_ptrace_access_mode(mode, &system_task).map(|_| ())
            });
            assert_eq!(res, error!(EPERM));

            // Non-dumpable target requires CAP_SYS_PTRACE even with matching UID/GID.
            // Changing effective/filesystem UID/GID should have reset `dumpable` to
            // `DumpPolicy::Disable`.
            let target_task = create_task(&current_task.kernel(), "target");
            target_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_eq!(target_task.mm().unwrap().dumpable.load(), DumpPolicy::Disable);

            let res = current_task.override_creds(unpriv_creds.clone(), || {
                current_task.check_ptrace_access_mode(mode, &target_task).map(|_| ())
            });
            assert_eq!(res, error!(EPERM));

            assert!(current_task.check_ptrace_access_mode(mode, &target_task).is_ok());

            // Non-running (exited/zombie) task has no `mm` and is treated as dumpable.
            let exited_task_ref = Arc::clone(&target_task.task);
            std::mem::drop(target_task);
            assert!(exited_task_ref.mm().is_err());

            let res = current_task.override_creds(unpriv_creds, || {
                current_task.check_ptrace_access_mode(mode, &exited_task_ref).map(|_| ())
            });
            assert_eq!(res, Ok(()));

            let other_creds = Arc::new(Credentials::with_ids(2000, 2000));
            let res = current_task.override_creds(other_creds, || {
                current_task.check_ptrace_access_mode(mode, &exited_task_ref).map(|_| ())
            });
            assert_eq!(res, error!(EPERM));

            assert!(current_task.check_ptrace_access_mode(mode, &exited_task_ref).is_ok());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_check_ptrace_access_mode_under_creds_lock() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let tracee = create_task(&kernel, "tracee");
            let tracer = create_task(&kernel, "tracer");

            let unpriv_creds = Credentials::with_ids(1000, 1000);
            tracee.set_creds(unpriv_creds.clone());
            tracee.mm().unwrap().dumpable.store(DumpPolicy::User);
            tracer.set_creds(unpriv_creds.clone());

            // `exec_snapshot()` takes the exec update lock rather than `TaskCredsLock`, so
            // `check_ptrace_access_mode` can run while `tracee.write_creds()` is held on the same
            // thread without deadlocking or triggering LockDep
            // (`TaskCredsLock` => `TaskExecUpdateLock`).
            {
                let _writable_creds = tracee.write_creds().expect("write_creds");
                assert!(tracer.check_ptrace_access_mode(PTRACE_MODE_READ_FSCREDS, &tracee).is_ok());

                tracee.publish_creds(Arc::new(Credentials::with_ids(2000, 2000)));
                assert_eq!(
                    tracer.check_ptrace_access_mode(PTRACE_MODE_READ_FSCREDS, &tracee).map(|_| ()),
                    error!(EPERM)
                );
            }

            tracee.set_creds(unpriv_creds);
            tracee.mm().unwrap().dumpable.store(DumpPolicy::User);

            // `check_ptrace_access_mode` also respects LockDep under the credentials read lock.
            {
                let _creds_guard = tracee.lock_creds(&tracer).expect("lock_creds");
                assert!(
                    tracer.check_ptrace_access_mode(PTRACE_MODE_ATTACH_REALCREDS, &tracee).is_ok()
                );
            }
        })
        .await;
    }

    #[derive(Clone, Copy)]
    enum MmAccessCallerLock {
        TaskCreds,
        OverlayFsState,
        DirEntryChildrenRecursive,
        FsNodeInfoRecursive,
    }

    const MM_ACCESS_CALLER_LOCKS: [MmAccessCallerLock; 4] = [
        MmAccessCallerLock::TaskCreds,
        MmAccessCallerLock::OverlayFsState,
        MmAccessCallerLock::DirEntryChildrenRecursive,
        MmAccessCallerLock::FsNodeInfoRecursive,
    ];

    fn with_mm_access_caller_lock<R>(
        current_task: &CurrentTask,
        lock: MmAccessCallerLock,
        f: impl FnOnce() -> R,
    ) -> R {
        match lock {
            MmAccessCallerLock::TaskCreds => {
                let _guard = current_task.write_creds().expect("write current creds");
                f()
            }
            MmAccessCallerLock::OverlayFsState => {
                let lock = LockDepRwLock::<(), OverlayFsStateLock>::new(());
                let _guard = lock.write();
                f()
            }
            MmAccessCallerLock::DirEntryChildrenRecursive => {
                let lock = LockDepRwLock::<(), DirEntryChildrenRecursiveLevel>::new(());
                let _guard = lock.write();
                f()
            }
            MmAccessCallerLock::FsNodeInfoRecursive => {
                let lock = LockDepRwLock::<(), FsNodeInfoRecursiveLevel>::new(());
                let _guard = lock.write();
                f()
            }
        }
    }

    #[::fuchsia::test]
    async fn test_mm_access_self_fast_path() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_READ_FSCREDS;

            // `self.pid == target.pid` fast path: succeeds without locking `exec_update_lock` or
            // `creds_lock` and without checking dumpability/CAP_SYS_PTRACE.
            let self_task = create_task(&current_task.kernel(), "self_target");
            self_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_eq!(self_task.mm().unwrap().dumpable.load(), DumpPolicy::Disable);
            let self_creds_guard = self_task.write_creds().expect("write self creds");
            let self_exec_guard = self_task.thread_group.exec_update_lock.write();
            let self_mm = self_task
                .mm_access(mode, &self_task)
                .expect("self mm_access should succeed")
                .expect("user task should have mm");
            assert!(Arc::ptr_eq(&self_mm, self_task.mm().unwrap()));
            std::mem::drop(self_exec_guard);
            std::mem::drop(self_creds_guard);
            std::mem::drop(self_mm);
            std::mem::drop(self_task);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mm_access_running_kthread_exemption() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_READ_FSCREDS;
            let system_tg = current_task.kernel().kthreads.system_thread_group();
            let system_task = system_tg.leader.get_task().unwrap();
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));
            let res = current_task
                .override_creds(unpriv_creds, || current_task.mm_access(mode, &system_task));
            assert!(matches!(res, Ok(None)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mm_access_dumpable_and_creds_enforcement() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_READ_FSCREDS;
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));
            let other_creds = Arc::new(Credentials::with_ids(2000, 2000));

            let target_task = create_task(&current_task.kernel(), "target");
            target_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_eq!(target_task.mm().unwrap().dumpable.load(), DumpPolicy::Disable);

            // Matching UID/GID still fails with `EACCES` when non-dumpable without CAP_SYS_PTRACE.
            let res = current_task.override_creds(unpriv_creds.clone(), || {
                current_task.mm_access(mode, &target_task)
            });
            assert_eq!(res.err(), Some(errno!(EACCES)));

            // Root (CAP_SYS_PTRACE) succeeds and returns the target's `MemoryManager`.
            let root_mm = current_task
                .mm_access(mode, &target_task)
                .expect("root mm_access")
                .expect("running target should have mm");
            assert!(Arc::ptr_eq(&root_mm, target_task.mm().unwrap()));
            std::mem::drop(root_mm);

            // When dumpable, matching creds succeed while mismatched creds fail with `EACCES`.
            target_task.mm().unwrap().dumpable.store(DumpPolicy::User);
            let matching_mm = current_task
                .override_creds(unpriv_creds, || current_task.mm_access(mode, &target_task))
                .expect("matching dumpable mm_access")
                .expect("running target should have mm");
            assert!(Arc::ptr_eq(&matching_mm, target_task.mm().unwrap()));
            std::mem::drop(matching_mm);

            let res = current_task
                .override_creds(other_creds, || current_task.mm_access(mode, &target_task));
            assert_eq!(res.err(), Some(errno!(EACCES)));
            current_task.trigger_delayed_releaser();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mm_access_caller_lock_ordering() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_READ_FSCREDS;
            let target_task = create_task(&current_task.kernel(), "lock_order_target");

            // Test each caller lock in its own scope so runtime `LockDep` validates every
            // `<CallerLock> => TaskExecUpdateLock` edge independently without holding unordered
            // locks (such as `OverlayFsStateLock` and `DirEntryChildrenRecursiveLevel`) together.
            for caller_lock in MM_ACCESS_CALLER_LOCKS {
                with_mm_access_caller_lock(current_task, caller_lock, || {
                    let mm = current_task
                        .mm_access(mode, &target_task)
                        .expect("mm_access under caller lock")
                        .expect("running target should have mm");
                    assert!(Arc::ptr_eq(&mm, target_task.mm().unwrap()));
                    register_delayed_call(move |_| drop(mm));
                });
                current_task.trigger_delayed_releaser();
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mm_access_defers_mm_drop_on_error() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_READ_FSCREDS;
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));

            // When `mm_access` fails under any held caller lock, it defers dropping `target_mm`
            // via `register_delayed_call` so tearing down the target's `MemoryManager` (including
            // a mapped file and `AioContext`) runs at `Unlocked` even if the target exits on
            // another thread while the caller lock is still held.
            for caller_lock in MM_ACCESS_CALLER_LOCKS {
                let (info_tx, info_rx) = std::sync::mpsc::channel();
                let (exit_tx, exit_rx) = std::sync::mpsc::channel::<()>();
                let (exited_tx, exited_rx) = std::sync::mpsc::channel::<()>();
                let (target_thread, target_req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |helper: &CurrentTask| {
                        let denied_target = create_task(&helper.kernel(), "denied_aio_target");
                        denied_target.set_creds(Credentials::with_ids(1000, 1000));
                        let mapped_file = new_memfd(
                            &denied_target,
                            b"mm_access_test".into(),
                            SealFlags::empty(),
                            OpenFlags::RDWR,
                        )
                        .expect("new_memfd");
                        mapped_file.ftruncate(&denied_target, *PAGE_SIZE).expect("ftruncate");
                        mapped_file
                            .mmap(
                                &denied_target,
                                DesiredAddress::Any,
                                0,
                                *PAGE_SIZE as usize,
                                ProtectionFlags::READ,
                                MappingOptions::SHARED,
                            )
                            .expect("mmap");
                        std::mem::drop(mapped_file);
                        AioContext::create(&denied_target, 16).expect("create aio context");
                        let weak_denied_mm = Arc::downgrade(denied_target.mm().unwrap());
                        let denied_task_ref = Arc::clone(&denied_target.task);
                        info_tx.send((denied_task_ref, weak_denied_mm)).expect("send target info");
                        exit_rx.recv().expect("wait for exit signal");
                        // Exit on this thread so the caller thread's `DelayedReleaser` is untouched.
                        std::mem::drop(denied_target);
                        exited_tx.send(()).expect("signal target exited");
                    })
                    .build_with_async_result();
                current_task.kernel().kthreads.spawner().spawn_from_request(target_req);

                let (denied_task_ref, weak_denied_mm) = info_rx.recv().expect("recv target info");
                with_mm_access_caller_lock(current_task, caller_lock, || {
                    let res = current_task.override_creds(unpriv_creds.clone(), || {
                        current_task.mm_access(mode, &denied_task_ref)
                    });
                    assert_eq!(res.err(), Some(errno!(EACCES)));
                    // Have the target exit while we still hold the caller lock.
                    exit_tx.send(()).expect("signal target exit");
                    exited_rx.recv().expect("wait for target exit");
                    assert_eq!(
                        weak_denied_mm.strong_count(),
                        1,
                        "deferred drop must hold the final Arc<MemoryManager> while locks are held"
                    );
                });
                target_thread.await.expect("join target thread");
                assert!(
                    weak_denied_mm.upgrade().is_some(),
                    "deferred drop should keep target_mm alive until trigger_delayed_releaser"
                );
                current_task.trigger_delayed_releaser();
                assert!(weak_denied_mm.upgrade().is_none());
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mm_access_serializes_with_exec_update_lock() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_READ_FSCREDS;
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));

            let mut target_task = create_task(&current_task.kernel(), "exec_serialize_target");
            target_task.set_creds(Credentials::with_ids(1000, 1000));
            target_task.mm().unwrap().dumpable.store(DumpPolicy::User);

            // Serialization against a held `exec_update_lock` write guard: `mm_access` blocks
            // until the write guard is released and then observes the atomically published `mm`
            // (with updated `dumpable` policy) and credentials.
            let serialized_target = Arc::clone(&target_task.task);
            let mut old_mappings = None;
            let new_mm = MemoryManager::exec(
                target_task.thread_group().root_vmar.unowned(),
                target_task.mm().ok().cloned(),
                target_task.fs().root(),
                &mut old_mappings,
            )
            .expect("MemoryManager::exec");
            new_mm.dumpable.store(DumpPolicy::Disable);

            let write_guard = target_task.task.thread_group.exec_update_lock.write();
            let entered = Arc::new(Barrier::new(2));
            let finished = Arc::new(AtomicBool::new(false));
            let entered_clone = Arc::clone(&entered);
            let finished_clone = Arc::clone(&finished);
            let (thread, req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |caller: &CurrentTask| {
                    entered_clone.wait();
                    let res = caller.override_creds(unpriv_creds, || {
                        caller.mm_access(mode, &serialized_target)
                    });
                    finished_clone.store(true, Ordering::Release);
                    res.map(|mm| mm.is_some())
                })
                .build_with_async_result();
            current_task.kernel().kthreads.spawner().spawn_from_request(req);

            entered.wait();
            std::thread::sleep(std::time::Duration::from_millis(10));
            assert!(
                !finished.load(Ordering::Acquire),
                "mm_access must block while exec_update_lock is held for write"
            );
            target_task.running_state().mm.update(new_mm.clone());
            target_task.publish_creds(Arc::new(Credentials::with_ids(2000, 2000)));
            std::mem::drop(write_guard);
            target_task.mm = Some(new_mm.clone());
            std::mem::drop(old_mappings);
            assert_eq!(thread.await.expect("join thread"), error!(EACCES));
            assert!(finished.load(Ordering::Acquire));

            let observed_mm = current_task
                .mm_access(mode, &target_task)
                .expect("root mm_access after swap")
                .expect("target should have new mm");
            assert!(Arc::ptr_eq(&observed_mm, &new_mm));
            std::mem::drop(observed_mm);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_file_access_serializes_with_exec_update_lock() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_ATTACH_REALCREDS;
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));
            let unused_fd = FdNumber::from_raw(9999);

            let mut target_task = create_task(&current_task.kernel(), "file_access_exec_target");
            target_task.set_creds(Credentials::with_ids(1000, 1000));
            target_task.mm().unwrap().dumpable.store(DumpPolicy::User);

            // Pre-exec: unprivileged matching caller can access an open fd and receives `EBADF`
            // for an unopened fd (including a reserved slot not yet installed).
            let pre_exec_file =
                new_memfd(&target_task, b"pre_exec".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd pre_exec");
            let pre_exec_fd = target_task
                .add_file(pre_exec_file.clone(), FdFlags::empty())
                .expect("add pre_exec_fd");
            let reserved_post_exec_fd =
                target_task.files().reserve(&target_task).expect("reserve post_exec_fd");
            let post_exec_fd = reserved_post_exec_fd.fd();

            let pre_observed = current_task
                .override_creds(unpriv_creds.clone(), || {
                    current_task.file_access(mode, &target_task.task, pre_exec_fd)
                })
                .expect("pre-exec file_access should succeed");
            assert!(Arc::ptr_eq(&pre_observed, &pre_exec_file));
            std::mem::drop(pre_observed);

            let pre_missing = current_task.override_creds(unpriv_creds.clone(), || {
                current_task.file_access(mode, &target_task.task, post_exec_fd)
            });
            assert_eq!(pre_missing.err(), Some(errno!(EBADF)));

            // Prepare simulated SUID `execve()` state: non-dumpable `new_mm`, elevated credentials
            // (`euid = 0`, `saved_uid = 0`), and a post-exec file handle.
            let mut old_mappings = None;
            let new_mm = MemoryManager::exec(
                target_task.thread_group().root_vmar.unowned(),
                target_task.mm().ok().cloned(),
                target_task.fs().root(),
                &mut old_mappings,
            )
            .expect("MemoryManager::exec");
            new_mm.dumpable.store(DumpPolicy::Disable);
            let post_exec_file =
                new_memfd(&target_task, b"post_exec".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd post_exec");
            let mut elevated_creds = Credentials::with_ids(1000, 1000);
            elevated_creds.euid = 0;
            elevated_creds.saved_uid = 0;

            // Hold `exec_update_lock.write()` so the concurrent `file_access()` blocks until the
            // new `mm`, credentials, and post-exec fd are published.
            let serialized_target = Arc::clone(&target_task.task);
            let caller_creds = unpriv_creds.clone();
            let write_guard = target_task.task.thread_group.exec_update_lock.write();
            let entered = Arc::new(Barrier::new(2));
            let finished = Arc::new(AtomicBool::new(false));
            let entered_clone = Arc::clone(&entered);
            let finished_clone = Arc::clone(&finished);
            let (thread, req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |caller: &CurrentTask| {
                    entered_clone.wait();
                    let res = caller.override_creds(caller_creds, || {
                        caller.file_access(mode, &serialized_target, post_exec_fd)
                    });
                    finished_clone.store(true, Ordering::Release);
                    res.map(|file| Arc::as_ptr(&file) as usize)
                })
                .build_with_async_result();
            current_task.kernel().kthreads.spawner().spawn_from_request(req);

            entered.wait();
            std::thread::sleep(std::time::Duration::from_millis(10));
            assert!(
                !finished.load(Ordering::Acquire),
                "file_access must block while exec_update_lock is held for write"
            );

            reserved_post_exec_fd.install(post_exec_file.clone(), FdFlags::empty());
            target_task.running_state().mm.update(new_mm.clone());
            target_task.publish_creds(Arc::new(elevated_creds));
            std::mem::drop(write_guard);
            target_task.mm = Some(new_mm);
            std::mem::drop(old_mappings);

            assert_eq!(thread.await.expect("join thread"), error!(EPERM));
            assert!(finished.load(Ordering::Acquire));

            // Access denial (`EPERM`) must take precedence over `EBADF` for unopened descriptors.
            let denied_missing = current_task.override_creds(unpriv_creds, || {
                current_task.file_access(mode, &target_task.task, unused_fd)
            });
            assert_eq!(denied_missing.err(), Some(errno!(EPERM)));

            // A privileged caller (`CAP_SYS_PTRACE`) can still inspect the post-exec fd.
            let root_observed = current_task
                .file_access(mode, &target_task.task, post_exec_fd)
                .expect("root file_access after swap");
            assert!(Arc::ptr_eq(&root_observed, &post_exec_file));
            std::mem::drop(root_observed);
            current_task.trigger_delayed_releaser();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_file_access_self_fast_path_opath_and_exited_precedence() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_ATTACH_REALCREDS;
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));
            let other_creds = Arc::new(Credentials::with_ids(2000, 2000));

            let target_task = create_task(&current_task.kernel(), "file_access_self_target");
            target_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_eq!(target_task.mm().unwrap().dumpable.load(), DumpPolicy::Disable);

            let regular_file =
                new_memfd(&target_task, b"self".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd");
            let regular_fd = target_task
                .add_file(regular_file.clone(), FdFlags::empty())
                .expect("add regular_fd");
            let opath_file =
                target_task.open_file("/".into(), OpenFlags::PATH).expect("open_file O_PATH");
            let opath_fd = target_task.add_file(opath_file, FdFlags::empty()).expect("add opath");

            // `self.pid == target.pid` fast path skips `exec_update_lock` and `creds_lock` and
            // succeeds even when non-dumpable, including for `O_PATH` descriptors.
            let self_creds_guard = target_task.write_creds().expect("write self creds");
            let self_exec_guard = target_task.thread_group.exec_update_lock.write();
            let self_file = target_task
                .file_access(mode, &target_task.task, regular_fd)
                .expect("self file_access should succeed");
            assert!(Arc::ptr_eq(&self_file, &regular_file));
            std::mem::drop(self_file);
            let self_opath = target_task
                .file_access(mode, &target_task.task, opath_fd)
                .expect("self file_access O_PATH should succeed");
            assert!(self_opath.flags().contains(OpenFlags::PATH));
            std::mem::drop(self_opath);
            std::mem::drop(self_exec_guard);
            std::mem::drop(self_creds_guard);

            // Non-dumpable target denies unprivileged callers with `EPERM` even for `O_PATH`.
            let denied_opath = current_task.override_creds(unpriv_creds.clone(), || {
                current_task.file_access(mode, &target_task.task, opath_fd)
            });
            assert_eq!(denied_opath.err(), Some(errno!(EPERM)));

            // Once dumpable, `O_PATH` succeeds and preserves `OpenFlags::PATH`.
            target_task.mm().unwrap().dumpable.store(DumpPolicy::User);
            let allowed_opath = current_task
                .override_creds(unpriv_creds.clone(), || {
                    current_task.file_access(mode, &target_task.task, opath_fd)
                })
                .expect("dumpable file_access O_PATH should succeed");
            assert!(allowed_opath.flags().contains(OpenFlags::PATH));
            std::mem::drop(allowed_opath);

            // Exited target: `EPERM` for mismatched callers takes precedence over `ESRCH`, while
            // permitted callers receive `ESRCH`.
            let exited_task_ref = Arc::clone(&target_task.task);
            std::mem::drop(target_task);
            let denied_exited = current_task.override_creds(other_creds, || {
                current_task.file_access(mode, &exited_task_ref, regular_fd)
            });
            assert_eq!(denied_exited.err(), Some(errno!(EPERM)));
            let allowed_exited = current_task.override_creds(unpriv_creds, || {
                current_task.file_access(mode, &exited_task_ref, regular_fd)
            });
            assert_eq!(allowed_exited.err(), Some(errno!(ESRCH)));
            current_task.trigger_delayed_releaser();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_file_access_samples_mm_before_files_on_shared_fd_table_exit() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_ATTACH_REALCREDS;
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));

            let owner_task = create_task(&current_task.kernel(), "file_access_shared_owner");
            owner_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_eq!(owner_task.mm().unwrap().dumpable.load(), DumpPolicy::Disable);
            let secret_file =
                new_memfd(&owner_task, b"secret".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd");
            let secret_fd =
                owner_task.add_file(secret_file.clone(), FdFlags::empty()).expect("add secret_fd");

            let mut exiting_task = owner_task.clone_task_for_test(
                (CLONE_THREAD | CLONE_VM | CLONE_SIGHAND | CLONE_FILES) as u64,
                None,
            );
            assert!(Arc::ptr_eq(&owner_task.files(), &exiting_task.files()));

            // Hold `exiting_task.running_state().files` so a concurrent `file_access()` blocks on
            // `rs.files()` after sampling `rs.mm.upgrade()`. Waiting for the shared
            // `MemoryManager`'s strong count to rise proves deterministically (without timing
            // assumptions) that `rs.mm.upgrade()` already ran while `files` was locked; clearing
            // `mm` before releasing `files` (leaving `files` populated) would let a same-UID
            // caller bypass the `dumpable` check if `rs.files()` ran first.
            let weak_mm = Arc::downgrade(owner_task.mm().unwrap());
            let baseline_mm_refs = weak_mm.strong_count();
            let target_ref = Arc::clone(&exiting_task.task);
            let caller_creds = unpriv_creds.clone();
            let files_guard = exiting_task.running_state().files.lock();
            let finished = Arc::new(AtomicBool::new(false));
            let finished_clone = Arc::clone(&finished);
            let (thread, req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |caller: &CurrentTask| {
                    let res = caller.override_creds(caller_creds, || {
                        caller.file_access(mode, &target_ref, secret_fd)
                    });
                    finished_clone.store(true, Ordering::Release);
                    res.map(|file| Arc::as_ptr(&file) as usize)
                })
                .build_with_async_result();
            current_task.kernel().kthreads.spawner().spawn_from_request(req);

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while weak_mm.strong_count() == baseline_mm_refs {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for file_access to upgrade mm before blocking on files"
                );
                std::thread::yield_now();
            }
            assert!(
                !finished.load(Ordering::Acquire),
                "file_access must block while running_state.files is locked"
            );

            // `owner_task` keeps the shared `MemoryManager` active (`active_users > 1`), so
            // detaching `exiting_task`'s `mm` does not drop it or run AIO teardown under lock.
            exiting_task.running_state().mm.update_for_exit(&exiting_task);
            std::mem::drop(files_guard);

            assert_eq!(thread.await.expect("join thread"), error!(EPERM));
            assert!(finished.load(Ordering::Acquire));

            // Completing `release_running_state()` on `exiting_task` keeps `secret_fd` open in
            // the shared `FdTable` owned by `owner_task`, while `file_access()` on `exiting_task`
            // fails with `ESRCH` instead of duplicating it.
            let target_ref = Arc::clone(&exiting_task.task);
            exiting_task.release_running_state();
            assert!(Arc::ptr_eq(&owner_task.get_file(secret_fd).unwrap(), &secret_file));
            let after_release = current_task.override_creds(unpriv_creds, || {
                current_task.file_access(mode, &target_ref, secret_fd)
            });
            assert_eq!(after_release.err(), Some(errno!(ESRCH)));
            std::mem::drop(exiting_task);
            std::mem::drop(owner_task);
            current_task.trigger_delayed_releaser();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mm_access_exiting_and_zombie_enforcement() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_READ_FSCREDS;
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));
            let other_creds = Arc::new(Credentials::with_ids(2000, 2000));

            let mut target_task = create_task(&current_task.kernel(), "exiting_target");
            target_task.set_creds(Credentials::with_ids(1000, 1000));

            // Exiting user task window: `release_running_state()` clears `running_state.mm` to
            // `None` while `Task::running_state()` is still `Ok(rs)` (until `set_exited()` calls
            // `clear_running_state()`). Because `rs.kernel_thread` is `None`, `mm_access` must
            // still enforce ptrace access rather than treating the task as a running kthread.
            target_task.release_running_state();
            assert!(target_task.task.running_state().is_ok_and(|rs| rs.kernel_thread.is_none()));
            assert!(target_task.task.mm().is_err());

            let res = current_task.override_creds(unpriv_creds.clone(), || {
                current_task.mm_access(mode, &target_task.task)
            });
            assert!(matches!(res, Ok(None)));

            let res = current_task.override_creds(other_creds.clone(), || {
                current_task.mm_access(mode, &target_task.task)
            });
            assert_eq!(res.err(), Some(errno!(EACCES)));

            assert!(matches!(current_task.mm_access(mode, &target_task.task), Ok(None)));

            // Zombie enforcement: exited task has no `mm`, and still requires ptrace access
            // (`Ok(None)` when permitted, `Err(EACCES)` when denied).
            let exited_task_ref = Arc::clone(&target_task.task);
            std::mem::drop(target_task);
            assert!(!exited_task_ref.is_running());
            assert!(exited_task_ref.mm().is_err());

            let res = current_task
                .override_creds(unpriv_creds, || current_task.mm_access(mode, &exited_task_ref));
            assert!(matches!(res, Ok(None)));

            let res = current_task
                .override_creds(other_creds, || current_task.mm_access(mode, &exited_task_ref));
            assert_eq!(res.err(), Some(errno!(EACCES)));

            assert!(matches!(current_task.mm_access(mode, &exited_task_ref), Ok(None)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mm_access_ignores_torn_down_mm() {
        spawn_kernel_and_run(async move |current_task| {
            let mode = PTRACE_MODE_READ_FSCREDS;
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));
            let other_creds = Arc::new(Credentials::with_ids(2000, 2000));

            let mut target_task = create_task(&current_task.kernel(), "torn_down_target");
            target_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_eq!(target_task.mm().unwrap().dumpable.load(), DumpPolicy::Disable);
            let old_weak_mm = Arc::downgrade(target_task.mm().unwrap());
            let live_mm = Arc::clone(target_task.mm().unwrap()).into_live().expect("live mm");
            assert!(Arc::ptr_eq(&live_mm, target_task.mm().unwrap()));
            std::mem::drop(live_mm);

            // Simulate the window between `MemoryManager::exec()` and `exec_update_lock.write()`
            // in `finish_exec()`: `old_mm` is torn down and kept alive by `old_mappings`, while
            // `target_task.running_state().mm` still points to `old_mm`.
            let mut old_mappings = None;
            let new_mm = MemoryManager::exec(
                target_task.thread_group().root_vmar.unowned(),
                target_task.mm().ok().cloned(),
                target_task.fs().root(),
                &mut old_mappings,
            )
            .expect("MemoryManager::exec");
            assert!(old_mappings.is_some());
            assert!(old_weak_mm.upgrade().is_some_and(|mm| mm.is_torn_down()));
            assert!(old_weak_mm.upgrade().unwrap().into_live().is_none());
            assert!(MemoryManager::upgrade_live(&old_weak_mm).is_none());

            // While `old_mm` is non-dumpable, matching unprivileged callers are still denied
            // with `EACCES`, whereas permitted callers observe `Ok(None)` instead of the
            // torn-down `old_mm`.
            let res = current_task.override_creds(unpriv_creds.clone(), || {
                current_task.mm_access(mode, &target_task)
            });
            assert_eq!(res.err(), Some(errno!(EACCES)));
            assert!(matches!(current_task.mm_access(mode, &target_task), Ok(None)));

            // Once dumpable, matching callers observe `Ok(None)` while mismatched callers still
            // receive `EACCES`, and the `self.pid == target.pid` fast path also ignores the
            // torn-down `mm`.
            target_task.mm().unwrap().dumpable.store(DumpPolicy::User);
            let res = current_task
                .override_creds(unpriv_creds, || current_task.mm_access(mode, &target_task));
            assert!(matches!(res, Ok(None)));
            let res = current_task
                .override_creds(other_creds, || current_task.mm_access(mode, &target_task));
            assert_eq!(res.err(), Some(errno!(EACCES)));
            assert!(matches!(target_task.mm_access(mode, &target_task), Ok(None)));

            // Swap to `new_mm` and drop `old_mappings`: the torn-down `old_mm` drops are deferred
            // until `trigger_delayed_releaser()`.
            target_task.running_state().mm.update(new_mm.clone());
            target_task.mm = Some(new_mm);
            std::mem::drop(old_mappings);
            assert!(
                old_weak_mm.upgrade().is_some(),
                "torn-down mm drops should be deferred until trigger_delayed_releaser"
            );
            current_task.trigger_delayed_releaser();
            assert!(old_weak_mm.upgrade().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_clone_task_early_failure_releases_reserved_pid() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let initial_tasks = kernel.pids.num_tasks();
            let probe_next_pid = || {
                let mut pids = kernel.pids.lock();
                let pid = pids.allocate_pid().unwrap();
                let id = pid.id;
                pids.release_pid(pid);
                id
            };
            let before_pid = probe_next_pid();

            // Calling `clone_task` with `CLONE_NEWUTS` from an unprivileged task fails the
            // capability check after `allocate_pid()` while the PID table lock is held.
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));
            let result = current_task.override_creds(unpriv_creds, || {
                current_task.clone_task(
                    CLONE_NEWUTS as u64,
                    Some(SIGCHLD),
                    UserRef::default(),
                    UserRef::default(),
                    UserRef::default(),
                )
            });
            assert_eq!(result.err(), Some(errno!(EPERM)));

            let after_pid = probe_next_pid();
            assert!(after_pid > before_pid + 1);
            for pid in (before_pid + 1)..after_pid {
                assert!(kernel.pids.get(pid).is_err());
            }
            assert_eq!(kernel.pids.num_tasks(), initial_tasks);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_clone_parent_thread_from_init_fails_with_einval() {
        spawn_kernel_and_run(async move |current_task| {
            let result = current_task.clone_task(
                (CLONE_PARENT | CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64,
                None,
                UserRef::default(),
                UserRef::default(),
                UserRef::default(),
            );
            assert_eq!(result.err(), Some(errno!(EINVAL)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_clone_parent_inherits_caller_exit_signal() {
        spawn_kernel_and_run(async move |current_task| {
            let child_sigchld = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let grandchild_from_none = child_sigchld.clone_task_for_test(CLONE_PARENT as u64, None);
            assert_eq!(grandchild_from_none.thread_group().read().exit_signal, Some(SIGCHLD));

            let grandchild_from_sigkill =
                child_sigchld.clone_task_for_test(CLONE_PARENT as u64, Some(SIGKILL));
            assert_eq!(grandchild_from_sigkill.thread_group().read().exit_signal, Some(SIGCHLD));

            let child_sigusr1 =
                current_task.clone_task_for_test(0, Some(starnix_uapi::signals::SIGUSR1));
            let grandchild_custom =
                child_sigusr1.clone_task_for_test(CLONE_PARENT as u64, Some(SIGCHLD));
            assert_eq!(
                grandchild_custom.thread_group().read().exit_signal,
                Some(starnix_uapi::signals::SIGUSR1)
            );

            let child_none = current_task.clone_task_for_test(0, None);
            let grandchild_none =
                child_none.clone_task_for_test(CLONE_PARENT as u64, Some(SIGCHLD));
            assert_eq!(grandchild_none.thread_group().read().exit_signal, None);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_clone_parent_inherits_caller_pgid_and_session() {
        spawn_kernel_and_run(async move |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            child.thread_group().setsid().expect("setsid should succeed");
            assert_ne!(child.thread_group().pgid(), current_task.thread_group().pgid());

            let grandchild = child.clone_task_for_test(CLONE_PARENT as u64, Some(SIGCHLD));
            assert_eq!(grandchild.thread_group().read().get_ppid(), current_task.get_pid());
            assert_eq!(grandchild.thread_group().pgid(), child.thread_group().pgid());
            let child_session = child.thread_group().read().session.clone();
            assert_eq!(grandchild.thread_group().read().session, child_session);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_clone_inherits_seccomp_state() {
        spawn_kernel_and_run(async move |current_task| {
            current_task.write().enable_no_new_privs();
            let code = vec![sock_filter {
                code: (BPF_RET | BPF_K) as u16,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ALLOW,
            }];
            current_task.add_seccomp_filter(code, 0).expect("add_seccomp_filter should succeed");

            let cloned_thread = current_task
                .clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            let cloned_proc = current_task.clone_task_for_test(0, Some(SIGCHLD));

            let (expected_instructions, expected_always_allow) = {
                let state = current_task.read();
                (state.seccomp_filters.provided_instructions, state.seccomp_filters.always_allow)
            };
            for task in [&cloned_thread.task, &cloned_proc.task] {
                assert!(task.read().no_new_privs());
                assert_eq!(task.seccomp_filter_state.get(), SeccompStateValue::UserDefined);
                assert!(task.seccomp_filter_state.is_syscall_always_allowed(0));
                assert_eq!(
                    task.read().seccomp_filters.provided_instructions,
                    expected_instructions
                );
                assert_eq!(task.read().seccomp_filters.always_allow, expected_always_allow);
            }
            assert_eq!(
                cloned_proc.thread_group().next_seccomp_filter_id.get(),
                current_task.thread_group().next_seccomp_filter_id.get()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_seccomp_tsync_rejects_strict_sibling_without_corrupting_always_allow() {
        spawn_kernel_and_run(async move |current_task| {
            current_task.write().enable_no_new_privs();
            let sibling = current_task
                .clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);

            {
                let tg_state = sibling.thread_group().write();
                sibling.write().set_seccomp_strict(&tg_state).expect("set strict mode");
            }

            let allow_all = vec![sock_filter {
                code: (BPF_RET | BPF_K) as u16,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ALLOW,
            }];
            assert_eq!(
                current_task.add_seccomp_filter(
                    allow_all.clone(),
                    SECCOMP_FILTER_FLAG_TSYNC | SECCOMP_FILTER_FLAG_TSYNC_ESRCH,
                ),
                error!(ESRCH),
            );
            assert_eq!(
                current_task.add_seccomp_filter(allow_all, SECCOMP_FILTER_FLAG_TSYNC),
                Ok(sibling.tid.id.into()),
            );
            assert_eq!(sibling.seccomp_filter_state.get(), SeccompStateValue::Strict);
            assert!(!sibling.seccomp_filter_state.is_syscall_always_allowed(0));
            assert_eq!(current_task.seccomp_filter_state.get(), SeccompStateValue::None);
        })
        .await;
    }

    #[cfg(debug_assertions)]
    #[::fuchsia::test]
    #[should_panic(expected = "does not belong to the instance being updated")]
    async fn test_seccomp_state_mismatched_guard_panics() {
        // Run the panicking call on the test thread so `#[should_panic]` catches it rather than
        // aborting a spawned task thread.
        let (kernel, task) = spawn_kernel_and_run(async move |current_task| {
            (current_task.kernel().clone(), current_task.task.clone())
        })
        .await;
        let system_guard = kernel.kthreads.system_task().write();
        let _ = task.seccomp_filter_state.set_strict(&system_guard);
    }

    #[::fuchsia::test]
    async fn test_clone_in_frozen_cgroup_enqueues_freeze_signal_and_thaws_on_migrate() {
        spawn_kernel_and_run(async move |current_task| {
            let root = &current_task.kernel().cgroups.cgroup2;
            let frozen = root.new_child("frozen".into()).expect("create frozen cgroup");
            let unfrozen = root.new_child("unfrozen".into()).expect("create unfrozen cgroup");

            let parent = current_task.clone_task_for_test(0, Some(SIGCHLD));
            frozen.add_process(parent.thread_group()).expect("add parent to frozen cgroup");
            frozen.freeze();

            let child_proc = parent.clone_task_for_test(0, Some(SIGCHLD));
            assert_matches!(
                child_proc.read().kernel_signals_for_test().front(),
                Some(KernelSignal::Freeze)
            );
            assert!(child_proc.flags().contains(TaskFlags::KERNEL_SIGNALS_AVAILABLE));
            assert!(frozen.get_pids(current_task.kernel()).contains(&child_proc.pid));

            let child_thread =
                parent.clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            assert_matches!(
                child_thread.read().kernel_signals_for_test().front(),
                Some(KernelSignal::Freeze)
            );
            assert!(child_thread.flags().contains(TaskFlags::KERNEL_SIGNALS_AVAILABLE));

            unfrozen
                .add_process(child_proc.thread_group())
                .expect("migrate child_proc to unfrozen cgroup");
            assert!(child_proc.read().kernel_signals_for_test().is_empty());
            assert!(!child_proc.flags().contains(TaskFlags::KERNEL_SIGNALS_AVAILABLE));

            frozen.thaw();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_open_resolved_namespace_node() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let ns = Namespace::new(TmpFs::new_fs(&kernel));
            let root = ns.root();

            let (file_node, created_status) = root
                .open_create_node(
                    current_task,
                    "file".into(),
                    FileMode::IFREG | FileMode::ALLOW_ALL,
                    DeviceId::NONE,
                )
                .expect("open_create_node file");
            assert!(matches!(created_status, CreationStatus::Created(_)));

            let file = current_task
                .open_resolved_namespace_node(
                    file_node.clone(),
                    OpenFlags::RDWR,
                    FileMode::default(),
                    DirectoryMode::AllowAny,
                    created_status,
                )
                .expect("open_resolved_namespace_node Created");
            file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write");

            let link_node =
                root.create_symlink(current_task, "link".into(), "file".into()).expect("symlink");

            for (label, node, flags, dir_mode, status, expected) in [
                (
                    "O_CREAT|O_EXCL on existing file",
                    &file_node,
                    OpenFlags::CREAT | OpenFlags::EXCL | OpenFlags::RDWR,
                    DirectoryMode::AllowAny,
                    CreationStatus::Existed,
                    errno!(EEXIST),
                ),
                (
                    "MustBeDirectory on file",
                    &file_node,
                    OpenFlags::RDONLY,
                    DirectoryMode::MustBeDirectory,
                    CreationStatus::Existed,
                    errno!(ENOTDIR),
                ),
                (
                    "O_DIRECTORY on file",
                    &file_node,
                    OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                    DirectoryMode::AllowAny,
                    CreationStatus::Existed,
                    errno!(ENOTDIR),
                ),
                (
                    "created symlink without O_PATH",
                    &link_node,
                    OpenFlags::RDONLY,
                    DirectoryMode::AllowAny,
                    CreationStatus::Created(None),
                    errno!(ELOOP),
                ),
                (
                    "existing symlink without O_PATH",
                    &link_node,
                    OpenFlags::RDONLY,
                    DirectoryMode::AllowAny,
                    CreationStatus::Existed,
                    errno!(ELOOP),
                ),
                (
                    "O_TMPFILE|O_CREAT",
                    &root,
                    OpenFlags::TMPFILE | OpenFlags::CREAT | OpenFlags::RDWR,
                    DirectoryMode::MustBeDirectory,
                    CreationStatus::Existed,
                    errno!(EINVAL),
                ),
                (
                    "O_TMPFILE|O_RDONLY",
                    &root,
                    OpenFlags::TMPFILE | OpenFlags::RDONLY,
                    DirectoryMode::MustBeDirectory,
                    CreationStatus::Existed,
                    errno!(EINVAL),
                ),
                (
                    "O_TMPFILE on file",
                    &file_node,
                    OpenFlags::TMPFILE | OpenFlags::RDWR,
                    DirectoryMode::AllowAny,
                    CreationStatus::Existed,
                    errno!(ENOTDIR),
                ),
                (
                    "O_TMPFILE on symlink",
                    &link_node,
                    OpenFlags::TMPFILE | OpenFlags::RDWR,
                    DirectoryMode::AllowAny,
                    CreationStatus::Existed,
                    errno!(ENOTDIR),
                ),
                (
                    "existing dir O_RDONLY | O_CREAT",
                    &root,
                    OpenFlags::RDONLY | OpenFlags::CREAT,
                    DirectoryMode::MustBeDirectory,
                    CreationStatus::Existed,
                    errno!(EISDIR),
                ),
                (
                    "bare __O_TMPFILE",
                    &root,
                    OpenFlags::from_bits_truncate(__O_TMPFILE) | OpenFlags::RDWR,
                    DirectoryMode::AllowAny,
                    CreationStatus::Existed,
                    errno!(EINVAL),
                ),
                (
                    "created dir O_RDWR",
                    &root,
                    OpenFlags::RDWR,
                    DirectoryMode::MustBeDirectory,
                    CreationStatus::Created(None),
                    errno!(EISDIR),
                ),
                (
                    "created dir O_TRUNC",
                    &root,
                    OpenFlags::RDONLY | OpenFlags::TRUNC,
                    DirectoryMode::MustBeDirectory,
                    CreationStatus::Created(None),
                    errno!(EISDIR),
                ),
                (
                    "created dir O_DIRECT",
                    &root,
                    OpenFlags::RDONLY | OpenFlags::DIRECT,
                    DirectoryMode::MustBeDirectory,
                    CreationStatus::Created(None),
                    errno!(EINVAL),
                ),
            ] {
                assert_eq!(
                    current_task
                        .open_resolved_namespace_node(
                            node.clone(),
                            flags,
                            FileMode::IFREG | FileMode::ALLOW_ALL,
                            dir_mode,
                            status,
                        )
                        .err(),
                    Some(expected),
                    "{label}"
                );
            }

            // O_PATH strips O_CREAT, O_EXCL, and O_TRUNC for direct callers, and allows symlinks.
            let opath_file = current_task
                .open_resolved_namespace_node(
                    file_node.clone(),
                    OpenFlags::PATH | OpenFlags::CREAT | OpenFlags::EXCL | OpenFlags::TRUNC,
                    FileMode::default(),
                    DirectoryMode::AllowAny,
                    CreationStatus::Existed,
                )
                .expect("O_PATH strips CREAT/EXCL/TRUNC");
            assert_eq!(opath_file.node().info().size, 5);
            drop(opath_file);
            assert!(
                current_task
                    .open_resolved_namespace_node(
                        link_node,
                        OpenFlags::PATH,
                        FileMode::default(),
                        DirectoryMode::AllowAny,
                        CreationStatus::Existed,
                    )
                    .is_ok()
            );

            let truncated = current_task
                .open_resolved_namespace_node(
                    file_node,
                    OpenFlags::RDWR | OpenFlags::TRUNC,
                    FileMode::default(),
                    DirectoryMode::AllowAny,
                    CreationStatus::Existed,
                )
                .expect("open_resolved_namespace_node Existed with TRUNC");
            assert_eq!(truncated.node().info().size, 0);

            // CreationStatus::Created skips DAC open access checks; CreationStatus::Existed enforces them.
            for (name, flags) in
                [("ro_file", OpenFlags::RDWR), ("ro_trunc", OpenFlags::RDONLY | OpenFlags::TRUNC)]
            {
                let (ro_node, ro_status) = root
                    .open_create_node(
                        current_task,
                        name.into(),
                        FileMode::IFREG | FileMode::from_bits(0o444),
                        DeviceId::NONE,
                    )
                    .expect("open_create_node");
                assert!(matches!(ro_status, CreationStatus::Created(_)));
                current_task.override_creds(Arc::new(Credentials::with_ids(1, 1)), || {
                    assert!(
                        current_task
                            .open_resolved_namespace_node(
                                ro_node.clone(),
                                flags,
                                FileMode::default(),
                                DirectoryMode::AllowAny,
                                ro_status,
                            )
                            .is_ok()
                    );
                    assert_eq!(
                        current_task
                            .open_resolved_namespace_node(
                                ro_node,
                                flags,
                                FileMode::default(),
                                DirectoryMode::AllowAny,
                                CreationStatus::Existed,
                            )
                            .err(),
                        Some(errno!(EACCES))
                    );
                });
            }

            let tmpfile = current_task
                .open_resolved_namespace_node(
                    root.clone(),
                    OpenFlags::TMPFILE | OpenFlags::RDWR,
                    FileMode::IFREG | FileMode::ALLOW_ALL,
                    DirectoryMode::MustBeDirectory,
                    CreationStatus::Existed,
                )
                .expect("O_TMPFILE creation");
            assert!(tmpfile.node().is_reg());

            assert!(
                current_task
                    .open_resolved_namespace_node(
                        root,
                        OpenFlags::RDONLY | OpenFlags::CREAT | OpenFlags::EXCL,
                        FileMode::default(),
                        DirectoryMode::MustBeDirectory,
                        CreationStatus::Created(None),
                    )
                    .is_ok()
            );

            std::mem::drop(ns);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_notify_and_block_with_optional_owner_until() {
        fn wait_until_futex_blocked(thread: &zx::Thread) {
            while thread.info().unwrap().state
                != zx::ThreadState::Blocked(zx::ThreadBlockType::Futex)
            {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }

        spawn_kernel_and_run(async move |current_task| {
            // 1. Round-trip wake-and-block swaps into a futex-blocked peer and wakes cleanly.
            let caller_event = InterruptibleEvent::new();
            let server_event = InterruptibleEvent::new();
            let server_guard = server_event.begin_wait();
            let (handle_tx, handle_rx) = std::sync::mpsc::channel();

            std::thread::scope(|s| {
                let server_thread = s.spawn(|| {
                    let server_handle = fuchsia_runtime::with_thread_self(|thread| {
                        thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
                    });
                    handle_tx.send(server_handle).unwrap();
                    server_guard.block_until(None, zx::MonotonicInstant::INFINITE).unwrap();
                    let repark_guard = server_event.begin_wait();
                    server_event.notify_and_wait(
                        &caller_event,
                        repark_guard,
                        None,
                        zx::MonotonicInstant::INFINITE,
                    )
                });

                let server_handle = handle_rx.recv().unwrap();
                wait_until_futex_blocked(&server_handle);

                let caller_guard = caller_event.begin_wait();
                assert_eq!(
                    current_task.notify_and_block_with_optional_owner_until(
                        caller_guard,
                        &server_event,
                        Some(&server_handle),
                        zx::MonotonicInstant::INFINITE,
                    ),
                    Ok(())
                );
                server_event.notify();
                assert_eq!(server_thread.join().unwrap(), Ok(()));
            });

            // 2. Deadline expiry still wakes `wake_event`.
            let wake_event = InterruptibleEvent::new();
            let waiter_event = Arc::clone(&wake_event);
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let waiter_handle = fuchsia_runtime::with_thread_self(|thread| {
                    thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
                });
                let guard = waiter_event.begin_wait();
                ready_tx.send(waiter_handle).unwrap();
                guard.block_until(None, zx::MonotonicInstant::INFINITE)
            });
            let waiter_handle = ready_rx.recv().unwrap();
            wait_until_futex_blocked(&waiter_handle);

            let guard = caller_event.begin_wait();
            assert_eq!(
                current_task.notify_and_block_with_optional_owner_until(
                    guard,
                    &wake_event,
                    None,
                    zx::MonotonicInstant::ZERO,
                ),
                error!(ETIMEDOUT)
            );
            assert_eq!(waiter.join().unwrap(), Ok(()));

            // 3. Pending signal aborts `run_in_state_internal` with EINTR before invoking the
            // callback, yet `wake_event` is still notified.
            let waiter_event = Arc::clone(&wake_event);
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let waiter_handle = fuchsia_runtime::with_thread_self(|thread| {
                    thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
                });
                let guard = waiter_event.begin_wait();
                ready_tx.send(waiter_handle).unwrap();
                guard.block_until(None, zx::MonotonicInstant::INFINITE)
            });
            let waiter_handle = ready_rx.recv().unwrap();
            wait_until_futex_blocked(&waiter_handle);

            {
                let mut task_state = current_task.write();
                task_state.enqueue_signal(SignalInfo::kernel(starnix_uapi::signals::SIGUSR1));
                task_state.set_flags(TaskFlags::SIGNALS_AVAILABLE, true);
            }
            let guard = caller_event.begin_wait();
            assert_eq!(
                current_task.notify_and_block_with_optional_owner_until(
                    guard,
                    &wake_event,
                    None,
                    zx::MonotonicInstant::INFINITE,
                ),
                error!(EINTR)
            );
            assert_eq!(waiter.join().unwrap(), Ok(()));
        })
        .await;
    }
}
