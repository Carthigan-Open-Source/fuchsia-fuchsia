// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::{MemoryManager, SharedMemoryManager};
use crate::task::{AbstractUnixSocketNamespace, AbstractVsockSocketNamespace, CurrentTask};
use crate::vfs::{FdTable, FsContext, FsNodeHandle, SharedFdTable, SharedFsContext};
use starnix_sync::{LockDepMutex, ProcPidDirectoryCacheLock, TaskFilesLock};
use starnix_uapi::errno;
use starnix_uapi::errors::Errno;
use std::ops::Deref;
use std::sync::{Arc, OnceLock};

/// The running state of a task.
///
/// This structure contains the state of a task that is only relevant while the task is running. It
/// is dropped when the task enters an exited state.
pub struct TaskRunningState {
    /// A handle to the Zircon thread that runs restricted-mode user code for this task.
    ///
    /// Kernel threads (`kthread`) do not enter restricted mode and therefore lack a user
    /// [`ZirconThread`]; see `Self::kernel_thread` instead.
    pub thread: OnceLock<ZirconThread>,

    /// A handle to the Zircon thread that runs a Starnix kernel thread.
    ///
    /// Kernel threads block on Zircon objects and Rust synchronization primitives rather than on
    /// Starnix waiters, so their `RunState` stays `Running` while they are idle. This handle is
    /// only used to read the thread's scheduling state for reporting (see `Task::state_code`); it
    /// is not used to schedule, signal or kick the thread.
    ///
    /// Set when the task is created, before it is published; `None` for user tasks.
    pub(crate) kernel_thread: Option<zx::Thread>,

    /// The file descriptor table for this task.
    ///
    /// This table can be shared by many tasks.
    ///
    /// This is always `Some` while the task is running. It becomes `None` upon exit.
    pub files: LockDepMutex<Option<SharedFdTable>, TaskFilesLock>,

    /// The memory manager for this task.  This is `None` only for system tasks.
    pub(crate) mm: SharedMemoryManager,

    /// The file system context for this task.
    ///
    /// Holds a reference to the task's [`FsContext`] while the task is running, and is cleared upon
    /// exit so that the [`FsContext`] (and possibly the whole mount namespace) is released on the
    /// exiting thread rather than by whichever thread happens to drop the last reference to this
    /// [`TaskRunningState`].
    pub(crate) fs: SharedFsContext,

    /// The namespace for abstract AF_UNIX sockets for this task.
    pub abstract_socket_namespace: Arc<AbstractUnixSocketNamespace>,

    /// The namespace for AF_VSOCK for this task.
    pub abstract_vsock_namespace: Arc<AbstractVsockSocketNamespace>,

    /// The pid directory, so it doesn't have to be generated and thrown away on every access.
    /// See https://fxbug.dev/291962828 for details.
    pub proc_pid_directory_cache: LockDepMutex<Option<FsNodeHandle>, ProcPidDirectoryCacheLock>,
}

impl TaskRunningState {
    #[track_caller]
    pub fn files(&self) -> Result<Arc<FdTable>, Errno> {
        self.files.lock().as_ref().map(|files| files.table.clone()).ok_or_else(|| errno!(ESRCH))
    }

    pub fn fork_files(&self) -> Option<SharedFdTable> {
        self.files.lock().as_ref().map(|files| SharedFdTable::new(files.fork()))
    }

    pub fn share_files(&self) -> Option<SharedFdTable> {
        self.files.lock().as_ref().map(|files| files.clone())
    }

    /// Unshares the file descriptor table for this task, if shared.
    ///
    /// Updates the [`Arc<FdTable>`] reference in both [`SharedFdTable`] and [`CurrentTask`].
    pub fn unshare_files(&self, current_task: &CurrentTask) {
        if let Some(ref mut files) = *self.files.lock() {
            files.unshare();
            *current_task.files.borrow_mut() = Some(files.table.clone());
        }
    }

    pub fn mm(&self) -> Result<Arc<MemoryManager>, Errno> {
        self.mm.upgrade().ok_or_else(|| errno!(EINVAL))
    }

    /// Returns the file system context for this task.
    ///
    /// # Errors
    ///
    /// Returns [`Err(ESRCH)`] if the task has exited and released its file system context.
    pub fn fs(&self) -> Result<Arc<FsContext>, Errno> {
        self.fs.upgrade().ok_or_else(|| errno!(ESRCH))
    }

    /// Returns `true` if the task's live resources (`files`, `mm`, and `fs`) have been released.
    pub(crate) fn is_released(&self) -> bool {
        self.files.lock().is_none() && self.mm.is_none() && self.fs.is_none()
    }
}

/// A synchronized container for a Zircon thread and its cached KOID.
#[derive(Debug, Clone)]
pub struct ZirconThread {
    /// The underlying Zircon thread.
    ///
    /// # Thread Safety
    ///
    /// Blocking operations are unsafe while holding RCU read locks. However, references to this
    /// thread must be held across blocking operations (e.g., futex waits). The [`ZirconThread`]
    /// container as a whole is guarded by RCU because it is a member of the RCU-guarded
    /// [`TaskRunningState`]. This field is reference counted so it can be accessed outside of RCU
    /// locks through a strong reference.
    ///
    /// Holding a reference to the thread does not guarantee that the task to which it belongs will
    /// continue running. The task may exit at any time. The thread will continue to exist in memory
    /// until all references are dropped. When the task exits and execution stops, reference holders
    /// will observe the thread transition to [`zx::ThreadState::Dead`] normally.
    pub thread: Arc<zx::Thread>,
    koid: OnceLock<zx::Koid>,
}

impl ZirconThread {
    pub fn new(thread: Arc<zx::Thread>) -> Self {
        Self { thread, koid: OnceLock::new() }
    }

    /// Returns the cached KOID of the underlying Zircon thread, querying Zircon on first access.
    pub fn koid(&self) -> zx::Koid {
        *self.koid.get_or_init(|| self.thread.koid().expect("Failed to get thread koid"))
    }
}

impl Deref for ZirconThread {
    type Target = Arc<zx::Thread>;
    fn deref(&self) -> &Self::Target {
        &self.thread
    }
}
