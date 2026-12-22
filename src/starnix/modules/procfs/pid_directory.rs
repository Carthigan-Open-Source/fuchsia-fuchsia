// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fs::{HidePid, ProcFs};
use fuchsia_rcu::RcuReadScope;
use starnix_core::mm::{
    MemoryAccessor, MemoryAccessorExt, MemoryManager, MemoryManagerState, MemoryStats, PAGE_SIZE,
    ProcMapsFile, ProcPagemapFile, ProcSmapsFile, ProcSmapsRollupFile, StatsCacheMode,
};
use starnix_core::security;
use starnix_core::task::{
    CurrentTask, Pid, Task, TaskContainer, TaskEntryScope, TaskExecReadScope, path_from_root,
    register_delayed_call,
};
use starnix_core::vfs::buffers::{InputBuffer, InputBufferExt, OutputBuffer};
use starnix_core::vfs::pseudo::dynamic_file::{DynamicFile, DynamicFileBuf, DynamicFileSource};
use starnix_core::vfs::pseudo::simple_file::{
    BytesFile, BytesFileOps, SimpleFileNode, parse_i32_file, parse_unsigned_file,
    serialize_for_file,
};
use starnix_core::vfs::pseudo::stub_bytes_file::StubBytesFile;
use starnix_core::vfs::pseudo::vec_directory::{VecDirectory, VecDirectoryEntry};
use starnix_core::vfs::{
    AppendLockWriteGuard, CallbackSymlinkNode, CheckAccessReason, CloseFreeSafe, DirEntry,
    DirEntryOps, DirectoryEntryType, DirentSink, FdFlags, FdNumber, FileHandle, FileObject,
    FileOps, FileSystemHandle, FsNode, FsNodeAttrFlags, FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr,
    FsString, MountNamespaceFile, Namespace, ProcMountinfoFile, ProcMountsFile, RevalidateResult,
    SeekTarget, StatxFlags, SymlinkTarget, default_seek, emit_dotdot, fileops_impl_directory,
    fileops_impl_noop_sync, fileops_impl_seekable, fileops_impl_unbounded_seek,
    fs_node_impl_dir_readonly, fs_node_impl_dir_readonly_ops, fs_node_impl_not_dir,
    fs_node_impl_symlink,
};
use starnix_logging::{bug_ref, track_stub};
use starnix_sync::{
    DynamicLockDepRwLock, LockDepMutex, LockDepReadGuard, LockDepWriteGuard, PollerWalkBudgetLock,
    WriteProofToken,
};

use starnix_task_command::TaskCommand;
use starnix_types::time::duration_to_scheduler_clock;
use starnix_uapi::auth::{
    CAP_SYS_NICE, CAP_SYS_RESOURCE, FsCred, PTRACE_MODE_ATTACH_FSCREDS, PTRACE_MODE_NOAUDIT,
    PTRACE_MODE_READ_FSCREDS, PtraceAccessMode,
};
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::{Access, FileMode, mode};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::resource_limits::Resource;
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::{
    OOM_ADJUST_MIN, OOM_DISABLE, OOM_SCORE_ADJ_MIN, RLIM_INFINITY, errno, error, ino_t, off_t,
    pid_t, uapi,
};
use std::borrow::Cow;
use std::ops::{Deref, Range};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Weak};

/// Base link count for a directory (`.` and `..`).
const BASE_DIR_LINK_COUNT: usize = 2;

/// Static table of entries in `/proc/<pid>` and `/proc/<pid>/task/<tid>`.
const TASK_ENTRIES: &[(&[u8], FileMode)] = &[
    // NOTE: keep entries in sync with `TaskDirectoryNode::lookup()`.
    (b"cgroup", mode!(IFREG, 0o444)),
    (b"cwd", mode!(IFLNK, 0o777)),
    (b"exe", mode!(IFLNK, 0o777)),
    (b"fd", mode!(IFDIR, 0o500)),
    (b"fdinfo", mode!(IFDIR, 0o555)),
    (b"io", mode!(IFREG, 0o400)),
    (b"limits", mode!(IFREG, 0o444)),
    (b"maps", mode!(IFREG, 0o444)),
    (b"mem", mode!(IFREG, 0o600)),
    (b"root", mode!(IFLNK, 0o777)),
    (b"sched", mode!(IFREG, 0o644)),
    (b"schedstat", mode!(IFREG, 0o444)),
    (b"smaps", mode!(IFREG, 0o444)),
    (b"smaps_rollup", mode!(IFREG, 0o444)),
    (b"stat", mode!(IFREG, 0o444)),
    (b"statm", mode!(IFREG, 0o444)),
    (b"status", mode!(IFREG, 0o444)),
    (b"cmdline", mode!(IFREG, 0o444)),
    (b"environ", mode!(IFREG, 0o400)),
    (b"auxv", mode!(IFREG, 0o400)),
    (b"comm", mode!(IFREG, 0o644)),
    (b"attr", mode!(IFDIR, 0o555)),
    (b"ns", mode!(IFDIR, 0o511)),
    (b"mountinfo", mode!(IFREG, 0o444)),
    (b"mounts", mode!(IFREG, 0o444)),
    (b"oom_adj", mode!(IFREG, 0o744)),
    (b"oom_score", mode!(IFREG, 0o444)),
    (b"oom_score_adj", mode!(IFREG, 0o744)),
    (b"timerslack_ns", mode!(IFREG, 0o666)),
    (b"wchan", mode!(IFREG, 0o444)),
    (b"clear_refs", mode!(IFREG, 0o200)),
    (b"pagemap", mode!(IFREG, 0o400)),
    (b"personality", mode!(IFREG, 0o400)),
    // "task" must be last so we can dynamically include it for ThreadGroups.
    (b"task", mode!(IFDIR, 0o555)),
];

/// Returns entries for the `scope` of a task.
fn task_entries(scope: TaskEntryScope) -> &'static [(&'static [u8], FileMode)] {
    match scope {
        TaskEntryScope::Task => &TASK_ENTRIES[..TASK_ENTRIES.len() - 1],
        TaskEntryScope::ThreadGroup => TASK_ENTRIES,
    }
}

/// Represents a directory node for either `/proc/<pid>` or `/proc/<pid>/task/<tid>`.
///
/// This directory lazily creates its child entries to save memory.
///
/// It pre-allocates a range of inode numbers (`inode_range`) for all its child entries to mark
/// them as unchanged when re-accessed.
///
/// Child entries are owned by the task's effective uid/gid at the time they are looked up. The
/// directory node itself also refreshes its owner on stat, so it reflects credential changes made
/// after it was created.
pub struct TaskDirectory {
    target: TaskContainer,
    inode_range: Range<ino_t>,
    /// Inode numbers for the entries of `attr`, reserved here so that they don't change each time
    /// `attr` is looked up again.
    attr_inode_range: Range<ino_t>,
}

#[derive(Clone)]
struct TaskDirectoryNode {
    task_directory: Arc<TaskDirectory>,
}

impl Deref for TaskDirectoryNode {
    type Target = TaskDirectory;

    fn deref(&self) -> &Self::Target {
        &self.task_directory
    }
}

/// Refreshes `node`'s `uid`/`gid` to `task`'s effective uid and gid.
fn update_task_node_info(node: &FsNode, task: &Task) {
    let need_update = {
        let creds = task.real_creds().euid_as_fscred();
        let info = node.info();
        info.uid != creds.uid || info.gid != creds.gid
    };
    if need_update {
        node.update_info(|info| {
            // Read the creds again under the lock. Otherwise a refresh that read them before a
            // concurrent credential change could overwrite the new owner with the old one.
            let creds = task.real_creds().euid_as_fscred();
            info.uid = creds.uid;
            info.gid = creds.gid;
        });
    }
}

impl TaskDirectory {
    fn new(fs: &FileSystemHandle, task: &Arc<Task>, target: TaskContainer) -> FsNodeHandle {
        let creds = task.real_creds().euid_as_fscred();
        let scope = target.scope;
        fs.create_node_and_allocate_node_id(
            TaskDirectoryNode {
                task_directory: Arc::new(TaskDirectory {
                    target,
                    inode_range: fs.allocate_ino_range(task_entries(scope).len()),
                    attr_inode_range: fs.allocate_ino_range(ATTR_ENTRIES.len()),
                }),
            },
            FsNodeInfo::new(mode!(IFDIR, 0o555), creds),
        )
    }
}

/// Resolves `target` and checks that `hidepid=invisible` on `node`'s procfs mount lets
/// `current_task` see it.
///
/// Returns `Ok(None)` if the task has exited (so that a caller revalidating a `DirEntry` evicts
/// it), or `Err(ENOENT)` if `hidepid=invisible` hides the task from `current_task`.
fn resolve_visible_task(
    target: &TaskContainer,
    current_task: &CurrentTask,
    node: &FsNode,
) -> Result<Option<Arc<Task>>, Errno> {
    let Ok(task) = target.get_task() else {
        return Ok(None);
    };
    if let Some(proc_fs) = node.fs().downcast_ops::<ProcFs>() {
        if !proc_fs.has_pid_permissions(current_task, &task, HidePid::Invisible) {
            return error!(ENOENT);
        }
    }
    Ok(Some(task))
}

/// Revalidates `/proc/<pid>` and `/proc/<pid>/task/<tid>` `DirEntry`s against task liveness and
/// `hidepid=invisible`, and updates `uid`/`gid` on credential changes.
struct TaskDirectoryDirEntryOps {
    target: TaskContainer,
}

impl DirEntryOps for TaskDirectoryDirEntryOps {
    fn revalidate(
        &self,
        current_task: &CurrentTask,
        dir_entry: &DirEntry,
    ) -> Result<RevalidateResult, Errno> {
        let Some(task) = resolve_visible_task(&self.target, current_task, &dir_entry.node)? else {
            return Ok(RevalidateResult::Destroy);
        };
        update_task_node_info(&dir_entry.node, &task);
        Ok(RevalidateResult::Valid)
    }
}

/// Revalidates `/proc/<pid>` child `DirEntry`s against task liveness and updates `uid`/`gid` on
/// credential changes.
///
/// Unlike [`TaskDirectoryDirEntryOps`], this does not check `hidepid`: path walks through
/// `/proc/<pid>` or `task/<tid>` already enforce `hidepid` on the parent directory, while lookups
/// through an already-open subdirectory FD (`attr`, `fd`, `fdinfo`, `ns`) remain allowed.
struct TaskChildDirEntryOps {
    target: TaskContainer,
}

impl DirEntryOps for TaskChildDirEntryOps {
    fn revalidate(
        &self,
        _current_task: &CurrentTask,
        dir_entry: &DirEntry,
    ) -> Result<RevalidateResult, Errno> {
        let Ok(task) = self.target.get_task() else {
            return Ok(RevalidateResult::Destroy);
        };
        update_task_node_info(&dir_entry.node, &task);
        Ok(RevalidateResult::Valid)
    }
}

/// Implements `create_dir_entry_ops`, `check_access`, and read-only directory ops for task
/// directories (`TaskDirectoryNode` and `TaskListDirectory`). Implementors provide their own
/// `fetch_and_refresh_info` to refresh node metadata on stat.
macro_rules! task_dir_impl_readonly {
    () => {
        // Used for `/proc/<pid>` and `/proc/<pid>/task/<tid>`, whose parents (`ProcDirectory` and
        // `TaskListDirectory`) do not implement `create_child_dir_entry_ops`. For
        // `TaskListDirectory` (`/proc/<pid>/task`), `DirEntry` creation prefers the parent
        // `TaskDirectoryNode::create_child_dir_entry_ops` (`TaskChildDirEntryOps`), which is safe
        // because `/proc/<pid>`'s `check_access` already enforces `hidepid`.
        fn create_dir_entry_ops(&self) -> Box<dyn DirEntryOps> {
            Box::new(TaskDirectoryDirEntryOps { target: self.target.clone() })
        }

        fn check_access(
            &self,
            node: &FsNode,
            current_task: &CurrentTask,
            permission_flags: security::PermissionFlags,
            info: &DynamicLockDepRwLock<FsNodeInfo>,
            reason: CheckAccessReason,
            audit_context: security::Auditable<'_>,
        ) -> Result<(), Errno> {
            if let Some(proc_fs) = node.fs().downcast_ops::<ProcFs>() {
                proc_fs.check_pid_access(current_task, &self.target, HidePid::NoAccess)?;
            }
            node.readonly_dir_check_access_impl(
                current_task,
                permission_flags,
                reason,
                info,
                audit_context,
            )
        }

        fs_node_impl_dir_readonly_ops!();
    };
}

impl FsNodeOps for TaskDirectoryNode {
    task_dir_impl_readonly!();

    // Revalidate direct children (`stat`, `fd`, `attr`, `task`, ...) against task liveness and
    // credential changes. `DirEntry` creation prefers these parent ops over a child node's own
    // `create_dir_entry_ops` (including `TaskListDirectory` for `/proc/<pid>/task`), which is safe
    // because `/proc/<pid>`'s `check_access` already enforces `hidepid`.
    fn create_child_dir_entry_ops(&self) -> Option<Box<dyn DirEntryOps>> {
        Some(Box::new(TaskChildDirEntryOps { target: self.target.clone() }))
    }

    fn fetch_and_refresh_info<'a>(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        _flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        if let Some(target_task) = resolve_visible_task(&self.target, current_task, node)? {
            update_task_node_info(node, &target_task);
        }
        Ok(info.read())
    }

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new(self.clone()))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let task = self.target.get_task()?;
        let target = self.target.clone();
        let creds = task.real_creds().euid_as_fscred();
        let fs = entry.node.fs();
        let (mode, ino) = task_entries(self.target.scope)
            .iter()
            .enumerate()
            .find_map(|(index, (n, mode))| {
                if name == *n {
                    Some((*mode, self.inode_range.start + index as ino_t))
                } else {
                    None
                }
            })
            .ok_or_else(|| errno!(ENOENT))?;

        // NOTE: keep entries in sync with `task_entries()`.
        let ops: Box<dyn FsNodeOps> = match &**name {
            b"cgroup" => Box::new(CgroupFile::new_node(target)),
            b"cwd" => Box::new(TaskSymlinkNode::new(target, TaskSymlinkKind::Cwd)),
            b"exe" => Box::new(TaskSymlinkNode::new(target, TaskSymlinkKind::Exe)),
            b"fd" => Box::new(FdDirectory::new(target)),
            b"fdinfo" => Box::new(FdInfoDirectory::new(target)),
            b"io" => Box::new(IoFile::new_node()),
            b"limits" => Box::new(LimitsFile::new_node(target)),
            b"maps" => {
                let target_for_file = target.clone();
                Box::new(PtraceCheckedNode::new_node(target, PTRACE_MODE_READ_FSCREDS, move |mm| {
                    ProcMapsFile::new(mm, target_for_file.clone())
                }))
            }
            b"mem" => Box::new(MemFile::new_node(target)),
            b"root" => Box::new(TaskSymlinkNode::new(target, TaskSymlinkKind::Root)),
            b"sched" => Box::new(StubBytesFile::new_node_read_only(
                bug_ref!("https://fxbug.dev/322893980"),
                b"",
            )),
            b"schedstat" => Box::new(StubBytesFile::new_node_read_only(
                bug_ref!("https://fxbug.dev/322894256"),
                b"",
            )),
            b"smaps" => {
                let target_for_file = target.clone();
                Box::new(PtraceCheckedNode::new_node(target, PTRACE_MODE_READ_FSCREDS, move |mm| {
                    ProcSmapsFile::new(mm, target_for_file.clone())
                }))
            }
            b"smaps_rollup" => {
                let target_for_file = target.clone();
                Box::new(PtraceCheckedNode::new_node(target, PTRACE_MODE_READ_FSCREDS, move |mm| {
                    ProcSmapsRollupFile::new(mm, target_for_file.clone())
                }))
            }
            b"stat" => Box::new(StatFile::new_node(target)),
            b"statm" => Box::new(StatmFile::new_node(target)),
            b"status" => Box::new(StatusFile::new_node(target)),
            b"cmdline" => Box::new(CmdlineFile::new_node(target)),
            b"environ" => {
                Box::new(MmRangeFile::new_node(target, |s| (s.environ_start, s.environ_end)))
            }
            b"auxv" => Box::new(MmRangeFile::new_node(target, |s| (s.auxv_start, s.auxv_end))),
            b"comm" => Box::new(CommFile::new_node(target)),
            b"attr" => Box::new(AttrDirectory::new(target, self.attr_inode_range.clone())),
            b"ns" => Box::new(NsDirectory::new(target)),
            b"mountinfo" => Box::new(ProcMountinfoFile::new_node(target)),
            b"mounts" => Box::new(ProcMountsFile::new_node(target)),
            b"oom_adj" => Box::new(OomAdjFile::new_node(target)),
            b"oom_score" => Box::new(OomScoreFile::new_node(target)),
            b"oom_score_adj" => Box::new(OomScoreAdjFile::new_node(target)),
            b"timerslack_ns" => Box::new(TimerslackNsFile::new_node(target)),
            b"wchan" => Box::new(BytesFile::new_node(b"0".to_vec())),
            b"clear_refs" => Box::new(ClearRefsFile::new_node(target)),
            b"pagemap" => Box::new(PtraceCheckedNode::new_node_with_current_task(
                target,
                PTRACE_MODE_READ_FSCREDS,
                |current_task, mm| ProcPagemapFile::new(current_task, mm),
            )),
            b"personality" => Box::new(PersonalityFile::new_node(target)),
            b"task" => Box::new(TaskListDirectory::new_node(target.pid)),
            name => unreachable!(
                "entry \"{:?}\" should be supported to keep in sync with task_entries()",
                name
            ),
        };

        Ok(fs.create_node(ino, ops, FsNodeInfo::new(mode, creds)))
    }
}

/// `TaskDirectory` doesn't implement the `close` method.
impl CloseFreeSafe for TaskDirectory {}
impl FileOps for TaskDirectory {
    fileops_impl_directory!();
    fileops_impl_noop_sync!();
    fileops_impl_unbounded_seek!();

    fn readdir(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        let _task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        emit_dotdot(file, sink)?;

        // Skip through the entries until the current offset is reached.
        // Subtract 2 from the offset to account for `.` and `..`.
        for (index, (name, mode)) in
            task_entries(self.target.scope).iter().enumerate().skip(sink.offset() as usize - 2)
        {
            sink.add(
                self.inode_range.start + index as ino_t,
                sink.offset() + 1,
                DirectoryEntryType::from_mode(*mode),
                (*name).into(),
            )?;
        }
        Ok(())
    }

    fn as_pid(&self, _file: &FileObject) -> Result<Pid, Errno> {
        Ok(self.target.pid.clone())
    }
}

/// Creates an [`FsNode`] that represents the `/proc/<pid>` directory for `task`.
pub fn pid_directory(
    current_task: &CurrentTask,
    fs: &FileSystemHandle,
    task: &Arc<Task>,
    tid: Pid,
) -> FsNodeHandle {
    // proc(5): "The files inside each /proc/pid directory are normally
    // owned by the effective user and effective group ID of the process."
    let fs_node =
        TaskDirectory::new(fs, task, TaskContainer::from_thread_group(task.pid.clone(), tid));

    security::task_to_fs_node(current_task, task, &fs_node);
    fs_node
}

/// Creates an [`FsNode`] that represents the `/proc/<pid>/task/<tid>` directory for `task`.
fn tid_directory(
    current_task: &CurrentTask,
    fs: &FileSystemHandle,
    task: &Arc<Task>,
) -> FsNodeHandle {
    let fs_node = TaskDirectory::new(fs, task, TaskContainer::from_task(task));
    security::task_to_fs_node(current_task, task, &fs_node);
    fs_node
}

/// Identifies which magic symlink target a [`TaskSymlinkNode`] resolves.
#[derive(Clone, Copy)]
enum TaskSymlinkKind {
    Cwd,
    Exe,
    Root,
}

/// A `/proc/<pid>/{cwd,exe,root}` or `/proc/<pid>/task/<tid>/{cwd,exe,root}` magic symlink node.
///
/// Enforces `PTRACE_MODE_READ_FSCREDS` on `readlink` (gating both `readlink`/`readlinkat` and VFS
/// symlink traversal), matching Linux's `proc_pid_readlink` and `proc_pid_get_link`. Fails with
/// `EACCES` when ptrace read access is denied, and `ENOENT` once the target task has exited
/// (including unreaped zombies and reaped tasks) or lacks an executable `mm`.
struct TaskSymlinkNode {
    target: TaskContainer,
    kind: TaskSymlinkKind,
}

impl TaskSymlinkNode {
    fn new(target: TaskContainer, kind: TaskSymlinkKind) -> Self {
        Self { target, kind }
    }
}

impl FsNodeOps for TaskSymlinkNode {
    fs_node_impl_symlink!();

    fn readlink(&self, _node: &FsNode, current_task: &CurrentTask) -> Result<SymlinkTarget, Errno> {
        let task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        let node = match self.kind {
            TaskSymlinkKind::Exe => {
                let snapshot = current_task
                    .check_ptrace_access_mode(PTRACE_MODE_READ_FSCREDS, &task)
                    .map_err(|_| errno!(EACCES))?;
                snapshot
                    .mm()
                    .ok()
                    .and_then(|mm| mm.executable_node())
                    .ok_or_else(|| errno!(ENOENT))?
            }
            TaskSymlinkKind::Cwd | TaskSymlinkKind::Root => {
                let node = current_task
                    .check_ptrace_access_with(PTRACE_MODE_READ_FSCREDS, &task, |scope| {
                        let fs = scope.fs().ok()?;
                        Some(match self.kind {
                            TaskSymlinkKind::Cwd => fs.cwd(),
                            TaskSymlinkKind::Root => fs.root(),
                            TaskSymlinkKind::Exe => unreachable!(),
                        })
                    })
                    .map_err(|_| errno!(EACCES))?;
                node.ok_or_else(|| errno!(ENOENT))?
            }
        };
        Ok(SymlinkTarget::Node(node))
    }
}

/// Derives the symlink's mode from the mode in which the file was opened.
///
/// Readable and/or writable file descriptors also set execute permission on the symlink
/// (0500 for O_RDONLY, 0300 for O_WRONLY, 0700 for O_RDWR, and 0000 for O_PATH).
fn fd_symlink_mode(flags: OpenFlags) -> FileMode {
    let mut access = Access::from_open_flags(flags);
    if access.is_nontrivial() {
        access |= Access::EXEC;
    }
    FileMode::IFLNK | access.user_mode()
}

/// Resolves the task, FD number, and open file for `fd_as_str` in `target`, returning `ENOENT` if
/// `fd_as_str` is not a valid FD number, the task has exited (including unreaped zombies whose
/// `FdTable` has been released), or the FD is no longer open.
fn resolve_open_fd(
    target: &TaskContainer,
    fd_as_str: &FsStr,
) -> Result<(Arc<Task>, FdNumber, FileHandle), Errno> {
    let fd = FdNumber::from_fs_str(fd_as_str).map_err(|_| errno!(ENOENT))?;
    let task = target.get_task().map_err(|_| errno!(ENOENT))?;
    let files = task.files().map_err(|_| errno!(ENOENT))?;
    let file = files.get_allowing_opath(fd).map_err(|_| errno!(ENOENT))?;
    Ok((task, fd, file))
}

/// Resolves the task, FD number, and open file behind a `/proc/<pid>/{fd,fdinfo}/<fd>` `DirEntry`.
///
/// Returns `None` if the task has exited or the FD is no longer open, so that the caller evicts
/// the entry.
fn resolve_open_fd_entry(
    target: &TaskContainer,
    dir_entry: &DirEntry,
) -> Option<(Arc<Task>, FdNumber, FileHandle)> {
    resolve_open_fd(target, dir_entry.local_name(&RcuReadScope::new())).ok()
}

/// Revalidates `/proc/<pid>/fd/<fd>` symlinks against task and FD liveness, refreshing `uid`/`gid`
/// and updating the symlink mode when the FD number now refers to a file opened with a different
/// access mode (e.g. after `dup2()`, or `close()` and reopen).
struct FdDirEntryOps {
    target: TaskContainer,
}

impl DirEntryOps for FdDirEntryOps {
    fn revalidate(
        &self,
        _current_task: &CurrentTask,
        dir_entry: &DirEntry,
    ) -> Result<RevalidateResult, Errno> {
        let Some((task, fd, file)) = resolve_open_fd_entry(&self.target, dir_entry) else {
            return Ok(RevalidateResult::Destroy);
        };
        let need_update = {
            let creds = task.real_creds().euid_as_fscred();
            let mode = fd_symlink_mode(file.flags());
            let info = dir_entry.node.info();
            info.uid != creds.uid || info.gid != creds.gid || info.mode != mode
        };
        if !need_update {
            return Ok(RevalidateResult::Valid);
        }
        let Ok(running_state) = task.running_state() else {
            return Ok(RevalidateResult::Destroy);
        };
        let current_file = {
            // Hold `running_state.files` across `update_info` so `unshare(CLONE_FILES)` cannot swap
            // out the task's `FdTable` mid-update.
            let files_guard = running_state.files.lock();
            files_guard.as_ref().and_then(|files| {
                dir_entry.node.update_info(|info| {
                    // Re-read the FD and credentials so a stalled refresh cannot overwrite a newer
                    // mode (e.g. after `dup2()`) or owner with a stale one.
                    let current_file = files.table.get_allowing_opath(fd).ok()?;
                    let creds = task.real_creds().euid_as_fscred();
                    info.uid = creds.uid;
                    info.gid = creds.gid;
                    info.mode = fd_symlink_mode(current_file.flags());
                    Some(current_file)
                })
            })
        };
        if current_file.is_some() {
            Ok(RevalidateResult::Valid)
        } else {
            Ok(RevalidateResult::Destroy)
        }
    }
}

/// `FdDirectory` implements the directory listing operations for a `proc/<pid>/fd` directory.
///
/// Reading the directory returns a list of all the currently open file descriptors for the
/// associated task.
struct FdDirectory {
    target: TaskContainer,
}

impl FdDirectory {
    fn new(target: TaskContainer) -> Self {
        Self { target }
    }
}

impl FsNodeOps for FdDirectory {
    fs_node_impl_dir_readonly!();

    fn create_child_dir_entry_ops(&self) -> Option<Box<dyn DirEntryOps>> {
        Some(Box::new(FdDirEntryOps { target: self.target.clone() }))
    }

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let _task = self.target.get_task()?;
        Ok(Box::new(FdDirectoryFileOps {
            target: self.target.clone(),
            entry_type: DirectoryEntryType::LNK,
        }))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        // Make sure that the task is alive and the file descriptor exists before creating the node.
        let (task, fd, file) = resolve_open_fd(&self.target, name)?;
        let mode = fd_symlink_mode(file.flags());
        let target = self.target.clone();
        Ok(entry.node.fs().create_node_and_allocate_node_id(
            CallbackSymlinkNode::new(move || {
                // On Linux, reading a held `fd/<n>` symlink fails with `EACCES` once the task is
                // reaped, and `ENOENT` on an unreaped zombie or closed descriptor.
                let task = target.get_task().map_err(|_| errno!(EACCES))?;
                let files = task.files().map_err(|_| errno!(ENOENT))?;
                let file = files.get_allowing_opath(fd).map_err(|_| errno!(ENOENT))?;
                Ok(SymlinkTarget::Node(file.name.clone()))
            }),
            FsNodeInfo::new(mode, task.real_creds().euid_as_fscred()),
        ))
    }
}

/// The entries in `/proc/<pid>/ns`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NsType {
    Cgroup,
    Ipc,
    Mnt,
    Net,
    Pid,
    PidForChildren,
    Time,
    TimeForChildren,
    User,
    Uts,
}

impl NsType {
    /// All entries, in `/proc/<pid>/ns` listing order.
    const ALL: [NsType; 10] = [
        NsType::Cgroup,
        NsType::Ipc,
        NsType::Mnt,
        NsType::Net,
        NsType::Pid,
        NsType::PidForChildren,
        NsType::Time,
        NsType::TimeForChildren,
        NsType::User,
        NsType::Uts,
    ];

    /// Returns the entry's name in `/proc/<pid>/ns`.
    fn name(self) -> &'static str {
        match self {
            NsType::Cgroup => "cgroup",
            NsType::Ipc => "ipc",
            NsType::Mnt => "mnt",
            NsType::Net => "net",
            NsType::Pid => "pid",
            NsType::PidForChildren => "pid_for_children",
            NsType::Time => "time",
            NsType::TimeForChildren => "time_for_children",
            NsType::User => "user",
            NsType::Uts => "uts",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "cgroup" => Some(NsType::Cgroup),
            "ipc" => Some(NsType::Ipc),
            "mnt" => Some(NsType::Mnt),
            "net" => Some(NsType::Net),
            "pid" => Some(NsType::Pid),
            "pid_for_children" => Some(NsType::PidForChildren),
            "time" => Some(NsType::Time),
            "time_for_children" => Some(NsType::TimeForChildren),
            "user" => Some(NsType::User),
            "uts" => Some(NsType::Uts),
            _ => None,
        }
    }

    /// Returns the type of namespace the entry's link refers to: `pid_for_children` and
    /// `time_for_children` refer to `pid` and `time` namespaces, so their link targets use the
    /// `pid:` and `time:` prefixes.
    fn link_type(self) -> Self {
        match self {
            NsType::PidForChildren => NsType::Pid,
            NsType::TimeForChildren => NsType::Time,
            ns_type => ns_type,
        }
    }

    /// Captures the ID (and [`Namespace`] handle for `NsType::Mnt`) of the scoped task's
    /// namespace of this type, or returns `None` if the task has exited (including zombies).
    ///
    /// Namespace types without per-namespace IDs in Starnix use fixed placeholder IDs from the
    /// `0xEFFF_FFF9..=0xEFFF_FFFF` range that Linux uses for initial namespaces, which does not
    /// collide with `Namespace::id` (counting up from 1).
    /// TODO(https://fxbug.dev/297313673): Report real per-namespace `nsfs` inode IDs.
    fn capture(self, scope: &mut TaskExecReadScope<'_>) -> Option<CapturedNs> {
        let fs = scope.fs().ok()?;
        let (id, mount_namespace) = match self {
            NsType::Mnt => {
                let mount_namespace = fs.namespace();
                (mount_namespace.id, Some(mount_namespace))
            }
            NsType::Net => (0xEFFF_FFF9, None),
            NsType::Time | NsType::TimeForChildren => (0xEFFF_FFFA, None),
            NsType::Cgroup => (0xEFFF_FFFB, None),
            NsType::Pid | NsType::PidForChildren => (0xEFFF_FFFC, None),
            NsType::User => (0xEFFF_FFFD, None),
            NsType::Uts => (0xEFFF_FFFE, None),
            NsType::Ipc => (0xEFFF_FFFF, None),
        };
        Some(CapturedNs { id, mount_namespace })
    }
}

/// Namespace ID (and mount namespace handle for `NsType::Mnt`) captured from a
/// [`TaskExecReadScope`].
struct CapturedNs {
    id: u64,
    mount_namespace: Option<Arc<Namespace>>,
}

impl Drop for CapturedNs {
    fn drop(&mut self) {
        if let Some(mount_namespace) = self.mount_namespace.take() {
            // Defer dropping the final `Namespace` reference so callers holding directory locks
            // (such as `NsDirectory::lookup` under `DirEntryChildrenLevel`) never tear down mounts
            // or filesystems synchronously if the target task exits or unshares concurrently.
            if let Some(mount_namespace) = Arc::into_inner(mount_namespace) {
                register_delayed_call(move |_| drop(mount_namespace));
            }
        }
    }
}

/// Parses a `/proc/<pid>/ns` entry name: either `<ns>` (the link) or `<ns>:[<id>]` (the link's
/// target). Returns `None` if `name` is neither.
fn parse_ns_entry_name(name: &[u8]) -> Option<(NsType, Option<u64>)> {
    let name = std::str::from_utf8(name).ok()?;
    let Some((ns, target)) = name.split_once(':') else {
        return Some((NsType::from_name(name)?, None));
    };
    let ns_type = NsType::from_name(ns)?;
    // Only the form that links actually point to is accepted: the `<ns>` of a target is never
    // `pid_for_children` or `time_for_children`.
    if ns_type.link_type() != ns_type {
        return None;
    }
    let digits = target.strip_prefix('[')?.strip_suffix(']')?;
    // Reject non-canonical forms like `+1` or `01` so they cannot create duplicate cached entries.
    if digits.starts_with(['+', '0']) {
        return None;
    }
    let id = digits.parse().ok()?;
    Some((ns_type, Some(id)))
}

/// Entries exposed in `/proc/<pid>/attr` and `/proc/<pid>/task/<tid>/attr` with their modes, in
/// the order that readdir lists them, which matches Linux.
const ATTR_ENTRIES: &[(&str, security::ProcAttr, FileMode)] = &[
    ("current", security::ProcAttr::Current, mode!(IFREG, 0o666)),
    ("prev", security::ProcAttr::Previous, mode!(IFREG, 0o444)),
    ("exec", security::ProcAttr::Exec, mode!(IFREG, 0o666)),
    ("fscreate", security::ProcAttr::FsCreate, mode!(IFREG, 0o666)),
    ("keycreate", security::ProcAttr::KeyCreate, mode!(IFREG, 0o666)),
    ("sockcreate", security::ProcAttr::SockCreate, mode!(IFREG, 0o666)),
];

/// Represents the `/proc/<pid>/attr` or `/proc/<pid>/task/<tid>/attr` directory.
///
/// This directory lazily creates its child entries on lookup. Each entry is owned by the task's
/// effective uid/gid at the time it is looked up.
///
/// The inode numbers of the entries come from `inode_range`, which is reserved by the parent
/// `TaskDirectory`. They therefore stay the same across instances of this directory for as long as
/// that `TaskDirectory` lives, like the inode numbers of the other `/proc/<pid>` entries.
#[derive(Clone)]
struct AttrDirectory {
    target: TaskContainer,
    inode_range: Range<ino_t>,
}

impl AttrDirectory {
    fn new(target: TaskContainer, inode_range: Range<ino_t>) -> Self {
        Self { target, inode_range }
    }
}

impl FsNodeOps for AttrDirectory {
    fs_node_impl_dir_readonly!();

    fn create_child_dir_entry_ops(&self) -> Option<Box<dyn DirEntryOps>> {
        Some(Box::new(TaskChildDirEntryOps { target: self.target.clone() }))
    }

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new(self.clone()))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let (index, &(_, attr, mode)) = ATTR_ENTRIES
            .iter()
            .enumerate()
            .find(|&(_, &(entry_name, _, _))| name == entry_name)
            .ok_or_else(|| errno!(ENOENT))?;
        // Entries of a task that no longer exists don't exist either.
        let task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        let ino = self.inode_range.start + index as ino_t;
        Ok(entry.node.fs().create_node(
            ino,
            AttrNode::new(self.target.clone(), attr),
            FsNodeInfo::new(mode, task.real_creds().euid_as_fscred()),
        ))
    }
}

/// `AttrDirectory` doesn't implement the `close` method.
impl CloseFreeSafe for AttrDirectory {}
impl FileOps for AttrDirectory {
    fileops_impl_directory!();
    fileops_impl_noop_sync!();
    fileops_impl_unbounded_seek!();

    fn readdir(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        // Like Linux, listing the directory of a task that no longer exists fails.
        let _task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        emit_dotdot(file, sink)?;

        // Skip through the entries until the current offset is reached.
        // Subtract 2 from the offset to account for `.` and `..`.
        for (index, &(name, _, mode)) in
            ATTR_ENTRIES.iter().enumerate().skip(sink.offset() as usize - 2)
        {
            sink.add(
                self.inode_range.start + index as ino_t,
                sink.offset() + 1,
                DirectoryEntryType::from_mode(mode),
                name.into(),
            )?;
        }
        Ok(())
    }
}

/// /proc/<pid>/attr directory entry.
struct AttrNode {
    attr: security::ProcAttr,
    target: TaskContainer,
}

impl AttrNode {
    fn new(target: TaskContainer, attr: security::ProcAttr) -> impl FsNodeOps {
        SimpleFileNode::new(move |_| Ok(AttrNode { attr, target: target.clone() }))
    }
}

impl FileOps for AttrNode {
    fileops_impl_seekable!();
    fileops_impl_noop_sync!();

    fn writes_update_seek_offset(&self) -> bool {
        false
    }

    fn read(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let task = self.target.get_task()?;
        let response = security::get_procattr(current_task, &task, self.attr)?;
        data.write_tail(&response, offset)
    }

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let task = self.target.get_task()?;

        // If the current task is not the target then writes are not allowed.
        if current_task.task != task {
            return error!(EPERM);
        }
        if offset != 0 {
            return error!(EINVAL);
        }

        let data = data.read_to_vec_limited(*PAGE_SIZE as usize)?;
        let data_len = data.len();
        security::set_procattr(current_task, self.attr, data.as_slice())?;
        Ok(data_len)
    }
}

/// Checks `PTRACE_MODE_READ_FSCREDS` access to `task` for `/proc/<pid>/ns` operations and
/// captures `ns_type`'s namespace state from the same exec snapshot.
///
/// Returns `Err(EACCES)` if ptrace access is denied, `Ok(None)` if `task` has exited, or
/// `Ok(Some(captured))` with the captured namespace ID and handle.
///
/// Unlike `PtraceCheckedNode` (which exempts kernel threads without an `mm`), `/proc/<pid>/ns`
/// enforces ptrace read access unconditionally so unprivileged callers cannot read a kernel
/// thread's namespace IDs or follow its namespace links.
fn capture_ns_with_ptrace_access(
    current_task: &CurrentTask,
    task: &Task,
    ns_type: NsType,
) -> Result<Option<CapturedNs>, Errno> {
    current_task
        .check_ptrace_access_with(PTRACE_MODE_READ_FSCREDS, task, |scope| ns_type.capture(scope))
        .map_err(|_| errno!(EACCES))
}

/// A node representing a mount namespace in `/proc/<pid>/ns/mnt:[<id>]`.
///
/// Holds `Weak<Namespace>` so `FsNode` handles do not retain a `Namespace` or create reference
/// cycles with it (with full `nsfs` bind-mount persistence tracked under
/// `https://fxbug.dev/297313673`). Opening the node fails with `ENOENT` once the namespace is
/// gone.
///
/// Like an `nsfs` file on Linux, opening the node does not check ptrace access again: access is
/// checked when the `/proc/<pid>/ns` link is read or followed, so a node that was already
/// resolved (e.g. held by an `O_PATH` descriptor) can be reopened after the caller drops
/// privileges or the target task exits.
struct MountNamespaceNode {
    mount_namespace: Weak<Namespace>,
}

impl FsNodeOps for MountNamespaceNode {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let mount_namespace = self.mount_namespace.upgrade().ok_or_else(|| errno!(ENOENT))?;
        Ok(Box::new(MountNamespaceFile(mount_namespace)))
    }
}

/// A `/proc/<pid>/ns/<name>` symlink node.
///
/// Lazily resolves `<ns_type>:[<id>]` against `target` on `readlink`, failing with `EACCES`
/// without `PTRACE_MODE_READ_FSCREDS` access and `ENOENT` once the target task has exited.
struct NsSymlinkNode {
    target: TaskContainer,
    ns_type: NsType,
}

impl FsNodeOps for NsSymlinkNode {
    fs_node_impl_symlink!();

    fn readlink(&self, _node: &FsNode, current_task: &CurrentTask) -> Result<SymlinkTarget, Errno> {
        let task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        let link_type = self.ns_type.link_type();
        let ns = capture_ns_with_ptrace_access(current_task, &task, link_type)?
            .ok_or_else(|| errno!(ENOENT))?;
        Ok(SymlinkTarget::Path(format!("{}:[{}]", link_type.name(), ns.id).into()))
    }
}

/// Revalidates `/proc/<pid>/ns` entries against task liveness. Link entries also refresh
/// `uid`/`gid`; `<ns>:[<id>]` entries instead check ptrace access and namespace ID changes on
/// unshare or setns.
struct NsDirEntryOps {
    target: TaskContainer,
}

impl DirEntryOps for NsDirEntryOps {
    fn revalidate(
        &self,
        current_task: &CurrentTask,
        dir_entry: &DirEntry,
    ) -> Result<RevalidateResult, Errno> {
        let Ok(task) = self.target.get_task() else {
            return Ok(RevalidateResult::Destroy);
        };
        // Bind outside the `match` scrutinee so `RcuReadScope` is dropped before the arms take
        // locks or drop `Arc<Namespace>`.
        let parsed = parse_ns_entry_name(dir_entry.local_name(&RcuReadScope::new()));
        match parsed {
            None => Ok(RevalidateResult::Destroy),
            Some((_ns_type, None)) => {
                // Only the links follow the task's owner; `<ns>:[<id>]` entries stay root-owned.
                update_task_node_info(&dir_entry.node, &task);
                Ok(RevalidateResult::Valid)
            }
            Some((ns_type, Some(id))) => {
                // Linux requires ptrace access to read or follow a `/proc/<pid>/ns` link but not
                // to look up the link itself (e.g. `lstat`). Starnix follows the link by looking
                // up its `<ns>:[<id>]` target in this directory, so such entries require the same
                // access.
                let ns = capture_ns_with_ptrace_access(current_task, &task, ns_type)?;
                if ns.is_some_and(|ns| ns.id == id) {
                    Ok(RevalidateResult::Valid)
                } else {
                    Ok(RevalidateResult::Destroy)
                }
            }
        }
    }
}

/// /proc/[pid]/ns directory
struct NsDirectory {
    target: TaskContainer,
}

impl NsDirectory {
    fn new(target: TaskContainer) -> Self {
        Self { target }
    }
}

impl FsNodeOps for NsDirectory {
    fs_node_impl_dir_readonly!();

    fn create_child_dir_entry_ops(&self) -> Option<Box<dyn DirEntryOps>> {
        Some(Box::new(NsDirEntryOps { target: self.target.clone() }))
    }

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        // For each namespace, this contains a link to the current identifier of the given namespace
        // for the target task.
        Ok(VecDirectory::new_file(
            NsType::ALL
                .into_iter()
                .map(|ns_type| VecDirectoryEntry {
                    entry_type: DirectoryEntryType::LNK,
                    name: FsString::from(ns_type.name()),
                    inode: None,
                })
                .collect(),
        ))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        // If name is a given namespace, link to the current identifier of that namespace for
        // the target task.
        // If name is {namespace}:[id], get a file descriptor for the given namespace.
        let task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        let (ns_type, id) = parse_ns_entry_name(name).ok_or_else(|| errno!(ENOENT))?;
        let Some(id) = id else {
            return Ok(entry.node.fs().create_node_and_allocate_node_id(
                NsSymlinkNode { target: self.target.clone(), ns_type },
                FsNodeInfo::new(mode!(IFLNK, 0o777), task.real_creds().euid_as_fscred()),
            ));
        };

        // See `NsDirEntryOps::revalidate`.
        let ns = capture_ns_with_ptrace_access(current_task, &task, ns_type)?
            .ok_or_else(|| errno!(ENOENT))?;
        // The ID must be the target's current one, so a stale name (e.g. after the target
        // unshares) is not resolved and cached as if it were current.
        if ns.id != id {
            return error!(ENOENT);
        }
        // Unlike the `/proc/<pid>/ns/<name>` link, the namespace file it resolves to is owned by
        // root, whichever task it was reached through, as on Linux.
        let node_info = FsNodeInfo::new(mode!(IFREG, 0o444), FsCred::root());
        match ns.mount_namespace.as_ref() {
            Some(mount_namespace) => {
                // TODO(https://fxbug.dev/297313673): Implement `nsfs`.
                Ok(entry.node.fs().create_node_and_allocate_node_id(
                    MountNamespaceNode { mount_namespace: Arc::downgrade(mount_namespace) },
                    node_info,
                ))
            }
            None => {
                track_stub!(TODO("https://fxbug.dev/297313673"), ns_type.name());
                Ok(entry
                    .node
                    .fs()
                    .create_node_and_allocate_node_id(BytesFile::new_node(vec![]), node_info))
            }
        }
    }
}

/// Revalidates `/proc/<pid>/fdinfo/<fd>` regular files against task and FD liveness,
/// refreshing `uid`/`gid`.
struct FdInfoDirEntryOps {
    target: TaskContainer,
}

impl DirEntryOps for FdInfoDirEntryOps {
    fn revalidate(
        &self,
        _current_task: &CurrentTask,
        dir_entry: &DirEntry,
    ) -> Result<RevalidateResult, Errno> {
        let Some((task, _fd, _file)) = resolve_open_fd_entry(&self.target, dir_entry) else {
            return Ok(RevalidateResult::Destroy);
        };
        update_task_node_info(&dir_entry.node, &task);
        Ok(RevalidateResult::Valid)
    }
}

/// `FdInfoDirectory` implements the directory listing operations for a `proc/<pid>/fdinfo`
/// directory.
///
/// Reading the directory returns a list of all the currently open file descriptors for the
/// associated task.
struct FdInfoDirectory {
    target: TaskContainer,
}

impl FdInfoDirectory {
    fn new(target: TaskContainer) -> Self {
        Self { target }
    }
}

impl FsNodeOps for FdInfoDirectory {
    fs_node_impl_dir_readonly!();

    fn create_child_dir_entry_ops(&self) -> Option<Box<dyn DirEntryOps>> {
        Some(Box::new(FdInfoDirEntryOps { target: self.target.clone() }))
    }

    fn create_file_ops(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let task = self.target.get_task()?;
        current_task
            .check_ptrace_access_mode(PTRACE_MODE_READ_FSCREDS, &task)
            .map_err(|_| errno!(EACCES))?;

        Ok(Box::new(FdDirectoryFileOps {
            target: self.target.clone(),
            entry_type: DirectoryEntryType::REG,
        }))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        // Verify that the FD exists at lookup time. We intentionally do not store the
        // `FileHandle` in `FdInfoFile` to avoid pinning the file in memory after the FD is
        // closed, and to reflect live `FD_CLOEXEC` flags and closed/reassigned FDs on read.
        let (task, fd, _file) = resolve_open_fd(&self.target, name)?;
        Ok(entry.node.fs().create_node_and_allocate_node_id(
            FdInfoFile::new_node(self.target.clone(), fd),
            FsNodeInfo::new(mode!(IFREG, 0o444), task.real_creds().euid_as_fscred()),
        ))
    }
}

#[derive(Clone)]
struct FdInfoFile {
    target: TaskContainer,
    fd: FdNumber,
}

impl FdInfoFile {
    fn new_node(target: TaskContainer, fd: FdNumber) -> impl FsNodeOps {
        SimpleFileNode::new(move |current_task: &CurrentTask| {
            let task = target.get_task()?;
            current_task
                .check_ptrace_access_mode(PTRACE_MODE_READ_FSCREDS, &task)
                .map_err(|_| errno!(EACCES))?;
            Ok(DynamicFile::new(Self { target: target.clone(), fd }))
        })
    }
}

impl DynamicFileSource for FdInfoFile {
    fn generate(&self, current_task: &CurrentTask, sink: &mut DynamicFileBuf) -> Result<(), Errno> {
        let task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        // Linux enforces ptrace access for `/proc/<pid>/fdinfo/<fd>` on open rather than
        // re-checking on `read(2)` of an already-open descriptor.
        let (file, fd_flags) = task
            .files()
            .map_err(|_| errno!(ENOENT))?
            .get_allowing_opath_with_flags(self.fd)
            .map_err(|_| errno!(ENOENT))?;
        let pos = file.offset.read();
        let mut flags = file.flags();
        flags.set(OpenFlags::CLOEXEC, fd_flags.contains(FdFlags::CLOEXEC));
        writeln!(sink, "pos:\t{}\nflags:\t0{:o}", pos, flags.bits())?;
        if let Some(extra_fdinfo) = file.extra_fdinfo(current_task) {
            sink.write(extra_fdinfo.as_slice());
        }
        Ok(())
    }
}

const FD_READDIR_BATCH_SIZE: usize = 64;

struct FdDirectoryFileOps {
    target: TaskContainer,
    entry_type: DirectoryEntryType,
}

impl FileOps for FdDirectoryFileOps {
    fileops_impl_directory!();
    fileops_impl_noop_sync!();
    fileops_impl_unbounded_seek!();

    fn readdir(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        // Linux enforces ptrace access for `/proc/<pid>/fdinfo` on open rather than re-checking
        // on `getdents64(2)` of an already-open directory descriptor.
        let task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        emit_dotdot(file, sink)?;

        let Ok(files) = task.files() else {
            return Ok(());
        };
        let mut next_fd = usize::try_from(sink.offset().saturating_sub(2)).unwrap_or(usize::MAX);
        let mut buf = itoa::Buffer::new();
        let mut batch = [FdNumber::from_raw(0); FD_READDIR_BATCH_SIZE];
        loop {
            // Collect a batch of descriptor numbers while `fill_fd_batch` holds its `RcuReadScope`
            // so `sink.add` (which writes to user memory) runs outside the RCU read section.
            let count = files.fill_fd_batch(next_fd, &mut batch);
            if count == 0 {
                break;
            }
            for &fd in &batch[..count] {
                let raw = fd.raw();
                let name = buf.format(raw);
                sink.add(
                    file.fs.allocate_ino(),
                    raw as off_t + 3,
                    self.entry_type,
                    name.as_bytes().into(),
                )?;
            }
            if count < batch.len() {
                break;
            }
            next_fd = batch[count - 1].raw() as usize + 1;
        }
        Ok(())
    }
}

/// Directory that lists the task IDs (tid) in a process. Located at `/proc/<pid>/task/`.
struct TaskListDirectory {
    target: TaskContainer,
}

struct TaskListFile {
    target: TaskContainer,
    inner: Box<dyn FileOps>,
}

impl FileOps for TaskListFile {
    fileops_impl_directory!();
    fileops_impl_noop_sync!();
    fileops_impl_unbounded_seek!();

    fn readdir(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        let _task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        self.inner.readdir(file, current_task, sink)
    }
}

impl TaskListDirectory {
    fn new_node(pid: Pid) -> impl FsNodeOps {
        Self { target: TaskContainer::from_pid(pid) }
    }
}

impl FsNodeOps for TaskListDirectory {
    task_dir_impl_readonly!();

    fn fetch_and_refresh_info<'a>(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        _flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        let target_task = resolve_visible_task(&self.target, current_task, node)?;
        let link_count = match &target_task {
            Some(target_task) => {
                update_task_node_info(node, target_task);
                let tg = target_task.thread_group().read();
                // On Linux, an exited thread-group leader stays a zombie counted in `nr_threads`
                // until the whole group is reaped, whereas `ThreadGroup::remove` drops every
                // exiting thread (including the leader) from `tasks` immediately.
                let tasks_count = tg.tasks_count() + usize::from(!tg.contains_task(tg.leader()));
                BASE_DIR_LINK_COUNT.saturating_add(tasks_count)
            }
            None => BASE_DIR_LINK_COUNT,
        };
        let guard = info.read();
        if guard.link_count == link_count {
            return Ok(guard);
        }
        drop(guard);
        let mut guard = info.write();
        guard.link_count = link_count;
        Ok(LockDepWriteGuard::downgrade(guard))
    }

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        let mut buf = itoa::Buffer::new();
        let inner = VecDirectory::new_file(
            task.thread_group()
                .read()
                .task_ids()
                .map(|tid| VecDirectoryEntry {
                    entry_type: DirectoryEntryType::DIR,
                    name: buf.format(tid).as_bytes().into(),
                    inode: None,
                })
                .collect(),
        );
        Ok(Box::new(TaskListFile { target: self.target.clone(), inner }))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let target_task = self.target.get_task().map_err(|_| errno!(ENOENT))?;
        let tid = std::str::from_utf8(name)
            .map_err(|_| errno!(ENOENT))?
            .parse::<pid_t>()
            .map_err(|_| errno!(ENOENT))?;

        let task = current_task.get_task(tid).map_err(|_| errno!(ENOENT))?;
        // Make sure the tid belongs to this process.
        if task.pid != target_task.thread_group().leader {
            return error!(ENOENT);
        }
        if let Some(proc_fs) = entry.node.fs().downcast_ops::<ProcFs>() {
            if !proc_fs.has_pid_permissions(current_task, &task, HidePid::Invisible) {
                return error!(ENOENT);
            }
        }

        Ok(tid_directory(current_task, &entry.node.fs(), &task))
    }
}

#[derive(Clone)]
struct CgroupFile {
    target: TaskContainer,
}
impl CgroupFile {
    pub fn new_node(target: TaskContainer) -> impl FsNodeOps {
        DynamicFile::new_node(Self { target })
    }
}
impl DynamicFileSource for CgroupFile {
    fn generate(
        &self,
        _current_task: &CurrentTask,
        sink: &mut DynamicFileBuf,
    ) -> Result<(), Errno> {
        let task = self.target.get_task()?;
        let cgroup1 = task.kernel().cgroups.cgroup1.lock();
        for (key, root) in &cgroup1.hierarchies {
            let mut parts: Vec<&str> = key.controllers.iter().map(|c| c.as_str()).collect();
            let name_storage;
            if let Some(name) = &key.name {
                name_storage = format!("name={}", name);
                parts.push(&name_storage);
            }
            let controller_str = parts.join(",");
            let cgroup = root.get_cgroup(&task.pid);
            let path = path_from_root(cgroup)?;
            sink.write(format!("{}:{}:{}\n", root.hierarchy_id, controller_str, path).as_bytes());
        }
        let cgroup = task.kernel().cgroups.cgroup2.get_cgroup(&task.pid);
        let path = path_from_root(cgroup)?;
        sink.write(format!("0::{}\n", path).as_bytes());
        Ok(())
    }
}

fn fill_buf_from_mm_range(
    mm: &MemoryManager,
    range: impl FnOnce(&MemoryManagerState) -> (UserAddress, UserAddress),
    sink: &mut DynamicFileBuf,
) -> Result<(), Errno> {
    let range = {
        let mm_state = mm.state.read();
        (!mm.is_torn_down()).then(|| range(&mm_state))
    };
    let Some((range_start, range_end)) = range else {
        return Ok(());
    };
    let len = range_end.ptr().saturating_sub(range_start.ptr());
    if len == 0 {
        return Ok(());
    }
    // NB: If this is exercised in a hot-path, we can plumb the reading task
    // (`CurrentTask`) here to perform a copy without going through the VMO when
    // unified aspaces is enabled.
    let buf = match mm.read_memory_partial_to_vec(range_start, len) {
        Ok(buf) => buf,
        // A target may unmap its stack/env page or begin tearing down its address space
        // concurrently. Treat unmapped ranges as EOF rather than surfacing `EFAULT`.
        Err(e) if e == errno!(EFAULT) => return Ok(()),
        Err(e) => return Err(e),
    };
    sink.write(&buf[..]);
    Ok(())
}

/// `CmdlineFile` implements `proc/<pid>/cmdline` file.
#[derive(Clone)]
pub struct CmdlineFile {
    target: TaskContainer,
}
impl CmdlineFile {
    pub fn new_node(target: TaskContainer) -> impl FsNodeOps {
        DynamicFile::new_node(Self { target })
    }
}
impl DynamicFileSource for CmdlineFile {
    fn generate(
        &self,
        _current_task: &CurrentTask,
        sink: &mut DynamicFileBuf,
    ) -> Result<(), Errno> {
        // Opened cmdline file should still be functional once the task is a zombie.
        let Ok(task) = self.target.get_task() else {
            return Ok(());
        };
        // /proc/<pid>/cmdline is empty for kthreads.
        let mm = task.mm().ok();
        let result = if let Some(mm) = &mm {
            fill_buf_from_mm_range(mm, |mm_state| (mm_state.argv_start, mm_state.argv_end), sink)
        } else {
            Ok(())
        };
        register_delayed_call(move |_| {
            drop(mm);
            drop(task);
        });
        result
    }
}

struct PtraceCheckedNode<F> {
    target: TaskContainer,
    mode: PtraceAccessMode,
    create_ops: F,
}

impl PtraceCheckedNode<()> {
    pub fn new_node<F, O>(
        target: TaskContainer,
        mode: PtraceAccessMode,
        create_ops: F,
    ) -> impl FsNodeOps
    where
        F: Fn(Weak<MemoryManager>) -> O + Send + Sync + 'static,
        O: FileOps,
    {
        Self::new_node_with_current_task(target, mode, move |_current_task, mm| create_ops(mm))
    }

    pub fn new_node_with_current_task<F, O>(
        target: TaskContainer,
        mode: PtraceAccessMode,
        create_ops: F,
    ) -> impl FsNodeOps
    where
        F: Fn(&CurrentTask, Weak<MemoryManager>) -> O + Send + Sync + 'static,
        O: FileOps,
    {
        PtraceCheckedNode { target, mode, create_ops }
    }
}

impl<F, O> FsNodeOps for PtraceCheckedNode<F>
where
    F: Fn(&CurrentTask, Weak<MemoryManager>) -> O + Send + Sync + 'static,
    O: FileOps,
{
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let task = self.target.get_task()?;
        let mm = current_task.mm_access(self.mode, &task)?;
        let weak_mm = mm.as_ref().map(Arc::downgrade).unwrap_or_default();
        if let Some(mm) = mm {
            register_delayed_call(move |_| drop(mm));
        }
        Ok(Box::new((self.create_ops)(current_task, weak_mm)))
    }

    fn truncate(
        &self,
        _guard: &AppendLockWriteGuard<'_>,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _file: Option<&FileObject>,
        _length: u64,
    ) -> Result<(), Errno> {
        // O_TRUNC / truncate succeeds on writable procfs entries like /proc/<pid>/mem as a no-op.
        Ok(())
    }

    fn update_attributes(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _info: &FsNodeInfo,
        has: FsNodeAttrFlags,
        _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        if has.contains(FsNodeAttrFlags::MODE) {
            return error!(EPERM);
        }
        Ok(())
    }
}

/// Implements `/proc/<pid>/environ` and `/proc/<pid>/auxv`, pinning `Weak<MemoryManager>` at
/// `open` time and reading `[start, end)` selected from `MemoryManagerState`.
#[derive(Clone)]
struct MmRangeFile {
    mm: Weak<MemoryManager>,
    range: fn(&MemoryManagerState) -> (UserAddress, UserAddress),
}

impl MmRangeFile {
    fn new_node(
        target: TaskContainer,
        range: fn(&MemoryManagerState) -> (UserAddress, UserAddress),
    ) -> impl FsNodeOps {
        PtraceCheckedNode::new_node(target, PTRACE_MODE_READ_FSCREDS, move |mm| {
            DynamicFile::new(Self { mm, range })
        })
    }
}

impl DynamicFileSource for MmRangeFile {
    fn generate(
        &self,
        _current_task: &CurrentTask,
        sink: &mut DynamicFileBuf,
    ) -> Result<(), Errno> {
        // Empty for kthreads, after execve() (including while `ExecOldMappings` retains the
        // torn-down `old_mm`), and once all tasks sharing this `mm` have exited.
        let Some(mm) = MemoryManager::upgrade_live(&self.mm) else {
            return Ok(());
        };
        let result = fill_buf_from_mm_range(&mm, self.range, sink);
        register_delayed_call(move |_| drop(mm));
        result
    }
}

// Maximum bytes copied on writes to `/proc/<pid>/comm`, matching Linux's `TASK_COMM_LEN - 1`.
const MAX_COMM_WRITE_BYTES: usize = 15;

/// `CommFile` implements `proc/<pid>/comm` file.
#[derive(Clone)]
pub struct CommFile {
    target: TaskContainer,
}
impl CommFile {
    pub fn new_node(target: TaskContainer) -> impl FsNodeOps {
        DynamicFile::new_node(Self { target })
    }
}

impl DynamicFileSource for CommFile {
    fn generate(
        &self,
        _current_task: &CurrentTask,
        sink: &mut DynamicFileBuf,
    ) -> Result<(), Errno> {
        let task = self.target.get_task()?;
        sink.write(task.persistent_info.command_guard().comm_name());
        sink.write(b"\n");
        Ok(())
    }

    fn write(
        &self,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        // Copy at most `MAX_COMM_WRITE_BYTES` bytes before looking up the target task so
        // unreadable buffers return `EFAULT` rather than `ESRCH` or `EINVAL` and trailing guard
        // pages are never touched, then drain the remainder only after validation succeeds and
        // report the full `count` (matching Linux). On `count == 0`, `read_to_vec_limited` reads
        // 0 bytes without touching user memory and clears the task command name.
        let count = data.available();
        let bytes = data.read_to_vec_limited(MAX_COMM_WRITE_BYTES)?;
        let task = self.target.get_task()?;
        if !Arc::ptr_eq(&task.thread_group(), &current_task.thread_group()) {
            return error!(EINVAL);
        }
        data.drain();
        task.set_command_name(task.command_from_comm(&bytes));
        Ok(count)
    }
}

/// `IoFile` implements `proc/<pid>/io` file.
#[derive(Clone)]
pub struct IoFile {}
impl IoFile {
    pub fn new_node() -> impl FsNodeOps {
        DynamicFile::new_node(Self {})
    }
}
impl DynamicFileSource for IoFile {
    fn generate(
        &self,
        _current_task: &CurrentTask,
        sink: &mut DynamicFileBuf,
    ) -> Result<(), Errno> {
        track_stub!(TODO("https://fxbug.dev/322874250"), "/proc/pid/io");
        sink.write(b"rchar: 0\n");
        sink.write(b"wchar: 0\n");
        sink.write(b"syscr: 0\n");
        sink.write(b"syscw: 0\n");
        sink.write(b"read_bytes: 0\n");
        sink.write(b"write_bytes: 0\n");
        sink.write(b"cancelled_write_bytes: 0\n");
        Ok(())
    }
}

/// `LimitsFile` implements `proc/<pid>/limits` file.
#[derive(Clone)]
pub struct LimitsFile {
    target: TaskContainer,
}
impl LimitsFile {
    pub fn new_node(target: TaskContainer) -> impl FsNodeOps {
        DynamicFile::new_node(Self { target })
    }
}
impl DynamicFileSource for LimitsFile {
    fn generate(
        &self,
        _current_task: &CurrentTask,
        sink: &mut DynamicFileBuf,
    ) -> Result<(), Errno> {
        let task = self.target.get_task()?;
        let limits = task.thread_group().limits.lock();

        let write_limit = |sink: &mut DynamicFileBuf, value| {
            if value == RLIM_INFINITY as u64 {
                sink.write(format!("{:<20}", "unlimited").as_bytes());
            } else {
                sink.write(format!("{:<20}", value).as_bytes());
            }
        };
        sink.write(
            format!("{:<25}{:<20}{:<20}{:<10}\n", "Limit", "Soft Limit", "Hard Limit", "Units")
                .as_bytes(),
        );
        for resource in Resource::ALL {
            let desc = resource.desc();
            let limit = limits.get(resource);
            sink.write(format!("{:<25}", desc.name).as_bytes());
            write_limit(sink, limit.rlim_cur);
            write_limit(sink, limit.rlim_max);
            if !desc.unit.is_empty() {
                sink.write(format!("{:<10}", desc.unit).as_bytes());
            }
            sink.write(b"\n");
        }
        Ok(())
    }
}

/// `MemFile` implements `proc/<pid>/mem` file.
pub struct MemFile {
    mm: Weak<MemoryManager>,

    // TODO(https://fxbug.dev/592561999): Tear-down MemoryManager internals on process exit, to
    // avoid extension of the MM lifetime prolonging access to memory via "/proc/pid/mem", etc
    // beyond that of the actual process/address-space.
    target: TaskContainer,
}

impl MemFile {
    pub fn new_node(target: TaskContainer) -> impl FsNodeOps {
        let target_for_file = target.clone();
        PtraceCheckedNode::new_node(target, PTRACE_MODE_ATTACH_FSCREDS, move |mm| Self {
            mm,
            target: target_for_file.clone(),
        })
    }
}

impl FileOps for MemFile {
    fileops_impl_noop_sync!();

    fn is_seekable(&self) -> bool {
        true
    }

    fn seek(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        current_offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno> {
        default_seek(current_offset, target, || error!(EINVAL))
    }

    fn read(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let Ok(_task) = self.target.get_task() else {
            return Ok(0);
        };
        let Some(mm) = MemoryManager::upgrade_live(&self.mm) else {
            return Ok(0);
        };
        let mut addr = UserAddress::from(offset as u64);
        data.write_each(&mut |bytes| {
            let read_result = if current_task.has_same_address_space(Some(&mm)) {
                current_task.read_memory_partial(addr, bytes)
            } else {
                mm.syscall_read_memory_partial(addr, bytes)
            };
            let read_bytes = match read_result {
                Ok(read_bytes) => read_bytes,
                Err(_) if mm.is_torn_down() => return Ok(0),
                Err(_) => return error!(EIO),
            };
            let actual = read_bytes.len();
            addr = (addr + actual)?;
            Ok(actual)
        })
    }

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let Ok(_task) = self.target.get_task() else {
            return Ok(0);
        };
        let Some(mm) = MemoryManager::upgrade_live(&self.mm) else {
            return Ok(0);
        };
        let addr = UserAddress::from(offset as u64);
        let mut written = 0;
        let result = data.peek_each(&mut |bytes| {
            let write_result = if current_task.has_same_address_space(Some(&mm)) {
                current_task.write_memory_partial((addr + written)?, bytes)
            } else {
                mm.syscall_write_memory_partial((addr + written)?, bytes)
            };
            let actual = match write_result {
                Ok(actual) => actual,
                Err(_) if mm.is_torn_down() => return Ok(0),
                Err(_) => return error!(EIO),
            };
            written += actual;
            Ok(actual)
        });
        data.advance(written)?;
        result
    }
}

const STUBBED_MEM_BYTES: usize = 4096;

/// Which per-process memory statistics a reader of `/proc/<pid>/status` gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemoryStatsReader {
    /// Any other reader: stats from `MemoryManager::get_stats`.
    Default,
    /// Perfetto's `traced_probes`, which polls `/proc/<pid>/status` for every process.
    Poller,
    /// Perfetto's `traced` and `lmkd`, which still get a 1 page stub (see `stub_memory_stats`).
    Stubbed,
}

// Workaround for https://fxbug.dev/525059309: Zircon VMAR walks (`ZX_INFO_VMAR_MAPS`) are slow
// (~10 ms per process on a phone) and caused Perfetto's `traced` / `traced_probes` watchdog
// timeouts and `lmkd` `cmd_procs_prio` VMAR lock contention when sweeping thread status files.
// Reads match the thread-level `comm` name (where `traced_probes` runs `ProcessStatsDataSource`).
// `traced` and `lmkd` still get a 1 page stub; `traced_probes` gets real stats in `StatusFile`
// with a bounded walk rate (see `poller_memory_stats`). `StatFile` and `StatmFile` stay walk-free
// (`StatmFile` stays stubbed for `traced_probes` too so its Watchdog's 30 s `/proc/self/statm`
// check neither walks idly nor miscounts file-backed pages as anon RSS).
fn memory_stats_reader(current_task: &CurrentTask) -> MemoryStatsReader {
    let comm = current_task.persistent_info.command_guard();
    match comm.comm_name() {
        b"traced_probes" => MemoryStatsReader::Poller,
        b"traced" | b"lmkd" => MemoryStatsReader::Stubbed,
        _ => MemoryStatsReader::Default,
    }
}

fn should_skip_memory_stats(current_task: &CurrentTask) -> bool {
    memory_stats_reader(current_task) != MemoryStatsReader::Default
}

fn stub_memory_stats() -> MemoryStats {
    MemoryStats {
        vm_size: STUBBED_MEM_BYTES,
        vm_rss: STUBBED_MEM_BYTES,
        vm_rss_hwm: STUBBED_MEM_BYTES,
        rss_anonymous: STUBBED_MEM_BYTES,
        rss_file: 0,
        rss_shared: 0,
        vm_data: 0,
        vm_stack: STUBBED_MEM_BYTES,
        vm_exe: STUBBED_MEM_BYTES,
        vm_swap: 0,
        vm_lck: 0,
        rss_locked: 0,
    }
}

/// Per-kernel rate limit state for VMAR walks: at most one walk per `interval`, with bursts of
/// up to `burst` walks after an idle period.
#[derive(Debug)]
struct WalkBudgetCore {
    /// The theoretical arrival time, in nanoseconds, of the next walk.
    next_ns: i128,
    interval: zx::MonotonicDuration,
    burst: i64,
}

impl WalkBudgetCore {
    fn new(interval: zx::MonotonicDuration, burst: i64) -> Self {
        Self { next_ns: i128::MIN, interval, burst }
    }

    fn try_acquire(&mut self, now: zx::MonotonicInstant) -> bool {
        self.try_acquire_with_reserve(now, 0)
    }

    /// Like [`Self::try_acquire`], but leaves at least `reserve` burst permits unconsumed so
    /// periodic cache refreshes cannot starve uncached processes.
    fn try_acquire_with_reserve(&mut self, now: zx::MonotonicInstant, reserve: i64) -> bool {
        let effective_burst = self.burst.saturating_sub(reserve.max(0));
        if effective_burst <= 0 {
            return false;
        }
        // Generic cell rate algorithm in `i128` so extreme timestamps (`INFINITE` / `INFINITE_PAST`)
        // still advance `next_ns` without saturating and strictly enforce `burst`.
        let now_ns = i128::from(now.into_nanos());
        let interval_ns = i128::from(self.interval.into_nanos());
        let tolerance_ns =
            i128::from(effective_burst.saturating_sub(1)).saturating_mul(interval_ns);
        let arrival = self.next_ns.max(now_ns);
        if arrival.saturating_sub(now_ns) > tolerance_ns {
            return false;
        }
        self.next_ns = arrival.saturating_add(interval_ns);
        true
    }
}

const POLLER_WALK_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(100);
const POLLER_WALK_BURST: i64 = 20;
const POLLER_UNCACHED_RESERVE: i64 = 5;

#[derive(Debug)]
struct PollerWalkBudget {
    budget: LockDepMutex<WalkBudgetCore, PollerWalkBudgetLock>,
    refresh_reserve: i64,
    #[cfg(test)]
    use_fake_clock: AtomicBool,
    #[cfg(test)]
    fake_now_ns: AtomicI64,
}

impl PollerWalkBudget {
    fn new(interval: zx::MonotonicDuration, burst: i64, refresh_reserve: i64) -> Self {
        Self {
            budget: LockDepMutex::new(WalkBudgetCore::new(interval, burst)),
            refresh_reserve,
            #[cfg(test)]
            use_fake_clock: AtomicBool::new(false),
            #[cfg(test)]
            fake_now_ns: AtomicI64::new(0),
        }
    }

    fn now(&self) -> zx::MonotonicInstant {
        #[cfg(test)]
        if self.use_fake_clock.load(Ordering::Acquire) {
            return zx::MonotonicInstant::from_nanos(self.fake_now_ns.load(Ordering::Relaxed));
        }
        zx::MonotonicInstant::get()
    }

    #[cfg(test)]
    fn set_fake_clock(&self, fake_now: Option<zx::MonotonicInstant>) {
        match fake_now {
            Some(ts) => {
                self.fake_now_ns.store(ts.into_nanos(), Ordering::Relaxed);
                self.use_fake_clock.store(true, Ordering::Release);
            }
            None => {
                self.use_fake_clock.store(false, Ordering::Release);
            }
        }
    }

    fn try_acquire_uncached(&self, now: zx::MonotonicInstant) -> bool {
        self.budget.lock().try_acquire(now)
    }

    fn try_acquire_refresh(&self, now: zx::MonotonicInstant) -> bool {
        let reserve = self.refresh_reserve;
        self.budget.lock().try_acquire_with_reserve(now, reserve)
    }
}

impl Default for PollerWalkBudget {
    fn default() -> Self {
        // At most 10 walks per second (~100 ms of CPU per second at ~10 ms per walk) for pollers,
        // reserving `POLLER_UNCACHED_RESERVE` burst permits for never-cached processes so expired
        // cache refreshes cannot starve new processes.
        Self::new(POLLER_WALK_INTERVAL, POLLER_WALK_BURST, POLLER_UNCACHED_RESERVE)
    }
}

/// How old cached stats may be before a poller read tries to refresh them.
const POLLER_MAX_AGE: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(30);

/// Clamps cached `MemoryStats` to current O(1) VMAR bounds (`total_usage`, `stack_usage`,
/// `locked_usage`) when the walk budget is exhausted, preserving
/// `rss_anonymous + rss_file + rss_shared <= vm_rss`, `vm_rss + vm_swap <= vm_size`,
/// `vm_lck == locked_usage`, and `rss_locked <= vm_rss.min(vm_lck)`.
fn clamp_cached_stats(
    mut stats: MemoryStats,
    total_usage: usize,
    stack_usage: usize,
    locked_usage: usize,
) -> MemoryStats {
    stats.vm_size = total_usage;
    stats.vm_stack = stack_usage;
    stats.vm_lck = locked_usage;
    // Keep peak RSS (`vm_rss_hwm`) unclamped: Linux `VmHWM` tracks historical peak RSS and can
    // exceed current `VmSize` after `munmap`.
    stats.vm_rss = stats.vm_rss.min(total_usage);
    stats.rss_anonymous = stats.rss_anonymous.min(stats.vm_rss);
    stats.rss_file = stats.rss_file.min(stats.vm_rss.saturating_sub(stats.rss_anonymous));
    stats.rss_shared = stats
        .rss_shared
        .min(stats.vm_rss.saturating_sub(stats.rss_anonymous).saturating_sub(stats.rss_file));
    stats.rss_locked = stats.rss_locked.min(stats.vm_rss).min(locked_usage);
    stats.vm_data = stats.vm_data.min(total_usage);
    stats.vm_exe = stats.vm_exe.min(total_usage);
    stats.vm_swap = stats.vm_swap.min(total_usage.saturating_sub(stats.vm_rss));
    stats
}

/// Returns walk-free `MemoryStats` when a process has no cached walk yet and the walk budget is
/// exhausted: exact `vm_size`/`vm_stack`/`vm_lck` and a 1-page RSS fallback (matching
/// `MemoryManager::get_stat_vsize_and_rss`), waiting for a later poll cycle to acquire budget.
fn uncached_fallback_stats(
    total_usage: usize,
    stack_usage: usize,
    locked_usage: usize,
) -> MemoryStats {
    let fallback_rss = (*PAGE_SIZE as usize).min(total_usage);
    MemoryStats {
        vm_size: total_usage,
        vm_rss: fallback_rss,
        vm_rss_hwm: fallback_rss,
        rss_anonymous: fallback_rss,
        vm_stack: stack_usage,
        vm_lck: locked_usage,
        ..Default::default()
    }
}

fn poller_memory_stats_impl(
    current_task: &CurrentTask,
    mm: &MemoryManager,
    budget: &PollerWalkBudget,
    fixed_now: Option<zx::MonotonicInstant>,
) -> MemoryStats {
    let mm_state = mm.state.read();
    let total_usage = mm_state.total_usage();
    let stack_usage = mm_state.stack_usage();
    let locked_usage = mm_state.locked_usage();
    // Sample `budget.now()` while holding `mm.cached_stats.lock()` so a poller waiting behind a
    // writer or racing with `get_stats` does not observe a freshly cached `timestamp > now`.
    let (cached, now) = {
        let guard = mm.cached_stats.lock();
        (*guard, fixed_now.unwrap_or_else(|| budget.now()))
    };
    if let Some((timestamp, stats)) = cached {
        // Refresh cached entries once they reach `POLLER_MAX_AGE` (or were invalidated) or after
        // an `munmap`/`munlock` shrunk bounds below cached RSS, only within the refresh budget.
        let fresh = timestamp != zx::MonotonicInstant::INFINITE_PAST
            && now >= timestamp
            && now - timestamp < POLLER_MAX_AGE
            && stats.vm_rss <= total_usage
            && stats.rss_locked <= locked_usage;
        if fresh || !budget.try_acquire_refresh(now) {
            return clamp_cached_stats(stats, total_usage, stack_usage, locked_usage);
        }
    } else if !budget.try_acquire_uncached(now) {
        return uncached_fallback_stats(total_usage, stack_usage, locked_usage);
    }
    mm.get_stats_locked_at(current_task, mm_state, StatsCacheMode::AllowStaleForOthers, now)
}

#[cfg(test)]
fn poller_memory_stats_at(
    current_task: &CurrentTask,
    mm: &MemoryManager,
    budget: &PollerWalkBudget,
    now: zx::MonotonicInstant,
) -> MemoryStats {
    poller_memory_stats_impl(current_task, mm, budget, Some(now))
}

/// Memory stats for periodic pollers (`traced_probes`).
fn poller_memory_stats(current_task: &CurrentTask, mm: &MemoryManager) -> MemoryStats {
    let budget = current_task.kernel().expando.get::<PollerWalkBudget>();
    poller_memory_stats_impl(current_task, mm, &budget, None)
}

/// Returns the memory stats of `mm` as seen by `/proc/<pid>/status` for `current_task`.
fn status_memory_stats_for(current_task: &CurrentTask, mm: &MemoryManager) -> MemoryStats {
    match memory_stats_reader(current_task) {
        MemoryStatsReader::Default => {
            mm.get_stats(current_task, StatsCacheMode::AllowStaleForOthers)
        }
        MemoryStatsReader::Poller => poller_memory_stats(current_task, mm),
        MemoryStatsReader::Stubbed => stub_memory_stats(),
    }
}

#[derive(Clone)]
pub struct StatFile {
    target: TaskContainer,
}

impl StatFile {
    pub fn new_node(target: TaskContainer) -> impl FsNodeOps {
        DynamicFile::new_node(Self { target })
    }
}
impl DynamicFileSource for StatFile {
    fn generate(&self, current_task: &CurrentTask, sink: &mut DynamicFileBuf) -> Result<(), Errno> {
        let task = self.target.get_task()?;

        // All fields and their types as specified in the man page.
        // Unimplemented fields are set to 0 here.
        let pid: pid_t; // 1
        let comm: TaskCommand;
        let state: char;
        let ppid: pid_t;
        let pgrp: pid_t; // 5
        let session: pid_t;
        let tty_nr: i32;
        let tpgid: i32 = 0;
        let flags: u32 = 0;
        let minflt: u64 = 0; // 10
        let cminflt: u64 = 0;
        let majflt: u64 = 0;
        let cmajflt: u64 = 0;
        let utime: i64;
        let stime: i64; // 15
        let cutime: i64;
        let cstime: i64;
        let mut priority: i64;
        let nice: i64;
        let num_threads: i64; // 20
        let itrealvalue: i64 = 0;
        let mut starttime: u64 = 0;
        let mut vsize: usize = 0;
        let mut rss: usize = 0;
        let mut rsslim: u64 = 0; // 25
        let mut startcode: u64 = 0;
        let mut endcode: u64 = 0;
        let mut startstack: usize = 0;
        let kstkesp: u64 = 0;
        let kstkeip: u64 = 0; // 30
        let signal: u64 = 0;
        let blocked: u64 = 0;
        let siginore: u64 = 0;
        let sigcatch: u64 = 0;
        let wchan: u64 = 0; // 35
        let nswap: u64 = 0;
        let cnswap: u64 = 0;
        let exit_signal: i32 = 0;
        let processor: i32 = 0;
        let rt_priority: u32 = 0; // 40
        let policy: u32 = 0;
        let delayacct_blkio_ticks: u64 = 0;
        let guest_time: u64 = 0;
        let cguest_time: i64 = 0;
        let start_data: u64 = 0; // 45
        let end_data: u64 = 0;
        let start_brk: u64 = 0;
        let mut arg_start: usize = 0;
        let mut arg_end: usize = 0;
        let mut env_start: usize = 0; // 50
        let mut env_end: usize = 0;
        let exit_code: i32 = 0;

        pid = self.target.tid.id;
        comm = task.command();
        state = task.state_code().code_char();
        {
            let scheduler_state = task.scheduler_state.lock();
            priority = scheduler_state.task_priority();
            nice = scheduler_state.normal_priority().as_nice() as i64;
        }
        if let Some(boost) =
            task.kernel().shared_futexes.get_rt_mutex_priority_boost(task.get_tid() as u32)
        {
            priority = std::cmp::min(priority, boost);
        }

        {
            let thread_group = task.thread_group();
            let tg_state = thread_group.read();
            ppid = tg_state.get_ppid();
            pgrp = thread_group.pgid().id;
            session = tg_state.session.id;

            // TTY device ID.
            tty_nr = tg_state.controlling_terminal_device().map(|d| d.bits()).unwrap_or(0) as i32;

            cutime = duration_to_scheduler_clock(tg_state.children_time_stats.user_time);
            cstime = duration_to_scheduler_clock(tg_state.children_time_stats.system_time);

            num_threads = std::cmp::max(1, tg_state.tasks_count()) as i64;
        }

        let time_stats = match self.target.scope {
            TaskEntryScope::Task => task.time_stats(),
            TaskEntryScope::ThreadGroup => task.thread_group().time_stats(),
        };
        utime = duration_to_scheduler_clock(time_stats.user_time);
        stime = duration_to_scheduler_clock(time_stats.system_time);

        if !task.thread_group().process.is_invalid() {
            starttime = duration_to_scheduler_clock(
                task.thread_group().start_time - zx::MonotonicInstant::ZERO,
            ) as u64;
        }

        // The man page describes that pointer/address fields have "... values displayed as 0" if
        // the caller does not have ptrace read access to the target. In practice `startcode` and
        // `endcode` appear to be displayed as 1. Take a single exec snapshot so both branches
        // borrow the same `MemoryManager` (deferring any final teardown via `TaskExecSnapshot`'s
        // `Drop` instead of tearing down mappings under `DynamicFileStateLock`) and gated fields
        // cannot come from a post-exec image the check did not cover.
        let snapshot = task.exec_snapshot();
        let allowed = current_task
            .check_ptrace_access_snapshot(PTRACE_MODE_READ_FSCREDS | PTRACE_MODE_NOAUDIT, &snapshot)
            .is_ok();
        if !allowed {
            startcode = 1;
            endcode = 1;
        }
        if let Ok(mm) = snapshot.mm() {
            let page_size = *PAGE_SIZE as usize;
            {
                let mm_state = mm.state.read();
                if allowed {
                    startstack = mm_state.stack_start.ptr();
                    arg_start = mm_state.argv_start.ptr();
                    arg_end = mm_state.argv_end.ptr();
                    env_start = mm_state.environ_start.ptr();
                    env_end = mm_state.environ_end.ptr();
                }
                let (vm_size, vm_rss) = if should_skip_memory_stats(current_task) {
                    // No walk: exact `vsize` and the cached `vm_rss`, which for `traced_probes` is
                    // kept fresh by its `/proc/<pid>/status` reads (see `poller_memory_stats`).
                    mm.get_stat_vsize_and_rss(&mm_state)
                } else {
                    // Releases `mm_state` before walking the Zircon mappings.
                    let mem_stats = mm.get_stats_locked(
                        current_task,
                        mm_state,
                        StatsCacheMode::AllowStaleForOthers,
                    );
                    (mem_stats.vm_size, mem_stats.vm_rss)
                };
                vsize = vm_size;
                rss = vm_rss / page_size;
            }
            rsslim = task.thread_group().limits.lock().get(Resource::RSS).rlim_max;
        }

        sink.reserve(512);
        write!(sink, "{pid} (")?;
        sink.write(comm.comm_name());
        writeln!(
            sink,
            ") {state} {ppid} {pgrp} {session} {tty_nr} {tpgid} {flags} {minflt} {cminflt} {majflt} {cmajflt} {utime} {stime} {cutime} {cstime} {priority} {nice} {num_threads} {itrealvalue} {starttime} {vsize} {rss} {rsslim} {startcode} {endcode} {startstack} {kstkesp} {kstkeip} {signal} {blocked} {siginore} {sigcatch} {wchan} {nswap} {cnswap} {exit_signal} {processor} {rt_priority} {policy} {delayacct_blkio_ticks} {guest_time} {cguest_time} {start_data} {end_data} {start_brk} {arg_start} {arg_end} {env_start} {env_end} {exit_code}"
        )?;

        Ok(())
    }
}

#[derive(Clone)]
pub struct StatmFile {
    target: TaskContainer,
}
impl StatmFile {
    pub fn new_node(target: TaskContainer) -> impl FsNodeOps {
        DynamicFile::new_node(Self { target })
    }
}
impl DynamicFileSource for StatmFile {
    fn generate(&self, current_task: &CurrentTask, sink: &mut DynamicFileBuf) -> Result<(), Errno> {
        // /proc/<pid>/statm reports zeroes for kthreads.
        let task = self.target.get_task()?;
        let mem_stats = match task.mm() {
            // TODO(https://fxbug.dev/525059309): Bypassed for `traced`, `traced_probes`, and `lmkd`.
            // `traced_probes` Watchdog reads `/proc/self/statm` every 30 s, and `shared` omits
            // file RSS in Starnix, so keeping `statm` stubbed avoids spurious watchdog aborts and
            // idle walks.
            Ok(_) if should_skip_memory_stats(current_task) => stub_memory_stats(),
            Ok(mm) => mm.get_stats(current_task, StatsCacheMode::BypassForSelf),
            Err(_) => Default::default(),
        };
        let page_size = *PAGE_SIZE as usize;

        // 5th and 7th fields are deprecated and should be set to 0.
        writeln!(
            sink,
            "{} {} {} {} 0 {} 0",
            mem_stats.vm_size / page_size,
            mem_stats.vm_rss / page_size,
            mem_stats.rss_shared / page_size,
            mem_stats.vm_exe / page_size,
            (mem_stats.vm_data + mem_stats.vm_stack) / page_size
        )?;
        Ok(())
    }
}

/// Writes `comm` to `sink`, escaping newlines as `\n` and backslashes as `\\` while leaving all
/// other bytes verbatim (including tabs and non-UTF-8 bytes), matching Linux's `/proc/<pid>/status`
/// `Name:` field output.
fn write_escaped_comm(sink: &mut DynamicFileBuf, comm: &[u8]) {
    if !comm.iter().any(|b| matches!(*b, b'\n' | b'\\')) {
        sink.write(comm);
        return;
    }
    sink.write_iter(
        comm.iter()
            .flat_map(|b| match *b {
                b'\n' => &b"\\n"[..],
                b'\\' => &b"\\\\"[..],
                _ => std::slice::from_ref(b),
            })
            .copied(),
    );
}

#[derive(Clone)]
pub struct StatusFile {
    target: TaskContainer,
}
impl StatusFile {
    pub fn new_node(target: TaskContainer) -> impl FsNodeOps {
        DynamicFile::new_node(Self { target })
    }
}
impl DynamicFileSource for StatusFile {
    fn generate(&self, current_task: &CurrentTask, sink: &mut DynamicFileBuf) -> Result<(), Errno> {
        let start_monotonic = zx::MonotonicInstant::get();
        let start_boot = zx::BootInstant::get();
        let task = self.target.get_task()?;
        let snapshot = task.exec_snapshot();

        // Typical `/proc/<pid>/status` output fits in 1024 bytes; grow the buffer once.
        sink.reserve(1024);

        sink.write(b"Name:\t");
        write_escaped_comm(sink, task.persistent_info.command_guard().comm_name());
        sink.write(b"\n");

        if let Ok(fs) = task.fs() {
            writeln!(sink, "Umask:\t0{:03o}", fs.umask().bits())?;
        }

        // Snapshot everything needed from the task state up front so `task.read()` is acquired
        // only once and nothing is formatted while holding it.
        let (sigblk, sigpnd, no_new_privs, state_code, tracer_task) = {
            let task_state = task.read();
            (
                task_state.signal_mask().0,
                task_state.task_specific_pending_signals().0,
                task_state.no_new_privs() as u8,
                task_state.unrefined_state_code(),
                task_state.ptrace.as_ref().and_then(|p| p.core_state.task.upgrade()),
            )
        };
        // The tracer's `Arc<Task>` is dropped here, outside of the task lock. A tracer task can
        // exit before it detaches this task, and is then no longer reported.
        let tracer_pid =
            tracer_task.filter(|tracer| tracer.is_running()).map_or(0, |tracer| tracer.get_tid());
        let state_code = task.refine_state_code(state_code);

        let thread_group = task.thread_group();
        let shdpnd = thread_group.pending_signals.lock().pending().0;
        let (sigign, sigcgt) = thread_group.signal_actions().ignored_and_caught();
        let (ppid, threads) = {
            let tg_state = thread_group.read();
            (tg_state.get_ppid(), tg_state.tasks_count())
        };

        writeln!(sink, "SigBlk:\t{:016x}", sigblk)?;
        writeln!(sink, "SigPnd:\t{:016x}", sigpnd)?;
        writeln!(sink, "ShdPnd:\t{:016x}", shdpnd)?;
        writeln!(sink, "SigIgn:\t{:016x}", sigign.0)?;
        writeln!(sink, "SigCgt:\t{:016x}", sigcgt.0)?;
        writeln!(sink, "NoNewPrivs:\t{}", no_new_privs)?;

        {
            // Since version 3.8 all nonexistent capabilities are reported as not-enabled.
            let creds = snapshot.creds();
            writeln!(sink, "CapInh:\t{:016x}", creds.cap_inheritable)?;
            writeln!(sink, "CapPrm:\t{:016x}", creds.cap_permitted)?;
            writeln!(sink, "CapEff:\t{:016x}", creds.cap_effective)?;
            writeln!(sink, "CapBnd:\t{:016x}", creds.cap_bounding)?;
            writeln!(sink, "CapAmb:\t{:016x}", creds.cap_ambient)?;

            writeln!(sink, "State:\t{} ({})", state_code.code_char(), state_code.name())?;
            writeln!(sink, "Tgid:\t{}", task.pid)?;
            writeln!(sink, "Pid:\t{}", self.target.tid)?;
            writeln!(sink, "PPid:\t{}", ppid)?;
            writeln!(sink, "TracerPid:\t{}", tracer_pid)?;

            writeln!(
                sink,
                "Uid:\t{}\t{}\t{}\t{}",
                creds.uid, creds.euid, creds.saved_uid, creds.fsuid
            )?;
            writeln!(
                sink,
                "Gid:\t{}\t{}\t{}\t{}",
                creds.gid, creds.egid, creds.saved_gid, creds.fsgid
            )?;

            // Stream supplementary groups directly into the sink to avoid intermediate `String`s.
            sink.write(b"Groups:\t");
            let mut itoa_buf = itoa::Buffer::new();
            for (i, &gid) in creds.groups.iter().enumerate() {
                if i > 0 {
                    sink.write(b" ");
                }
                sink.write(itoa_buf.format(gid).as_bytes());
            }
            sink.write(b"\n");
        }

        if let Ok(mm) = snapshot.mm() {
            let mem_stats = status_memory_stats_for(current_task, &mm);
            writeln!(sink, "VmSize:\t{} kB", mem_stats.vm_size / 1024)?;
            writeln!(sink, "VmLck:\t{} kB", mem_stats.vm_lck / 1024)?;
            writeln!(sink, "VmRSS:\t{} kB", mem_stats.vm_rss / 1024)?;
            writeln!(sink, "RssAnon:\t{} kB", mem_stats.rss_anonymous / 1024)?;
            writeln!(sink, "RssFile:\t{} kB", mem_stats.rss_file / 1024)?;
            writeln!(sink, "RssShmem:\t{} kB", mem_stats.rss_shared / 1024)?;
            writeln!(sink, "VmData:\t{} kB", mem_stats.vm_data / 1024)?;
            writeln!(sink, "VmStk:\t{} kB", mem_stats.vm_stack / 1024)?;
            writeln!(sink, "VmExe:\t{} kB", mem_stats.vm_exe / 1024)?;
            writeln!(sink, "VmSwap:\t{} kB", mem_stats.vm_swap / 1024)?;
            writeln!(sink, "VmHWM:\t{} kB", mem_stats.vm_rss_hwm / 1024)?;
        }
        // Report seccomp filter status.
        let seccomp = task.seccomp_filter_state.get() as u8;
        writeln!(sink, "Seccomp:\t{}", seccomp)?;

        // There should be at least one thread in Zombie processes.
        writeln!(sink, "Threads:\t{}", std::cmp::max(1, threads))?;

        let elapsed_monotonic = zx::MonotonicInstant::get() - start_monotonic;
        let elapsed_boot = zx::BootInstant::get() - start_boot;
        if elapsed_monotonic > zx::MonotonicDuration::from_millis(100)
            || elapsed_boot > zx::BootDuration::from_seconds(1)
        {
            let target_pid = task.pid.id;
            let target_comm =
                String::from_utf8_lossy(task.persistent_info.command_guard().comm_name())
                    .into_owned();
            starnix_logging::log_warn!(
                "StatusFile::generate for task {} ({}) took {} ms (monotonic), {} ms (boot)",
                target_pid,
                target_comm,
                elapsed_monotonic.into_millis(),
                elapsed_boot.into_millis()
            );
        }

        Ok(())
    }
}

struct OomScoreFile {
    target: TaskContainer,
}

impl OomScoreFile {
    fn new_node(target: TaskContainer) -> impl FsNodeOps {
        BytesFile::new_node(Self { target })
    }
}

impl BytesFileOps for OomScoreFile {
    fn read(&self, _current_task: &CurrentTask) -> Result<Cow<'_, [u8]>, Errno> {
        let _task = self.target.get_task()?;
        track_stub!(TODO("https://fxbug.dev/322873459"), "/proc/pid/oom_score");
        Ok(serialize_for_file(0).into())
    }
}

// Redefine OOM_ADJUST_MAX and OOM_SCORE_ADJ_MAX as i32 to avoid conversions below.
const OOM_ADJUST_MAX: i32 = uapi::OOM_ADJUST_MAX as i32;
const OOM_SCORE_ADJ_MAX: i32 = uapi::OOM_SCORE_ADJ_MAX as i32;

fn update_oom_score_adj(
    current_task: &CurrentTask,
    target: &TaskContainer,
    oom_score_adj: i16,
    legacy: bool,
) -> Result<(), Errno> {
    let task = target.get_task()?;
    let thread_group = task.thread_group();
    // Hold `state` across the capability check so `oom_score_adj` and `oom_score_adj_min`
    // are validated and updated atomically without a TOCTOU race.
    let mut state = thread_group.write();
    let current_floor = if legacy { state.oom_score_adj } else { state.oom_score_adj_min };
    let has_capability = if oom_score_adj < current_floor {
        security::check_task_capable(current_task, CAP_SYS_RESOURCE).map_err(|_| errno!(EACCES))?;
        true
    } else {
        // Use the `noaudit` check here because writes at or above `oom_score_adj_min` are
        // allowed without `CAP_SYS_RESOURCE` (the capability only determines whether
        // `oom_score_adj_min` is updated); calling `check_task_capable` would emit a spurious
        // SELinux audit denial on a permitted unprivileged write.
        !legacy && security::is_task_capable_noaudit(current_task, CAP_SYS_RESOURCE)
    };
    state.oom_score_adj = oom_score_adj;
    if !legacy && has_capability {
        state.oom_score_adj_min = oom_score_adj;
    }
    Ok(())
}

#[derive(Clone)]
struct OomAdjFile {
    target: TaskContainer,
}

impl OomAdjFile {
    fn new_node(target: TaskContainer) -> impl FsNodeOps {
        SimpleFileNode::new(move |_| Ok(Self { target: target.clone() }))
    }
}

// Maximum bytes copied and reported written for `/proc/<pid>/oom_adj` and `oom_score_adj`.
const MAX_OOM_ADJ_WRITE_BYTES: usize = 12;

fn write_bounded_oom_adj(
    data: &mut dyn InputBuffer,
    apply: impl FnOnce(i32) -> Result<(), Errno>,
) -> Result<usize, Errno> {
    let bytes = data.read_to_vec_limited(MAX_OOM_ADJ_WRITE_BYTES)?;
    let value = parse_i32_file(&bytes)?;
    apply(value)?;
    // Match Linux's clamped return value without draining unread bytes so `data.bytes_read()`
    // matches the returned byte count.
    Ok(bytes.len())
}

impl FileOps for OomAdjFile {
    fileops_impl_seekable!();
    fileops_impl_noop_sync!();

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        write_bounded_oom_adj(data, |value| {
            if !(OOM_ADJUST_MIN..=OOM_ADJUST_MAX).contains(&value) && value != OOM_DISABLE {
                return error!(EINVAL);
            }
            let oom_score_adj = if value == OOM_ADJUST_MAX {
                OOM_SCORE_ADJ_MAX as i16
            } else {
                ((value * OOM_SCORE_ADJ_MAX) / -OOM_DISABLE) as i16
            };
            update_oom_score_adj(current_task, &self.target, oom_score_adj, true)
        })
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let task = self.target.get_task()?;
        let oom_score_adj = i32::from(task.thread_group().read().oom_score_adj);
        let oom_adj = ((oom_score_adj * -OOM_DISABLE) / OOM_SCORE_ADJ_MAX).min(OOM_ADJUST_MAX);
        data.write_tail(&serialize_for_file(oom_adj), offset)
    }
}

#[derive(Clone)]
struct OomScoreAdjFile {
    target: TaskContainer,
}

impl OomScoreAdjFile {
    fn new_node(target: TaskContainer) -> impl FsNodeOps {
        SimpleFileNode::new(move |_| Ok(Self { target: target.clone() }))
    }
}

impl FileOps for OomScoreAdjFile {
    fileops_impl_seekable!();
    fileops_impl_noop_sync!();

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        write_bounded_oom_adj(data, |value| {
            if !(OOM_SCORE_ADJ_MIN..=OOM_SCORE_ADJ_MAX).contains(&value) {
                return error!(EINVAL);
            }
            update_oom_score_adj(current_task, &self.target, value as i16, false)
        })
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let task = self.target.get_task()?;
        let oom_score_adj = task.thread_group().read().oom_score_adj;
        data.write_tail(&serialize_for_file(oom_score_adj), offset)
    }
}

// Maximum bytes copied on writes to `/proc/<pid>/timerslack_ns`, matching Linux's numeric buffer.
const MAX_TIMERSLACK_WRITE_BYTES: usize = 66;

#[derive(Clone)]
struct TimerslackNsFile {
    target: TaskContainer,
}

impl TimerslackNsFile {
    fn new_node(target: TaskContainer) -> impl FsNodeOps {
        SimpleFileNode::new(move |_| Ok(Self { target: target.clone() }))
    }
}

impl FileOps for TimerslackNsFile {
    fileops_impl_seekable!();
    fileops_impl_noop_sync!();

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let count = data.available();
        let bytes = data.read_to_vec_limited(MAX_TIMERSLACK_WRITE_BYTES)?;
        let value = parse_unsigned_file(&bytes)?;

        let target_task = self.target.get_task()?;
        let same_task = current_task.task.pid == target_task.pid;
        if !same_task {
            security::check_task_capable(current_task, CAP_SYS_NICE)?;
            security::check_task_setscheduler_access(current_task, &target_task)?;
        }

        data.drain();
        target_task.write().set_timerslack_ns(value);
        Ok(count)
    }

    fn read(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let target_task = self.target.get_task()?;
        let same_task = current_task.task.pid == target_task.pid;
        if !same_task {
            security::check_task_capable(current_task, CAP_SYS_NICE)?;
            security::check_task_getscheduler_access(current_task, &target_task)?;
        }

        let timerslack_ns = target_task.read().timerslack_ns;
        data.write_tail(&serialize_for_file(timerslack_ns), offset)
    }
}

struct ClearRefsFile {
    target: TaskContainer,
}

impl ClearRefsFile {
    fn new_node(target: TaskContainer) -> impl FsNodeOps {
        BytesFile::new_node(Self { target })
    }
}

impl BytesFileOps for ClearRefsFile {
    fn write(&self, _current_task: &CurrentTask, _data: Vec<u8>) -> Result<(), Errno> {
        let _task = self.target.get_task()?;
        track_stub!(TODO("https://fxbug.dev/396221597"), "/proc/pid/clear_refs");
        Ok(())
    }
}

#[derive(Clone)]
struct PersonalityFile {
    target: TaskContainer,
}

impl PersonalityFile {
    fn new_node(target: TaskContainer) -> impl FsNodeOps {
        DynamicFile::new_node(Self { target })
    }
}

impl DynamicFileSource for PersonalityFile {
    fn generate(&self, current_task: &CurrentTask, sink: &mut DynamicFileBuf) -> Result<(), Errno> {
        let task = self.target.get_task()?;
        let personality = current_task
            .check_ptrace_access_with(PTRACE_MODE_ATTACH_FSCREDS, &task, |scope| {
                scope.task().read().personality.bits()
            })
            .map_err(|_| errno!(EPERM))?;
        writeln!(sink, "{personality:08x}")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        assert_cached_lookup, cached_entry_survives, lookup_no_follow,
        spawn_kernel_with_cached_procfs, spawn_kernel_with_cached_procfs_and_options,
        spawn_kernel_with_procfs, spawn_kernel_with_procfs_and_options,
    };
    use assert_matches::assert_matches;
    use fs_args::MountParams;
    use starnix_core::device::terminal::{TerminalSide, TtyState};
    use starnix_core::mm::memory::MemoryObject;
    use starnix_core::mm::{
        DesiredAddress, DumpPolicy, MappingName, MappingOptions, ProtectionFlags,
    };
    use starnix_core::signals::WaitingOptions;
    use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use starnix_core::task::{
        ExitStatus, KernelFeatures, ProcessSelector, TaskStateCode, wait_on_pid,
    };
    use starnix_core::testing::{
        anon_test_file, create_task, map_memory_anywhere, spawn_kernel_and_run,
        spawn_kernel_with_features_and_run,
    };
    use starnix_core::vfs::aio::AioContext;
    use starnix_core::vfs::buffers::UserBuffersInputBuffer;
    use starnix_core::vfs::{
        AccessCheck, FileSystemOptions, LookupContext, NamespaceNode, SymlinkMode, TimeUpdateType,
        VecInputBuffer, VecOutputBuffer, new_memfd,
    };
    use starnix_sync::{
        DirEntryChildrenRecursiveLevel, FsNodeInfoRecursiveLevel, LockDepRwLock, OverlayFsStateLock,
    };
    use starnix_types::ownership::Releasable;
    use starnix_uapi::auth::{CAP_DAC_OVERRIDE, CAP_SYS_PTRACE, Credentials};
    use starnix_uapi::mount_flags::FileSystemFlags;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::signals::SIGCHLD;
    use starnix_uapi::{CLONE_SIGHAND, CLONE_THREAD, CLONE_VM, SIG_IGN, gid_t, sigaction_t, uid_t};
    use test_case::test_case;

    #[::fuchsia::test]
    async fn test_fdinfo_file_lazy_and_cloexec() {
        spawn_kernel_and_run(async move |current_task| {
            let target_file = anon_test_file(
                current_task,
                Box::new(BytesFile::new(b"0123456789".to_vec())),
                OpenFlags::RDONLY,
            );
            let fd = current_task
                .files()
                .add(current_task, target_file.clone(), FdFlags::empty())
                .expect("add fd");

            let fdinfo_file = anon_test_file(
                current_task,
                Box::new(DynamicFile::new(FdInfoFile {
                    target: TaskContainer::from_task(&current_task.task),
                    fd,
                })),
                OpenFlags::RDONLY,
            );

            // 1. Initial read reflects offset 0 and no O_CLOEXEC.
            let mut buf = VecOutputBuffer::new(256);
            let n = fdinfo_file.read_at(current_task, 0, &mut buf).expect("read fdinfo");
            let text = String::from_utf8(buf.data()[..n].to_vec()).unwrap();
            let expected_initial = format!("pos:\t0\nflags:\t0{:o}\n", OpenFlags::RDONLY.bits());
            assert_eq!(text, expected_initial);

            // 2. Advancing offset and setting FD_CLOEXEC are reflected lazily on next read from 0.
            target_file.seek(current_task, SeekTarget::Set(5)).expect("seek");
            current_task
                .files()
                .set_fd_flags_allowing_opath(fd, FdFlags::CLOEXEC)
                .expect("set cloexec");

            let mut buf2 = VecOutputBuffer::new(256);
            let n2 = fdinfo_file.read_at(current_task, 0, &mut buf2).expect("read fdinfo after");
            let text2 = String::from_utf8(buf2.data()[..n2].to_vec()).unwrap();
            let expected_updated = format!(
                "pos:\t5\nflags:\t0{:o}\n",
                (OpenFlags::RDONLY | OpenFlags::CLOEXEC).bits()
            );
            assert_eq!(text2, expected_updated);

            // 3. Closing the FD does not keep `target_file` pinned in `FdInfoFile` and subsequent
            // reads return ENOENT.
            current_task.files().close(fd).expect("close fd");
            let mut buf3 = VecOutputBuffer::new(256);
            assert_eq!(fdinfo_file.read_at(current_task, 0, &mut buf3), error!(ENOENT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_status_file_groups_and_state() {
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let target_task = create_task(current_task.kernel(), "status_target");
                let status_file = anon_test_file(
                    current_task,
                    Box::new(DynamicFile::new(StatusFile {
                        target: TaskContainer::from_task(&target_task.task),
                    })),
                    OpenFlags::RDONLY,
                );
                let has_line = |line: &str| {
                    let mut buf = VecOutputBuffer::new(2048);
                    let n = status_file.read_at(current_task, 0, &mut buf).expect("read status");
                    std::str::from_utf8(&buf.data()[..n]).unwrap().lines().any(|l| l == line)
                };

                let mut creds = Credentials::with_ids(1001, 2001);
                for groups in [vec![], vec![3001], vec![3001, 3002, 3003]] {
                    creds.groups = groups.clone();
                    target_task.set_creds(creds.clone());
                    let expected = groups.iter().map(u32::to_string).collect::<Vec<_>>().join(" ");
                    assert!(has_line(&format!("Groups:\t{expected}")));
                }

                assert!(has_line("State:\tR (running)"));
                // Like Linux, an exiting task keeps reporting its run state until it has exited.
                target_task.write().set_exiting(ExitStatus::Exit(0));
                assert!(has_line("State:\tR (running)"));
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_status_file_escapes_comm() {
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let target_task = create_task(current_task.kernel(), "status_escape_target");
                let status_file = anon_test_file(
                    current_task,
                    Box::new(DynamicFile::new(StatusFile {
                        target: TaskContainer::from_task(&target_task.task),
                    })),
                    OpenFlags::RDONLY,
                );
                let comm_file = anon_test_file(
                    current_task,
                    Box::new(DynamicFile::new(CommFile {
                        target: TaskContainer::from_task(&target_task.task),
                    })),
                    OpenFlags::RDONLY,
                );
                let stat_file = anon_test_file(
                    current_task,
                    Box::new(DynamicFile::new(StatFile {
                        target: TaskContainer::from_task(&target_task.task),
                    })),
                    OpenFlags::RDONLY,
                );

                let read_all = |file: &FileHandle| -> Vec<u8> {
                    let mut buf = VecOutputBuffer::new(2048);
                    let n = file.read_at(current_task, 0, &mut buf).expect("read proc file");
                    buf.data()[..n].to_vec()
                };

                let fifteen_newlines = [b'\n'; 15];
                let fifteen_newlines_escaped = b"\\n".repeat(15);
                let fifteen_backslashes = [b'\\'; 15];
                let fifteen_backslashes_escaped = b"\\\\".repeat(15);
                let alternating_16 = b"\n\\\n\\\n\\\n\\\n\\\n\\\n\\\n\\";
                let mut alternating_15_escaped = b"\\n\\\\".repeat(7);
                alternating_15_escaped.extend_from_slice(b"\\n");

                let cases: &[(&[u8], &[u8], &[u8])] = &[
                    (b"", b"", b""),
                    (b"plain_comm", b"plain_comm", b"plain_comm"),
                    (b"a\nGroups:\t1007", b"a\nGroups:\t1007", b"a\\nGroups:\t1007"),
                    (b"a\\nb", b"a\\nb", b"a\\\\nb"),
                    (b"a\tb", b"a\tb", b"a\tb"),
                    (&fifteen_newlines, &fifteen_newlines, &fifteen_newlines_escaped),
                    (&fifteen_backslashes, &fifteen_backslashes, &fifteen_backslashes_escaped),
                    (alternating_16, &alternating_16[..15], &alternating_15_escaped),
                    (b"x\xff\n\xfe\\y", b"x\xff\n\xfe\\y", b"x\xff\\n\xfe\\\\y"),
                ];

                for &(input, expected_raw, expected_escaped) in cases {
                    target_task.set_command_name(TaskCommand::new(input));

                    let status = read_all(&status_file);
                    let mut lines = status.split(|&b| b == b'\n');
                    let first_line = lines.next().expect("status has Name line");
                    let mut expected_name_line = b"Name:\t".to_vec();
                    expected_name_line.extend_from_slice(expected_escaped);
                    assert_eq!(first_line, expected_name_line.as_slice());
                    assert_eq!(
                        status.split(|&b| b == b'\n').filter(|l| l.starts_with(b"Name:\t")).count(),
                        1
                    );
                    assert_eq!(
                        status
                            .split(|&b| b == b'\n')
                            .filter(|l| l.starts_with(b"Groups:\t"))
                            .count(),
                        1
                    );

                    // `/proc/<pid>/comm` and `/proc/<pid>/stat` must remain unescaped.
                    let mut expected_comm = expected_raw.to_vec();
                    expected_comm.push(b'\n');
                    assert_eq!(read_all(&comm_file), expected_comm);

                    let stat = read_all(&stat_file);
                    let open = stat.iter().position(|&b| b == b'(').expect("stat '('");
                    let close = stat.iter().rposition(|&b| b == b')').expect("stat ')'");
                    assert_eq!(&stat[open + 1..close], expected_raw);
                }
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_stat_file_avoids_zx_vmar_walk() {
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let mm = current_task.mm().unwrap();
                current_task.set_command_name(TaskCommand::new(b"traced"));
                let stat_file = anon_test_file(
                    current_task,
                    Box::new(DynamicFile::new(StatFile {
                        target: TaskContainer::from_task(&current_task.task),
                    })),
                    OpenFlags::RDONLY,
                );
                let read_stat_vsize_and_rss = || -> (usize, usize) {
                    let mut buf = VecOutputBuffer::new(512);
                    let n = stat_file.read_at(current_task, 0, &mut buf).expect("read stat");
                    let text = std::str::from_utf8(&buf.data()[..n]).unwrap().trim_end();
                    let comm_end = text.rfind(')').expect("comm end");
                    let after_comm: Vec<&str> = text[comm_end + 1..].split_whitespace().collect();
                    // Fields after `)` start at field 3 (`state`); `vsize` is field 23 (index 20)
                    // and `rss` is field 24 (index 21).
                    let vsize = after_comm[20].parse::<usize>().expect("vsize");
                    let rss = after_comm[21].parse::<usize>().expect("rss");
                    (vsize, rss)
                };

                assert!(mm.cached_stats.lock().is_none());
                let addr = map_memory_anywhere(current_task, 4 * *PAGE_SIZE);
                current_task.write_memory(addr, &[1u8; 8]).unwrap();
                current_task.write_memory((addr + 2 * page_size).unwrap(), &[1u8; 8]).unwrap();

                // 1. Reading `/proc/[pid]/stat` on the `should_skip_memory_stats` fast path when
                // `cached_stats` is `None` must not trigger a `ZX_INFO_VMAR_MAPS` walk (which would
                // populate `cached_stats`), reports exact `vsize`, and reports a 1-page fallback
                // `rss`.
                let (vsize_uncached, rss_uncached) = read_stat_vsize_and_rss();
                assert!(mm.cached_stats.lock().is_none());
                assert_eq!(vsize_uncached, mm.get_total_usage());
                assert_eq!(rss_uncached, 1);

                // 2. Once `cached_stats` is populated (e.g. by `/proc/[pid]/status`), `/proc/[pid]/stat`
                // uses the cached `vm_rss` (including 0) however old the entry is, and clamps
                // `rss * page_size <= vsize` after `munmap`.
                *mm.cached_stats.lock() = Some((
                    zx::MonotonicInstant::INFINITE_PAST,
                    MemoryStats { vm_rss: 0, ..Default::default() },
                ));
                let (_, rss_zero) = read_stat_vsize_and_rss();
                assert_eq!(rss_zero, 0);

                *mm.cached_stats.lock() = Some((
                    zx::MonotonicInstant::INFINITE_PAST,
                    MemoryStats { vm_rss: vsize_uncached - page_size, ..Default::default() },
                ));
                let (vsize_cached, rss_cached) = read_stat_vsize_and_rss();
                assert_eq!(vsize_cached, vsize_uncached);
                assert_eq!(rss_cached, (vsize_uncached - page_size) / page_size);

                mm.unmap(addr, 2 * page_size).unwrap();
                let (vsize_after_unmap, rss_after_unmap) = read_stat_vsize_and_rss();
                assert_eq!(vsize_after_unmap, vsize_uncached - 2 * page_size);
                assert_eq!(rss_after_unmap, vsize_after_unmap / page_size);

                // 3. General callers populate `cached_stats` via `get_stats_locked` under a single
                // `mm.state.read()` acquisition.
                *mm.cached_stats.lock() = None;
                current_task.set_command_name(TaskCommand::new(b"app_reader"));
                let (vsize_populated, rss_populated) = read_stat_vsize_and_rss();
                assert!(mm.cached_stats.lock().is_some());
                assert_eq!(vsize_populated, vsize_after_unmap);
                assert!(rss_populated >= 1);
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    /// Returns the target of the `/proc/<pid>/ns` link at `path`.
    fn ns_link_target(current_task: &CurrentTask, path: &str) -> FsString {
        let link = lookup_no_follow(current_task, path).expect("lookup ns link");
        match link.readlink(current_task).expect("readlink ns link") {
            SymlinkTarget::Path(target) => target,
            SymlinkTarget::Node(_) => panic!("{path} must link to a path"),
        }
    }

    /// Returns the `<id>` of a `<ns>:[<id>]` link target.
    fn ns_link_id(target: &FsStr) -> u64 {
        let target = std::str::from_utf8(target).expect("UTF-8 link target");
        let (_, id) = target.split_once(":[").expect("<ns>:[<id>] link target");
        id.strip_suffix(']').expect("<ns>:[<id>] link target").parse().expect("numeric id")
    }

    #[::fuchsia::test]
    async fn test_ns_symlink_uses_target_task_namespace() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "ns_target");
            target_task.fs().unshare_namespace();
            let expected = format!("mnt:[{}]", target_task.fs().namespace().id);
            let path = format!("/proc/{}/ns/mnt", target_task.get_pid());
            assert_eq!(ns_link_target(current_task, &path), expected);
            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_mnt_lookup_rejects_caller_namespace_id() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "ns_target");
            target_task.fs().unshare_namespace();
            let target_pid = target_task.get_pid();
            let caller_id = current_task.fs().namespace().id;
            assert_ne!(target_task.fs().namespace().id, caller_id);
            assert_matches!(
                lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/mnt:[{caller_id}]")),
                Err(e) if e == errno!(ENOENT)
            );
            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_mnt_lookup_accepts_target_namespace_id() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "ns_target");
            target_task.fs().unshare_namespace();
            let target_pid = target_task.get_pid();
            let target_id = target_task.fs().namespace().id;
            assert_matches!(
                lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/mnt:[{target_id}]")),
                Ok(_)
            );
            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_mnt_open_yields_target_namespace() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "ns_target");
            target_task.fs().unshare_namespace();
            let path = format!("/proc/{}/ns/mnt", target_task.get_pid());
            let file =
                current_task.open_file(path.as_str().into(), OpenFlags::RDONLY).expect("open");
            let ns_file = file.downcast_file::<MountNamespaceFile>().expect("MountNamespaceFile");
            assert!(Arc::ptr_eq(&ns_file.0, &target_task.fs().namespace()));
            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_mnt_node_uses_weak_namespace() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            current_task.fs().unshare_namespace();
            let pid = current_task.get_pid();
            let private_id = current_task.fs().namespace().id;
            let weak_ns = Arc::downgrade(&current_task.fs().namespace());
            let _mnt_node =
                lookup_no_follow(current_task, &format!("/proc/{pid}/ns/mnt:[{private_id}]"))
                    .expect("lookup mnt:[id]")
                    .entry
                    .node
                    .clone();
            current_task.fs().unshare_namespace();
            assert_matches!(weak_ns.upgrade(), None);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_mnt_lookup_rejects_extra_colon_segment() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let pid = current_task.get_pid();
            let id = current_task.fs().namespace().id;
            assert_matches!(
                lookup_no_follow(current_task, &format!("/proc/{pid}/ns/mnt:[{id}]:extra")),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_mnt_node_expired_open_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            current_task.fs().unshare_namespace();
            let pid = current_task.get_pid();
            let private_id = current_task.fs().namespace().id;
            let mnt_node =
                lookup_no_follow(current_task, &format!("/proc/{pid}/ns/mnt:[{private_id}]"))
                    .expect("lookup mnt:[id]");
            current_task.fs().unshare_namespace();
            assert_matches!(
                mnt_node.open(current_task, OpenFlags::RDONLY),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_symlink_unprivileged_readlink_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "ns_target");
            let target_pid = target_task.get_pid();
            let ns_mnt = lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/mnt"))
                .expect("lookup target ns/mnt");
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_matches!(ns_mnt.readlink(current_task), Err(e) if e == errno!(EACCES));
            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_kthread_unprivileged_readlink_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let kthread_pid = current_task.kernel().kthreads.system_thread_group().leader.clone();
            let ns_mnt = lookup_no_follow(current_task, &format!("/proc/{kthread_pid}/ns/mnt"))
                .expect("lookup kthread ns/mnt");
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_matches!(ns_mnt.readlink(current_task), Err(e) if e == errno!(EACCES));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_mnt_lookup_unprivileged_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "ns_target");
            let target_pid = target_task.get_pid();
            let target_id = target_task.fs().namespace().id;
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_matches!(
                lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/mnt:[{target_id}]")),
                Err(e) if e == errno!(EACCES)
            );
            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_placeholder_lookup_unprivileged_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "ns_target");
            let target_pid = target_task.get_pid();
            let net_target = ns_link_target(current_task, &format!("/proc/{target_pid}/ns/net"));
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_matches!(
                lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/{net_target}")),
                Err(e) if e == errno!(EACCES)
            );
            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_mnt_cached_entry_unprivileged_lookup_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "ns_target");
            let target_pid = target_task.get_pid();
            let target_id = target_task.fs().namespace().id;
            let _held =
                lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/mnt:[{target_id}]"))
                    .expect("privileged lookup");
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_matches!(
                lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/mnt:[{target_id}]")),
                Err(e) if e == errno!(EACCES)
            );
            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_mnt_held_node_unprivileged_open_succeeds() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "ns_target");
            let target_pid = target_task.get_pid();
            let target_id = target_task.fs().namespace().id;
            let held =
                lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/mnt:[{target_id}]"))
                    .expect("privileged lookup");
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_matches!(held.open(current_task, OpenFlags::RDONLY), Ok(_));
            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_mnt_cached_entry_stale_after_unshare() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            current_task.fs().unshare_namespace();
            let pid = current_task.get_pid();
            let old_id = current_task.fs().namespace().id;
            let _held = lookup_no_follow(current_task, &format!("/proc/{pid}/ns/mnt:[{old_id}]"))
                .expect("lookup old id");
            current_task.fs().unshare_namespace();
            assert_matches!(
                lookup_no_follow(current_task, &format!("/proc/{pid}/ns/mnt:[{old_id}]")),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_symlink_exited_task_returns_enoent() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let ns_mnt = {
                let target_task = create_task(current_task.kernel(), "ns_target");
                let target_pid = target_task.get_pid();
                let ns_mnt = lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/mnt"))
                    .expect("lookup");
                target_task.write().set_exiting(ExitStatus::Exit(0));
                ns_mnt
            };
            assert_matches!(ns_mnt.readlink(current_task), Err(e) if e == errno!(ENOENT));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_placeholder_lookup_rejects_other_id() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            assert_matches!(
                lookup_no_follow(current_task, "/proc/self/ns/net:[1]"),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_placeholder_follow_succeeds() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            assert_matches!(current_task.lookup_path_from_root("/proc/self/ns/net".into()), Ok(_));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_placeholder_lookup_exited_task_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let (ns_dir, net_target) = {
                let target_task = create_task(current_task.kernel(), "ns_target");
                let target_pid = target_task.get_pid();
                let net_target =
                    ns_link_target(current_task, &format!("/proc/{target_pid}/ns/net"));
                let ns_dir = lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns"))
                    .expect("lookup ns dir");
                target_task.write().set_exiting(ExitStatus::Exit(0));
                (ns_dir, net_target)
            };
            assert_matches!(
                ns_dir.lookup_child(
                    current_task,
                    &mut LookupContext::new(SymlinkMode::NoFollow),
                    net_target.as_ref(),
                ),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_placeholder_cached_entry_exited_task_lookup_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let (ns_dir, net_target, _held) = {
                let target_task = create_task(current_task.kernel(), "ns_target");
                let target_pid = target_task.get_pid();
                let net_target =
                    ns_link_target(current_task, &format!("/proc/{target_pid}/ns/net"));
                let ns_dir = lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns"))
                    .expect("lookup ns dir");
                let held = ns_dir
                    .lookup_child(
                        current_task,
                        &mut LookupContext::new(SymlinkMode::NoFollow),
                        net_target.as_ref(),
                    )
                    .expect("lookup net:[id]");
                target_task.write().set_exiting(ExitStatus::Exit(0));
                (ns_dir, net_target, held)
            };
            assert_matches!(
                ns_dir.lookup_child(
                    current_task,
                    &mut LookupContext::new(SymlinkMode::NoFollow),
                    net_target.as_ref(),
                ),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_ns_type_name_round_trip() {
        for ns_type in NsType::ALL {
            assert_eq!(NsType::from_name(ns_type.name()), Some(ns_type));
        }
    }

    #[::fuchsia::test]
    fn test_parse_ns_entry_name_rejects_leading_plus() {
        assert_eq!(parse_ns_entry_name(b"mnt:[+1]"), None);
    }

    #[::fuchsia::test]
    fn test_parse_ns_entry_name_rejects_leading_zero() {
        assert_eq!(parse_ns_entry_name(b"mnt:[01]"), None);
    }

    #[::fuchsia::test]
    async fn test_ns_link_ids_are_distinct() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let ids: std::collections::HashSet<u64> = NsType::ALL
                .into_iter()
                .filter(|ns_type| ns_type.link_type() == *ns_type)
                .map(|ns_type| {
                    let path = format!("/proc/self/ns/{}", ns_type.name());
                    ns_link_id(ns_link_target(current_task, &path).as_ref())
                })
                .collect();
            assert_eq!(ids.len(), 8);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_pid_for_children_follow_succeeds() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            assert_matches!(
                current_task.lookup_path_from_root("/proc/self/ns/pid_for_children".into()),
                Ok(_)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_pid_for_children_target_lookup_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let id = ns_link_id(ns_link_target(current_task, "/proc/self/ns/pid").as_ref());
            assert_matches!(
                lookup_no_follow(current_task, &format!("/proc/self/ns/pid_for_children:[{id}]")),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_time_for_children_links_to_time_namespace() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            assert_eq!(
                ns_link_target(current_task, "/proc/self/ns/time_for_children"),
                ns_link_target(current_task, "/proc/self/ns/time")
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_time_for_children_follow_succeeds() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            assert_matches!(
                current_task.lookup_path_from_root("/proc/self/ns/time_for_children".into()),
                Ok(_)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_symlink_cached_entry_reaped_task_lookup_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            current_task
                .thread_group()
                .signal_actions()
                .set(SIGCHLD, sigaction_t { sa_handler: SIG_IGN, ..Default::default() });
            let (ns_dir, _held) = {
                let target_task = create_task(current_task.kernel(), "ns_target");
                let target_pid = target_task.get_pid();
                let ns_dir = lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns"))
                    .expect("lookup ns dir");
                let held = ns_dir
                    .lookup_child(
                        current_task,
                        &mut LookupContext::new(SymlinkMode::NoFollow),
                        "mnt".into(),
                    )
                    .expect("lookup mnt");
                target_task.write().set_exiting(ExitStatus::Exit(0));
                (ns_dir, held)
            };
            assert_matches!(
                ns_dir.lookup_child(
                    current_task,
                    &mut LookupContext::new(SymlinkMode::NoFollow),
                    "mnt".into(),
                ),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_symlink_cached_entry_unprivileged_lookup_succeeds() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "ns_target");
            let target_pid = target_task.get_pid();
            let _held = lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/mnt"))
                .expect("privileged lookup");
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_matches!(
                lookup_no_follow(current_task, &format!("/proc/{target_pid}/ns/mnt")),
                Ok(_)
            );
            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }
    /// Gives `current_task` distinct uid, gid, euid, egid, fsuid, and fsgid values, so that tests
    /// can tell which of them a `/proc/<pid>` node's owner comes from.
    fn set_distinct_creds(current_task: &CurrentTask) {
        let mut creds = Credentials::with_ids(1000, 1001);
        creds.euid = 2000;
        creds.egid = 2001;
        creds.fsuid = 3000;
        creds.fsgid = 3001;
        // `fd` and `fdinfo` are 0500 and owned by euid 2000, but DAC checks use fsuid 3000.
        creds.cap_permitted |= CAP_DAC_OVERRIDE;
        creds.cap_effective |= CAP_DAC_OVERRIDE;
        current_task.set_creds(creds);
        // Changing the euid makes the task non-dumpable. proc(5) makes a non-dumpable process's
        // `/proc/<pid>` files root-owned, so mark the task dumpable again to keep these tests
        // about euid/egid ownership.
        current_task.mm().expect("mm").dumpable.store(DumpPolicy::User);
    }

    fn owner(node: &NamespaceNode) -> (uid_t, gid_t) {
        let info = node.entry.node.info();
        (info.uid, info.gid)
    }

    /// The `/proc/<pid>/attr` entries that are writable, which are all of them except `prev`.
    const WRITABLE_ATTR_NAMES: [&str; 5] =
        ["current", "exec", "fscreate", "keycreate", "sockcreate"];

    fn attr_entry(current_task: &CurrentTask, name: &str) -> NamespaceNode {
        lookup_no_follow(current_task, &format!("/proc/self/attr/{name}"))
            .expect("lookup attr entry")
    }

    fn attr_entry_mode(current_task: &CurrentTask, name: &str) -> FileMode {
        attr_entry(current_task, name).entry.node.info().mode
    }

    /// Records the entries passed to a `DirentSink`.
    #[derive(Default)]
    struct RecordingDirentSink {
        offset: off_t,
        entries: Vec<(ino_t, DirectoryEntryType, FsString)>,
    }

    impl DirentSink for RecordingDirentSink {
        fn add(
            &mut self,
            inode_num: ino_t,
            offset: off_t,
            entry_type: DirectoryEntryType,
            name: &FsStr,
        ) -> Result<(), Errno> {
            self.offset = offset;
            self.entries.push((inode_num, entry_type, name.to_owned()));
            Ok(())
        }

        fn offset(&self) -> off_t {
            self.offset
        }
    }

    /// Returns the `(d_ino, d_type, name)` of each `/proc/self/attr` entry that readdir lists,
    /// without `.` and `..`.
    fn list_attr_dir(current_task: &CurrentTask) -> Vec<(ino_t, DirectoryEntryType, FsString)> {
        let dir = current_task
            .open_file("/proc/self/attr".into(), OpenFlags::RDONLY | OpenFlags::DIRECTORY)
            .expect("open attr dir");
        let mut sink = RecordingDirentSink::default();
        dir.readdir(current_task, &mut sink).expect("readdir attr dir");
        sink.entries.retain(|(_, _, name)| name != "." && name != "..");
        sink.entries
    }

    #[::fuchsia::test]
    async fn test_attr_entry_owned_by_current_euid() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let attr_dir = lookup_no_follow(current_task, "/proc/self/attr").expect("lookup attr");
            set_distinct_creds(current_task);
            // Look up the entry through the `attr` directory instantiated before the change.
            let entry = attr_dir
                .lookup_child(current_task, &mut LookupContext::default(), "current".into())
                .expect("lookup attr/current");
            assert_eq!(owner(&entry), (2000, 2001));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_attr_writable_entries_mode_0666() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            for name in WRITABLE_ATTR_NAMES {
                assert_eq!(attr_entry_mode(current_task, name), mode!(IFREG, 0o666), "{name}");
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_attr_prev_mode_0444() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            assert_eq!(attr_entry_mode(current_task, "prev"), mode!(IFREG, 0o444));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_attr_unknown_entry_lookup_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            assert_matches!(
                lookup_no_follow(current_task, "/proc/self/attr/nonexistent"),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_attr_entry_ino_stable_across_attr_lookups() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            // Nothing holds `attr` between the two walks, so each walk instantiates it anew.
            let ino = || attr_entry(current_task, "current").entry.node.ino;
            assert_eq!(ino(), ino());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_attr_entry_inos_distinct() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let inos: std::collections::HashSet<ino_t> =
                list_attr_dir(current_task).into_iter().map(|(ino, _, _)| ino).collect();
            assert_eq!(inos.len(), 6);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_attr_readdir_lists_entries() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let names: Vec<FsString> =
                list_attr_dir(current_task).into_iter().map(|(_, _, name)| name).collect();
            assert_eq!(names, ["current", "prev", "exec", "fscreate", "keycreate", "sockcreate"]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_attr_readdir_entry_types_are_reg() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            for (_, entry_type, name) in list_attr_dir(current_task) {
                assert_eq!(entry_type, DirectoryEntryType::REG, "{name}");
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_attr_readdir_ino_matches_lookup_ino() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            for (ino, _, name) in list_attr_dir(current_task) {
                let name = name.to_string();
                assert_eq!(attr_entry(current_task, &name).entry.node.ino, ino, "{name}");
            }
        })
        .await;
    }

    struct TestDirentSink {
        offset: off_t,
        max_entries: Option<usize>,
        entries: Vec<(FsString, DirectoryEntryType)>,
    }

    impl TestDirentSink {
        fn new(offset: off_t, max_entries: Option<usize>) -> Self {
            Self { offset, max_entries, entries: Vec::new() }
        }
    }

    impl DirentSink for TestDirentSink {
        fn add(
            &mut self,
            _inode_num: ino_t,
            offset: off_t,
            entry_type: DirectoryEntryType,
            name: &FsStr,
        ) -> Result<(), Errno> {
            if let Some(max) = self.max_entries {
                if self.entries.len() >= max {
                    return error!(ENOSPC);
                }
            }
            self.offset = offset;
            self.entries.push((name.into(), entry_type));
            Ok(())
        }

        fn offset(&self) -> off_t {
            self.offset
        }
    }

    #[::fuchsia::test]
    async fn test_fd_directory_file_ops_streaming_and_resume() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_file = anon_test_file(
                current_task,
                Box::new(BytesFile::new(b"".to_vec())),
                OpenFlags::RDONLY,
            );
            let _fd0 = current_task
                .files()
                .add(current_task, target_file.clone(), FdFlags::empty())
                .expect("add fd0");
            let fd1 = current_task
                .files()
                .add(current_task, target_file.clone(), FdFlags::empty())
                .expect("add fd1");
            let _fd2 = current_task
                .files()
                .add(current_task, target_file.clone(), FdFlags::empty())
                .expect("add fd2");
            // Create a gap at fd 1.
            current_task.files().close(fd1).expect("close fd1");

            let dir_file = current_task
                .open_file("/proc/self/fd".into(), OpenFlags::RDONLY | OpenFlags::DIRECTORY)
                .expect("open fd dir");

            // First batch stops after ".", "..", and "0".
            let mut sink1 = TestDirentSink::new(0, Some(3));
            assert_eq!(dir_file.readdir(current_task, &mut sink1), error!(ENOSPC));
            assert_eq!(
                sink1.entries,
                vec![
                    (FsString::from("."), DirectoryEntryType::DIR),
                    (FsString::from(".."), DirectoryEntryType::DIR),
                    (FsString::from("0"), DirectoryEntryType::LNK),
                ]
            );
            assert_eq!(sink1.offset(), 3);

            // Second batch resumes from offset 3 and emits "2".
            let mut sink2 = TestDirentSink::new(sink1.offset(), None);
            dir_file.readdir(current_task, &mut sink2).expect("readdir resume");
            assert_eq!(sink2.entries, vec![(FsString::from("2"), DirectoryEntryType::LNK)]);
            assert_eq!(sink2.offset(), 5);

            // Open more descriptors than `FD_READDIR_BATCH_SIZE` to exercise multi-batch iteration
            // and resuming mid-way through a subsequent batch.
            let mut expected_fds = vec![0i32, 2i32];
            for _ in 0..(FD_READDIR_BATCH_SIZE + 5) {
                let fd = current_task
                    .files()
                    .add(current_task, target_file.clone(), FdFlags::empty())
                    .expect("add extra fd");
                expected_fds.push(fd.raw());
            }
            expected_fds.sort_unstable();

            // Stop 2 FDs into the second `FD_READDIR_BATCH_SIZE` chunk (plus "." and "..").
            let first_chunk_len = FD_READDIR_BATCH_SIZE + 4;
            let mut sink3 = TestDirentSink::new(0, Some(first_chunk_len));
            assert_eq!(dir_file.readdir(current_task, &mut sink3), error!(ENOSPC));
            assert_eq!(sink3.entries.len(), first_chunk_len);

            let mut sink4 = TestDirentSink::new(sink3.offset(), None);
            dir_file.readdir(current_task, &mut sink4).expect("readdir multi-batch resume");

            let mut all_entries = sink3.entries;
            all_entries.extend(sink4.entries);
            let mut expected_entries = vec![
                (FsString::from("."), DirectoryEntryType::DIR),
                (FsString::from(".."), DirectoryEntryType::DIR),
            ];
            expected_entries.extend(
                expected_fds
                    .iter()
                    .map(|fd| (FsString::from(fd.to_string()), DirectoryEntryType::LNK)),
            );
            assert_eq!(all_entries, expected_entries);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_readdir_zombie_emits_only_dots() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let fd_file = {
                let target_task = create_task(current_task.kernel(), "fd_zombie_target");
                let target_file = anon_test_file(
                    &target_task,
                    Box::new(BytesFile::new(b"".to_vec())),
                    OpenFlags::RDONLY,
                );
                let _fd = target_task
                    .files()
                    .add(&target_task, target_file, FdFlags::empty())
                    .expect("add fd");
                let target_pid = target_task.get_pid();
                let fd_file = current_task
                    .open_file(
                        format!("/proc/{target_pid}/fd").as_str().into(),
                        OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                    )
                    .expect("open fd dir");
                target_task.write().set_exiting(ExitStatus::Exit(0));
                fd_file
            };
            let mut sink = TestDirentSink::new(0, None);
            fd_file.readdir(current_task, &mut sink).expect("readdir zombie fd dir");
            assert_eq!(
                sink.entries,
                vec![
                    (FsString::from("."), DirectoryEntryType::DIR),
                    (FsString::from(".."), DirectoryEntryType::DIR),
                ]
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fd_readdir_reaped_task_returns_enoent() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            current_task
                .thread_group()
                .signal_actions()
                .set(SIGCHLD, sigaction_t { sa_handler: SIG_IGN, ..Default::default() });
            let fd_file = {
                let target_task = create_task(current_task.kernel(), "fd_reaped_target");
                let target_pid = target_task.get_pid();
                let fd_file = current_task
                    .open_file(
                        format!("/proc/{target_pid}/fd").as_str().into(),
                        OpenFlags::RDONLY | OpenFlags::DIRECTORY,
                    )
                    .expect("open fd dir");
                target_task.write().set_exiting(ExitStatus::Exit(0));
                fd_file
            };
            let mut sink = TestDirentSink::new(0, None);
            assert_matches!(
                fd_file.readdir(current_task, &mut sink),
                Err(e) if e == errno!(ENOENT)
            );
            assert!(sink.entries.is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_proc_pid_directory_cache_cleared_on_exit() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let task = create_task(current_task.kernel(), "test-task");
            let _entry = lookup_no_follow(&task, "/proc/self/stat").expect("lookup stat");
            let running_state = Arc::clone(task.running_state());
            assert!(running_state.proc_pid_directory_cache.lock().is_some());
            drop(task);
            assert!(running_state.proc_pid_directory_cache.lock().is_none());
            // Dropping `TaskRunningState` on a non-task thread after the task has exited must not
            // panic in the delayed releaser.
            std::thread::spawn(move || {
                drop(running_state);
            })
            .join()
            .expect("join thread");
        })
        .await;
    }

    /// Returns the path of `name` in `current_task`'s own `/proc/<pid>` directory.
    fn own_proc_path(current_task: &CurrentTask, name: &str) -> String {
        format!("/proc/{}/{name}", current_task.get_pid())
    }

    /// Adds a file opened with `flags` to `current_task`'s FD table and returns its FD.
    fn add_test_fd(current_task: &CurrentTask, flags: OpenFlags) -> FdNumber {
        let file = anon_test_file(current_task, Box::new(BytesFile::new(vec![])), flags);
        current_task.files().add(current_task, file, FdFlags::empty()).expect("add fd")
    }

    /// Makes `fd` refer to a new file opened with `flags`, and returns that file.
    fn replace_test_fd(current_task: &CurrentTask, fd: FdNumber, flags: OpenFlags) -> FileHandle {
        let file = anon_test_file(current_task, Box::new(BytesFile::new(vec![])), flags);
        current_task.files().insert(current_task, fd, file.clone()).expect("insert fd");
        file
    }

    /// Looks up `/proc/<pid>/fd/<fd>` for a new `O_RDONLY` FD, makes the FD refer to a file opened
    /// with `flags` while holding the entry, and returns the mode of the entry that a second
    /// lookup returns.
    fn fd_mode_after_replace(current_task: &CurrentTask, flags: OpenFlags) -> FileMode {
        let fd = add_test_fd(current_task, OpenFlags::RDONLY);
        let path = own_proc_path(current_task, &format!("fd/{}", fd.raw()));
        let _held = lookup_no_follow(current_task, &path).expect("lookup fd");
        replace_test_fd(current_task, fd, flags);
        lookup_no_follow(current_task, &path).expect("re-lookup fd").entry.node.info().mode
    }

    #[::fuchsia::test]
    async fn test_fd_entry_reused_after_fd_replace() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let fd = add_test_fd(current_task, OpenFlags::RDONLY);
            let path = own_proc_path(current_task, &format!("fd/{}", fd.raw()));
            let held = lookup_no_follow(current_task, &path).expect("lookup fd");
            replace_test_fd(current_task, fd, OpenFlags::RDWR);
            let relookup = lookup_no_follow(current_task, &path).expect("re-lookup fd");
            assert!(Arc::ptr_eq(&held.entry, &relookup.entry));
        })
        .await;
    }

    #[test_case(OpenFlags::RDWR, mode!(IFLNK, 0o700); "rdwr")]
    #[test_case(OpenFlags::PATH, mode!(IFLNK, 0o000); "opath")]
    #[::fuchsia::test]
    async fn test_fd_entry_mode_follows_replaced_file(flags: OpenFlags, expected: FileMode) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            assert_eq!(fd_mode_after_replace(current_task, flags), expected);
        })
        .await;
    }

    #[test_case("fd")]
    #[test_case("fdinfo")]
    #[::fuchsia::test]
    async fn test_fd_dir_entry_relookup_after_close_fails(dir: &'static str) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let fd = add_test_fd(current_task, OpenFlags::RDONLY);
            let path = own_proc_path(current_task, &format!("{dir}/{}", fd.raw()));
            let _held = lookup_no_follow(current_task, &path).expect("lookup entry");
            current_task.files().close(fd).expect("close fd");
            assert_matches!(lookup_no_follow(current_task, &path), Err(e) if e == errno!(ENOENT));
        })
        .await;
    }

    /// Creates a task with an open FD, looks up `/proc/<pid>/<subpath>` while it is alive, and
    /// exits the task (reaping it when `reap` is true, or leaving it as an unreaped zombie
    /// otherwise), returning the held [`NamespaceNode`] and the FD number.
    fn lookup_before_task_exit(
        current_task: &CurrentTask,
        reap: bool,
        subpath: &str,
    ) -> (NamespaceNode, FdNumber) {
        if reap {
            current_task
                .thread_group()
                .signal_actions()
                .set(SIGCHLD, sigaction_t { sa_handler: SIG_IGN, ..Default::default() });
        }
        let target_task = create_task(current_task.kernel(), "exited_target");
        let fd = add_test_fd(&target_task, OpenFlags::RDONLY);
        let path = format!("/proc/{}/{subpath}", target_task.get_pid());
        let held = lookup_no_follow(current_task, &path).expect("lookup before exit");
        target_task.write().set_exiting(ExitStatus::Exit(0));
        (held, fd)
    }

    #[test_case("fd", false; "fd_zombie")]
    #[test_case("fdinfo", false; "fdinfo_zombie")]
    #[test_case("fd", true; "fd_reaped")]
    #[test_case("fdinfo", true; "fdinfo_reaped")]
    #[::fuchsia::test]
    async fn test_fd_dir_lookup_exited_task_returns_enoent(dir: &'static str, reap: bool) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let (held_dir, fd) = lookup_before_task_exit(current_task, reap, dir);
            let fd_name = fd.raw().to_string();
            assert_matches!(
                held_dir.lookup_child(
                    current_task,
                    &mut LookupContext::default(),
                    fd_name.as_str().into(),
                ),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    /// Looks up `path`, changes the creds with `set_distinct_creds` while holding the entry, and
    /// returns the owner of the entry that a second lookup returns, without refreshing it on stat.
    fn owner_after_relookup(current_task: &CurrentTask, path: &str) -> (uid_t, gid_t) {
        let _held = lookup_no_follow(current_task, path).expect(path);
        set_distinct_creds(current_task);
        owner(&lookup_no_follow(current_task, path).expect(path))
    }

    #[test_case("stat"; "pid_stat")]
    #[test_case("fd"; "fd_dir")]
    #[test_case("ns/mnt"; "ns_link")]
    #[test_case("attr/current"; "attr_entry")]
    #[::fuchsia::test]
    async fn test_pid_entry_owner_refreshes_on_relookup(subpath: &'static str) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let path = own_proc_path(current_task, subpath);
            assert_eq!(owner_after_relookup(current_task, &path), (2000, 2001));
        })
        .await;
    }

    #[test_case("fd")]
    #[test_case("fdinfo")]
    #[::fuchsia::test]
    async fn test_fd_dir_entry_owner_refreshes_on_relookup(dir: &'static str) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let fd = add_test_fd(current_task, OpenFlags::RDONLY);
            let path = own_proc_path(current_task, &format!("{dir}/{}", fd.raw()));
            assert_eq!(owner_after_relookup(current_task, &path), (2000, 2001));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_tid_dir_child_owner_refreshes_on_relookup() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let path =
                own_proc_path(current_task, &format!("task/{}/stat", current_task.get_tid()));
            assert_eq!(owner_after_relookup(current_task, &path), (2000, 2001));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ns_target_owner_stays_root_on_relookup() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let ns_id = current_task.fs().namespace().id;
            let path = own_proc_path(current_task, &format!("ns/mnt:[{ns_id}]"));
            assert_eq!(owner_after_relookup(current_task, &path), (0, 0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_tid_entry_relookup_after_thread_exit_fails() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let (tid_path, _held) = {
                let thread = current_task
                    .clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
                let tid_path = own_proc_path(current_task, &format!("task/{}", thread.get_tid()));
                let held = lookup_no_follow(current_task, &tid_path).expect("lookup tid");
                thread.write().set_exiting(ExitStatus::Exit(0));
                (tid_path, held)
            };
            // The process is still alive, so this fails only if the entry has thread-scoped ops.
            assert_matches!(
                lookup_no_follow(current_task, &tid_path),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    fn hidepid_invisible_options() -> FileSystemOptions {
        let params = MountParams::parse(b"hidepid=invisible".into()).expect("parse mount params");
        FileSystemOptions { params, ..Default::default() }
    }

    #[::fuchsia::test]
    async fn test_hidepid_invisible_hides_held_pid_dir() {
        spawn_kernel_with_procfs_and_options(
            KernelFeatures::default(),
            hidepid_invisible_options(),
            async move |current_task| {
                let target_task = create_task(current_task.kernel(), "hidden_target");
                let path = format!("/proc/{}", target_task.get_pid());
                let _held = lookup_no_follow(current_task, &path).expect("lookup pid dir");
                current_task.set_creds(Credentials::with_ids(1000, 1000));
                assert_matches!(
                    lookup_no_follow(current_task, &path),
                    Err(e) if e == errno!(ENOENT)
                );
                target_task.write().set_exiting(ExitStatus::Exit(0));
            },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_procfs_dcache_proc_self() {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            assert_cached_lookup(current_task, "/proc/self");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_procfs_dcache_proc_self_resolves_per_task() {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            // Cache `/proc/self` and this task's `/proc/<pid>` subtree.
            assert_cached_lookup(current_task, "/proc/self");
            current_task.lookup_path_from_root("/proc/self/stat".into()).expect("own stat");
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let resolved = child.lookup_path_from_root("/proc/self".into()).expect("child self");
            let own_dir = lookup_no_follow(&child, &format!("/proc/{}", child.get_pid()))
                .expect("child pid dir");
            assert!(Arc::ptr_eq(&resolved.entry, &own_dir.entry));
            child.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_procfs_dcache_fd_entry_retained_across_fd_replace() {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            let fd = add_test_fd(current_task, OpenFlags::RDONLY);
            let path = own_proc_path(current_task, &format!("fd/{}", fd.raw()));
            let weak = Arc::downgrade(&assert_cached_lookup(current_task, &path).entry);
            replace_test_fd(current_task, fd, OpenFlags::RDWR);
            let relookup = lookup_no_follow(current_task, &path).expect("re-lookup fd");
            assert!(Arc::ptr_eq(&weak.upgrade().expect("retained"), &relookup.entry));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_procfs_dcache_fd_readlink_follows_replaced_file() {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            let fd = add_test_fd(current_task, OpenFlags::RDONLY);
            let path = own_proc_path(current_task, &format!("fd/{}", fd.raw()));
            assert_cached_lookup(current_task, &path);
            let file = replace_test_fd(current_task, fd, OpenFlags::RDWR);
            let entry = lookup_no_follow(current_task, &path).expect("re-lookup fd");
            assert_matches!(
                entry.readlink(current_task).expect("readlink"),
                SymlinkTarget::Node(target) if Arc::ptr_eq(&target.entry, &file.name.entry)
            );
        })
        .await;
    }

    #[test_case("fd")]
    #[test_case("fdinfo")]
    #[::fuchsia::test]
    async fn test_procfs_dcache_fd_close_evicts_entry(dir: &'static str) {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            let fd = add_test_fd(current_task, OpenFlags::RDONLY);
            let path = own_proc_path(current_task, &format!("{dir}/{}", fd.raw()));
            let close = || current_task.files().close(fd).expect("close fd");
            assert!(!cached_entry_survives(current_task, &path, close));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_procfs_dcache_fd_dir_owner_refreshes_after_setuid() {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            let path = own_proc_path(current_task, "fd");
            assert_cached_lookup(current_task, &path);
            set_distinct_creds(current_task);
            assert_eq!(owner(&lookup_no_follow(current_task, &path).expect("fd")), (2000, 2001));
        })
        .await;
    }

    /// Caches `<task_dir>/fd/<n>` as root, drops all capabilities with `set_creds` while keeping
    /// the task dumpable, and returns the result of walking `<task_dir>/fd/<n>` again through the
    /// cached `0500` `fd` directory.
    fn lookup_cached_fd_after_privilege_drop(
        current_task: &CurrentTask,
        task_dir: &str,
    ) -> Result<NamespaceNode, Errno> {
        let fd = add_test_fd(current_task, OpenFlags::RDONLY);
        let path = format!("{task_dir}/fd/{}", fd.raw());
        assert_cached_lookup(current_task, &path);
        current_task.set_creds(Credentials::with_ids(1000, 1000));
        current_task.mm().expect("mm").dumpable.store(DumpPolicy::User);
        lookup_no_follow(current_task, &path)
    }

    #[test_case("/proc/self"; "proc_self")]
    #[test_case("/proc/thread-self"; "proc_thread_self")]
    #[::fuchsia::test]
    async fn test_procfs_dcache_fd_traversal_after_setuid(task_dir: &'static str) {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            assert_matches!(lookup_cached_fd_after_privilege_drop(current_task, task_dir), Ok(_));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_procfs_dcache_unshare_evicts_stale_ns_target() {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            let old_id = current_task.fs().namespace().id;
            let path = own_proc_path(current_task, &format!("ns/mnt:[{old_id}]"));
            let unshare = || current_task.fs().unshare_namespace();
            assert!(!cached_entry_survives(current_task, &path, unshare));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_procfs_dcache_task_exit_evicts_pid_entry() {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            // Auto-reap child tasks when they exit so dropping AutoReleasableTask reaps them.
            current_task
                .thread_group()
                .signal_actions()
                .set(SIGCHLD, sigaction_t { sa_handler: SIG_IGN, ..Default::default() });
            let target_task = create_task(current_task.kernel(), "exit_target");
            let path = format!("/proc/{}", target_task.get_pid());
            // Moving `target_task` into the closure reaps it when the closure returns.
            let exit = move || target_task.write().set_exiting(ExitStatus::Exit(0));
            assert!(!cached_entry_survives(current_task, &path, exit));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_procfs_dcache_thread_exit_evicts_tid_entry() {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            let thread = current_task
                .clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            let path = own_proc_path(current_task, &format!("task/{}", thread.get_tid()));
            let exit = move || thread.write().set_exiting(ExitStatus::Exit(0));
            assert!(!cached_entry_survives(current_task, &path, exit));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_procfs_dcache_hidepid_invisible_hides_cached_pid_dir() {
        spawn_kernel_with_cached_procfs_and_options(
            hidepid_invisible_options(),
            async move |current_task| {
                let target_task = create_task(current_task.kernel(), "hidden_target");
                let path = format!("/proc/{}", target_task.get_pid());
                assert_cached_lookup(current_task, &path);
                current_task.set_creds(Credentials::with_ids(1000, 1000));
                assert_matches!(lookup_no_follow(current_task, &path), Err(e) if e == errno!(ENOENT));
                target_task.write().set_exiting(ExitStatus::Exit(0));
            },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_kthread_stat_and_status_report_sleeping() {
        spawn_kernel_and_run(async move |current_task| {
            let (task_sender, task_receiver) = std::sync::mpsc::channel();
            let (release_sender, release_receiver) = std::sync::mpsc::channel::<()>();
            let req = SpawnRequestBuilder::new()
                .with_sync_closure(move |kthread| {
                    task_sender.send(kthread.weak_task()).unwrap();
                    let _ = release_receiver.recv();
                })
                .build();
            current_task.kernel().kthreads.spawner().spawn_from_request(req);

            let task = task_receiver.recv().unwrap().upgrade().expect("kthread is alive");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while task.state_code() != TaskStateCode::Sleeping
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }

            let target = TaskContainer::from_task(&task);
            let stat_file = anon_test_file(
                current_task,
                Box::new(DynamicFile::new(StatFile { target: target.clone() })),
                OpenFlags::RDONLY,
            );
            let status_file = anon_test_file(
                current_task,
                Box::new(DynamicFile::new(StatusFile { target })),
                OpenFlags::RDONLY,
            );

            let mut stat_buf = VecOutputBuffer::new(512);
            let stat_n = stat_file.read_at(current_task, 0, &mut stat_buf).expect("read stat");
            let stat_text = std::str::from_utf8(&stat_buf.data()[..stat_n]).unwrap().to_string();

            let mut status_buf = VecOutputBuffer::new(2048);
            let status_n =
                status_file.read_at(current_task, 0, &mut status_buf).expect("read status");
            let status_text =
                std::str::from_utf8(&status_buf.data()[..status_n]).unwrap().to_string();

            let _ = release_sender.send(());
            assert!(stat_text.contains(") S "), "{stat_text:?}");
            assert!(status_text.lines().any(|l| l == "State:\tS (sleeping)"), "{status_text:?}");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_proc_stat_preserves_tty_nr_for_non_leader_zombie() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let tty_state = Arc::new(TtyState::default());
            let terminal = tty_state
                .get_next_terminal(current_task.fs().root().entry.clone(), FsCred::root())
                .expect("get_next_terminal");
            let expected_tty_nr = terminal.device().bits() as i32;

            let leader = create_task(current_task.kernel(), "leader");
            leader
                .thread_group()
                .set_controlling_terminal(&leader, &terminal, TerminalSide::Replica, false, true)
                .expect("set_controlling_terminal");

            let child = leader.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.get_pid();
            let child_tg = Arc::clone(child.thread_group());
            // Drop the child so it exits and remains an unreaped zombie under `leader`.
            std::mem::drop(child);
            assert!(child_tg.controlling_terminal().is_none());

            let stat_file = current_task
                .open_file(format!("/proc/{child_pid}/stat").as_str().into(), OpenFlags::RDONLY)
                .expect("open zombie stat");
            let mut buf = VecOutputBuffer::new(1024);
            let n = stat_file.read_at(current_task, 0, &mut buf).expect("read zombie stat");
            let text = String::from_utf8(buf.data()[..n].to_vec()).expect("utf8");
            // Fields after ") " start at field 3 (state), so index 4 is field 7 (tty_nr).
            let after_comm = text.rsplit_once(") ").expect("stat comm").1;
            let fields: Vec<&str> = after_comm.split_whitespace().collect();
            assert_eq!(fields[0], "Z");
            assert_eq!(fields[4].parse::<i32>().expect("tty_nr"), expected_tty_nr);

            std::mem::drop(child_tg);
            std::mem::drop(leader);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_task_list_directory_link_count_thread_and_leader_exit() {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let task_path = format!("/proc/{}/task", child.get_pid());
            let held = lookup_no_follow(current_task, &task_path).expect("lookup /proc/<pid>/task");
            let stat_nlink = || held.entry.node.stat(current_task).expect("stat").st_nlink;

            assert_eq!(stat_nlink(), 3);

            // Spawning and exiting a non-leader thread updates st_nlink synchronously.
            let t1 =
                child.clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            let t2 =
                child.clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            assert_eq!(stat_nlink(), 5);
            t2.write().set_exiting(ExitStatus::Exit(0));
            drop(t2);
            assert_eq!(stat_nlink(), 4);

            // Spawn another worker, then exit the leader while `t1` and `t3` stay alive: the
            // exited leader remains counted in st_nlink until the group is reaped.
            let t3 =
                child.clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            assert_eq!(stat_nlink(), 5);
            child.write().set_exiting(ExitStatus::Exit(0));
            drop(child);
            assert_eq!(stat_nlink(), 5);
            assert_eq!(
                lookup_no_follow(current_task, &task_path)
                    .expect("lookup /proc/<pid>/task with exited leader")
                    .entry
                    .node
                    .stat(current_task)
                    .expect("stat")
                    .st_nlink,
                5
            );

            t3.write().set_exiting(ExitStatus::Exit(0));
            drop(t3);
            assert_eq!(stat_nlink(), 4);

            // Exiting the last worker without reaping leaves an unreaped zombie at st_nlink == 3.
            t1.write().set_exiting(ExitStatus::Exit(0));
            drop(t1);
            assert_eq!(stat_nlink(), 3);

            {
                let mut pids = current_task.kernel().pids.lock();
                for zombie in current_task.thread_group().write().zombie_children.drain(..) {
                    zombie.release(&mut pids);
                }
            }
            assert_eq!(stat_nlink(), 2);
            assert_matches!(
                lookup_no_follow(current_task, &task_path),
                Err(e) if e == errno!(ENOENT)
            );
        })
        .await;
    }

    #[test_case("cwd")]
    #[test_case("exe")]
    #[test_case("root")]
    #[::fuchsia::test]
    async fn test_task_symlink_unprivileged_lookup_succeeds_and_readlink_fails(link: &'static str) {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            let target_task = create_task(current_task.kernel(), "symlink_target");
            let target_pid = target_task.get_pid();
            let target_tid = target_task.get_tid();
            let paths = [
                format!("/proc/{target_pid}/{link}"),
                format!("/proc/{target_pid}/task/{target_tid}/{link}"),
            ];

            // Warm the DirEntry cache and hold references while privileged.
            let held: Vec<_> = paths
                .iter()
                .map(|path| lookup_no_follow(current_task, path).expect("privileged lookup"))
                .collect();

            current_task.set_creds(Credentials::with_ids(1000, 1000));

            for (path, held_node) in paths.iter().zip(held.iter()) {
                let fresh = lookup_no_follow(current_task, path).expect("unprivileged lookup");
                assert!(Arc::ptr_eq(&fresh.entry, &held_node.entry));
                assert_matches!(fresh.readlink(current_task), Err(e) if e == errno!(EACCES));
                assert_matches!(held_node.readlink(current_task), Err(e) if e == errno!(EACCES));
                assert_matches!(
                    current_task.lookup_path_from_root(path.as_str().into()),
                    Err(e) if e == errno!(EACCES)
                );
            }

            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[test_case("cwd")]
    #[test_case("exe")]
    #[test_case("root")]
    #[::fuchsia::test]
    async fn test_task_symlink_non_dumpable_same_uid_readlink_fails(link: &'static str) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let target_task = create_task(current_task.kernel(), "nondumpable_target");
            target_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_eq!(target_task.mm().expect("mm").dumpable.load(), DumpPolicy::Disable);

            current_task.set_creds(Credentials::with_ids(1000, 1000));
            let target_pid = target_task.get_pid();
            let target_tid = target_task.get_tid();
            let paths = [
                format!("/proc/{target_pid}/{link}"),
                format!("/proc/{target_pid}/task/{target_tid}/{link}"),
            ];

            for path in &paths {
                let node = lookup_no_follow(current_task, path).expect("lookup non-dumpable link");
                assert_matches!(node.readlink(current_task), Err(e) if e == errno!(EACCES));
                assert_matches!(
                    current_task.lookup_path_from_root(path.as_str().into()),
                    Err(e) if e == errno!(EACCES)
                );
            }

            target_task.mm().expect("mm").dumpable.store(DumpPolicy::User);
            for path in &paths {
                let node = lookup_no_follow(current_task, path).expect("lookup dumpable link");
                if link == "exe" {
                    // `create_task` does not populate an executable node, so once ptrace access
                    // passes it falls through to `ENOENT` rather than `EACCES`.
                    assert_matches!(node.readlink(current_task), Err(e) if e == errno!(ENOENT));
                } else {
                    assert_matches!(node.readlink(current_task), Ok(SymlinkTarget::Node(_)));
                }
            }

            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[test_case("cwd")]
    #[test_case("exe")]
    #[test_case("root")]
    #[::fuchsia::test]
    async fn test_task_symlink_kthread_readlink(link: &'static str) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let kthread_pid = current_task.kernel().kthreads.system_thread_group().leader.clone();
            let path = format!("/proc/{kthread_pid}/{link}");
            let node = lookup_no_follow(current_task, &path).expect("lookup kthread link");

            if link == "exe" {
                assert_matches!(node.readlink(current_task), Err(e) if e == errno!(ENOENT));
            } else {
                assert_matches!(node.readlink(current_task), Ok(SymlinkTarget::Node(_)));
            }

            current_task.set_creds(Credentials::with_ids(1000, 1000));
            let unpriv_node =
                lookup_no_follow(current_task, &path).expect("unprivileged lookup kthread link");
            assert_matches!(unpriv_node.readlink(current_task), Err(e) if e == errno!(EACCES));
            assert_matches!(node.readlink(current_task), Err(e) if e == errno!(EACCES));
        })
        .await;
    }

    #[test_case("cwd", false; "cwd_zombie")]
    #[test_case("exe", false; "exe_zombie")]
    #[test_case("root", false; "root_zombie")]
    #[test_case("cwd", true; "cwd_reaped")]
    #[test_case("exe", true; "exe_reaped")]
    #[test_case("root", true; "root_reaped")]
    #[::fuchsia::test]
    async fn test_task_symlink_readlink_exited_task(link: &'static str, reap: bool) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let (held_link, _fd) = lookup_before_task_exit(current_task, reap, link);
            assert_matches!(held_link.readlink(current_task), Err(e) if e == errno!(ENOENT));

            // An unprivileged caller gets `EACCES` while the zombie still exists in the PID table,
            // and `ENOENT` once the task has been reaped.
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            let expected_unpriv = if reap { errno!(ENOENT) } else { errno!(EACCES) };
            assert_matches!(held_link.readlink(current_task), Err(e) if e == expected_unpriv);
        })
        .await;
    }

    #[test_case("/proc/self/task"; "task_list_dir")]
    #[test_case("/proc/self/fdinfo"; "fdinfo_dir")]
    #[::fuchsia::test]
    async fn test_readonly_proc_dir_write_access_returns_eacces_on_rw_and_erofs_on_ro(path: &str) {
        let path_rw = path.to_string();
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            let dir = lookup_no_follow(current_task, path_rw.as_str()).expect("proc dir");
            assert_matches!(
                dir.check_access(current_task, AccessCheck::for_access(Access::WRITE)),
                Err(e) if e == errno!(EACCES)
            );
            assert_matches!(
                dir.check_access(current_task, AccessCheck::for_internal(Access::WRITE)),
                Err(e) if e == errno!(EROFS)
            );
        })
        .await;

        let path_ro = path.to_string();
        let ro_options = FileSystemOptions { flags: FileSystemFlags::RDONLY, ..Default::default() };
        spawn_kernel_with_procfs_and_options(
            KernelFeatures::default(),
            ro_options,
            async move |current_task| {
                current_task.set_creds(Credentials::with_ids(1000, 1000));
                let dir = lookup_no_follow(current_task, path_ro.as_str()).expect("proc dir");
                assert_matches!(
                    dir.check_access(current_task, AccessCheck::for_access(Access::WRITE)),
                    Err(e) if e == errno!(EROFS)
                );
            },
        )
        .await;
    }

    #[derive(Clone, Copy)]
    enum CallerLock {
        TaskCreds,
        OverlayFsState,
        DirEntryChildrenRecursive,
        FsNodeInfoRecursive,
    }

    fn with_caller_lock<R>(
        current_task: &CurrentTask,
        lock: CallerLock,
        f: impl FnOnce() -> R,
    ) -> R {
        match lock {
            CallerLock::TaskCreds => {
                let _guard = current_task.write_creds().expect("write current creds");
                f()
            }
            CallerLock::OverlayFsState => {
                let lock = LockDepRwLock::<(), OverlayFsStateLock>::new(());
                let _guard = lock.write();
                f()
            }
            CallerLock::DirEntryChildrenRecursive => {
                let lock = LockDepRwLock::<(), DirEntryChildrenRecursiveLevel>::new(());
                let _guard = lock.write();
                f()
            }
            CallerLock::FsNodeInfoRecursive => {
                let lock = LockDepRwLock::<(), FsNodeInfoRecursiveLevel>::new(());
                let _guard = lock.write();
                f()
            }
        }
    }

    #[test_case(CallerLock::TaskCreds)]
    #[test_case(CallerLock::OverlayFsState)]
    #[test_case(CallerLock::DirEntryChildrenRecursive)]
    #[test_case(CallerLock::FsNodeInfoRecursive)]
    #[::fuchsia::test]
    async fn test_ptrace_checked_node_defers_mm_drop(caller_lock: CallerLock) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let (info_tx, info_rx) = std::sync::mpsc::channel();
            let (exit_tx, exit_rx) = std::sync::mpsc::channel::<()>();
            let (exited_tx, exited_rx) = std::sync::mpsc::channel::<()>();
            let (target_thread, target_req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |helper: &CurrentTask| {
                    let target = create_task(&helper.kernel(), "ptrace_defer_target");
                    let mapped_file = new_memfd(
                        &target,
                        b"ptrace_defer_memfd".into(),
                        SealFlags::empty(),
                        OpenFlags::RDWR,
                    )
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
                    std::mem::drop(mapped_file);
                    AioContext::create(&target, 16).expect("create aio context");
                    let target_pid = target.get_pid();
                    let weak_mm = Arc::downgrade(target.mm().unwrap());
                    info_tx.send((target_pid, weak_mm)).expect("send target info");
                    exit_rx.recv().expect("wait for exit signal");
                    std::mem::drop(target);
                    exited_tx.send(()).expect("signal target exited");
                })
                .build_with_async_result();
            current_task.kernel().kthreads.spawner().spawn_from_request(target_req);

            let (target_pid, weak_mm) = info_rx.recv().expect("recv target info");
            let maps_node = lookup_no_follow(current_task, &format!("/proc/{target_pid}/maps"))
                .expect("lookup maps");

            let maps_file = with_caller_lock(current_task, caller_lock, || {
                let file = maps_node
                    .entry
                    .open_anonymous(current_task, OpenFlags::RDONLY)
                    .expect("open maps under held caller lock");
                // Have the target exit on its thread while we still hold the caller lock.
                exit_tx.send(()).expect("signal target exit");
                exited_rx.recv().expect("wait for target exit");
                assert_eq!(
                    weak_mm.strong_count(),
                    1,
                    "PtraceCheckedNode must defer dropping Arc<MemoryManager> until Unlocked"
                );
                file
            });
            target_thread.await.expect("join target thread");
            assert!(
                weak_mm.upgrade().is_some(),
                "deferred drop should keep MemoryManager alive until trigger_delayed_releaser"
            );

            current_task.trigger_delayed_releaser();
            assert!(weak_mm.upgrade().is_none());

            let mut buf = VecOutputBuffer::new(4096);
            let bytes = maps_file.read(current_task, &mut buf).expect("read maps after exit");
            assert_eq!(bytes, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_procfs_mm_files_ignore_torn_down_mm() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let mut child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.get_pid();
            let addr = map_memory_anywhere(&child, *PAGE_SIZE);
            child.mm().expect("child mm").write_memory(addr, b"hello").expect("write child memory");
            let old_weak_mm = Arc::downgrade(child.mm().expect("child mm"));
            let pagemap_offset = (addr.ptr() / (*PAGE_SIZE as usize)) * std::mem::size_of::<u64>();

            let open_entry = |name: &str, flags: OpenFlags| {
                current_task
                    .open_file(format!("/proc/{child_pid}/{name}").as_str().into(), flags)
                    .expect("open proc entry")
            };

            let maps_fd = open_entry("maps", OpenFlags::RDONLY);
            let smaps_fd = open_entry("smaps", OpenFlags::RDONLY);
            let smaps_rollup_fd = open_entry("smaps_rollup", OpenFlags::RDONLY);
            let pagemap_fd = open_entry("pagemap", OpenFlags::RDONLY);
            let mem_fd = open_entry("mem", OpenFlags::RDWR);

            // Confirm pre-exec pagemap and mem reads observe the mapped page.
            let mut pre_pagemap = VecOutputBuffer::new(std::mem::size_of::<u64>());
            assert_eq!(
                pagemap_fd
                    .read_at(current_task, pagemap_offset, &mut pre_pagemap)
                    .expect("pre-exec pagemap read"),
                std::mem::size_of::<u64>()
            );
            assert_ne!(u64::from_ne_bytes(pre_pagemap.data().try_into().unwrap()), 0);
            let mut pre_mem = VecOutputBuffer::new(5);
            assert_eq!(
                mem_fd.read_at(current_task, addr.ptr(), &mut pre_mem).expect("pre-exec mem read"),
                5
            );
            assert_eq!(pre_mem.data(), b"hello");
            // Unmapped reads/writes on a live `mm` still return `EIO`.
            let mut unmapped_read = VecOutputBuffer::new(5);
            assert_eq!(mem_fd.read_at(current_task, 0, &mut unmapped_read), error!(EIO));
            let mut unmapped_write = VecInputBuffer::new(b"world");
            assert_eq!(mem_fd.write_at(current_task, 0, &mut unmapped_write), error!(EIO));

            // Tear down `old_mm` via `MemoryManager::exec()` while keeping `old_mappings` alive
            // and before swapping `child`'s `running_state.mm`.
            let exe_node = child.lookup_path_from_root("/".into()).expect("lookup root");
            let mut old_mappings = None;
            let new_mm = MemoryManager::exec(
                child.thread_group().root_vmar.unowned(),
                child.mm().ok().cloned(),
                exe_node,
                &mut old_mappings,
            )
            .expect("MemoryManager::exec");
            assert!(old_mappings.is_some());
            assert!(old_weak_mm.upgrade().is_some_and(|mm| mm.is_torn_down()));

            // Pre-exec FDs must ignore the torn-down `old_mm` even while `old_mappings` keeps it
            // alive: `maps`/`smaps`/`pagemap`/`mem` return EOF (`Ok(0)`) instead of zero-filled
            // entries or `EIO`, and `smaps_rollup` returns `ESRCH` instead of zeroed stats.
            let mut buf = VecOutputBuffer::new(4096);
            assert_eq!(maps_fd.read(current_task, &mut buf).expect("maps read"), 0);
            assert_eq!(smaps_fd.read(current_task, &mut buf).expect("smaps read"), 0);
            assert_eq!(smaps_rollup_fd.read(current_task, &mut buf), error!(ESRCH));

            let mut pagemap_buf = VecOutputBuffer::new(std::mem::size_of::<u64>());
            assert_eq!(
                pagemap_fd
                    .read_at(current_task, pagemap_offset, &mut pagemap_buf)
                    .expect("single-page pagemap read on torn-down mm"),
                0
            );
            let mut multi_pagemap_buf = VecOutputBuffer::new(2 * std::mem::size_of::<u64>());
            assert_eq!(
                pagemap_fd
                    .read_at(current_task, pagemap_offset, &mut multi_pagemap_buf)
                    .expect("multi-page pagemap read on torn-down mm"),
                0
            );
            let mut mem_read_buf = VecOutputBuffer::new(5);
            assert_eq!(
                mem_fd
                    .read_at(current_task, addr.ptr(), &mut mem_read_buf)
                    .expect("mem read on torn-down mm"),
                0
            );
            let mut mem_write_buf = VecInputBuffer::new(b"world");
            assert_eq!(
                mem_fd
                    .write_at(current_task, addr.ptr(), &mut mem_write_buf)
                    .expect("mem write on torn-down mm"),
                0
            );

            // Opening fresh FDs during the pre-swap window (while `running_state.mm` still holds
            // the torn-down `old_mm`) must also ignore `old_mm`.
            let fresh_rollup = open_entry("smaps_rollup", OpenFlags::RDONLY);
            let fresh_pagemap = open_entry("pagemap", OpenFlags::RDONLY);
            let fresh_mem = open_entry("mem", OpenFlags::RDWR);
            assert_eq!(fresh_rollup.read(current_task, &mut buf), error!(ESRCH));
            assert_eq!(
                fresh_pagemap
                    .read_at(current_task, pagemap_offset, &mut pagemap_buf)
                    .expect("fresh pagemap read"),
                0
            );
            let mut fresh_write_buf = VecInputBuffer::new(b"world");
            assert_eq!(
                fresh_mem
                    .write_at(current_task, addr.ptr(), &mut fresh_write_buf)
                    .expect("fresh mem write"),
                0
            );

            child.set_mm_for_test(new_mm);
            std::mem::drop(old_mappings);
            current_task.trigger_delayed_releaser();
            assert!(old_weak_mm.upgrade().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_oom_score_adj_and_oom_adj_thread_group_sync() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let leader = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let worker =
                leader.clone_task_for_test((CLONE_THREAD | CLONE_SIGHAND | CLONE_VM) as u64, None);
            let pid = leader.get_pid();
            let tid = worker.get_tid();

            let pid_score_file = current_task
                .open_file(format!("/proc/{pid}/oom_score_adj").as_str().into(), OpenFlags::RDWR)
                .expect("open /proc/<pid>/oom_score_adj");
            let tid_score_file = current_task
                .open_file(
                    format!("/proc/{pid}/task/{tid}/oom_score_adj").as_str().into(),
                    OpenFlags::RDWR,
                )
                .expect("open /proc/<pid>/task/<tid>/oom_score_adj");
            let pid_adj_file = current_task
                .open_file(format!("/proc/{pid}/oom_adj").as_str().into(), OpenFlags::RDWR)
                .expect("open /proc/<pid>/oom_adj");

            let read_str = |file: &FileHandle| {
                let mut buf = VecOutputBuffer::new(64);
                let n = file.read_at(current_task, 0, &mut buf).expect("read file");
                String::from_utf8(buf.data()[..n].to_vec()).expect("utf8")
            };

            // Verify /proc/<pid>/oom_score_adj and /proc/<pid>/task/<tid>/oom_score_adj both
            // reflect ThreadGroup::oom_score_adj.
            leader.thread_group().write().oom_score_adj = 200;
            assert_eq!(read_str(&pid_score_file), "200\n");
            assert_eq!(read_str(&tid_score_file), "200\n");

            // Writing via /proc/<pid>/task/<tid>/oom_score_adj updates ThreadGroup state.
            tid_score_file
                .write_at(current_task, 0, &mut VecInputBuffer::new(b"500\n"))
                .expect("write 500 via tid");
            assert_eq!(leader.thread_group().read().oom_score_adj, 500);
            assert_eq!(read_str(&pid_score_file), "500\n");
            assert_eq!(read_str(&pid_adj_file), "8\n");

            // Verify .min(OOM_ADJUST_MAX) clamp on high oom_score_adj (999 * 17 / 1000 = 16 -> 15)
            // and -999 readback (-999 * 17 / 1000 = -16, distinct from OOM_DISABLE = -17).
            for (score_bytes, expected_adj) in [(b"999\n".as_slice(), "15\n"), (b"-999\n", "-16\n")]
            {
                pid_score_file
                    .write_at(current_task, 0, &mut VecInputBuffer::new(score_bytes))
                    .expect("write oom_score_adj");
                assert_eq!(read_str(&pid_adj_file), expected_adj);
            }

            // Verify proc_pid_oom_score_adj(5) / linux/oom.h (-OOM_DISABLE = 17) scaling on
            // oom_adj writes and reads.
            for (adj_str, expected_score, expected_readback) in [
                (b"-17\n".as_slice(), -1000i16, "-17\n"),
                (b"-16\n".as_slice(), -941i16, "-15\n"),
                (b"-8\n".as_slice(), -470i16, "-7\n"),
                (b"0\n".as_slice(), 0i16, "0\n"),
                (b"8\n".as_slice(), 470i16, "7\n"),
                (b"15\n".as_slice(), 1000i16, "15\n"),
            ] {
                pid_adj_file
                    .write_at(current_task, 0, &mut VecInputBuffer::new(adj_str))
                    .expect("write oom_adj");
                assert_eq!(leader.thread_group().read().oom_score_adj, expected_score);
                assert_eq!(read_str(&pid_adj_file), expected_readback);
            }

            // Out-of-range inputs return EINVAL.
            for bad_score in [b"-1001\n".as_slice(), b"1001\n".as_slice()] {
                assert_eq!(
                    pid_score_file.write_at(current_task, 0, &mut VecInputBuffer::new(bad_score)),
                    error!(EINVAL)
                );
            }
            for bad_adj in [b"-18\n".as_slice(), b"16\n".as_slice()] {
                assert_eq!(
                    pid_adj_file.write_at(current_task, 0, &mut VecInputBuffer::new(bad_adj)),
                    error!(EINVAL)
                );
            }

            drop(worker);
            leader.thread_group().kill(ExitStatus::Exit(0), None);
            drop(leader);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_oom_score_adj_cap_sys_resource_required_only_when_lowering() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let unpriv = current_task.clone_task_for_test(0, Some(SIGCHLD));
            unpriv.set_creds(Credentials::with_ids(1000, 1000));
            let pid = unpriv.get_pid();

            let score_file = unpriv
                .open_file(format!("/proc/{pid}/oom_score_adj").as_str().into(), OpenFlags::RDWR)
                .expect("unpriv open own oom_score_adj");
            let adj_file = unpriv
                .open_file(format!("/proc/{pid}/oom_adj").as_str().into(), OpenFlags::RDWR)
                .expect("unpriv open own oom_adj");

            // Privileged caller sets oom_score_adj = 200, updating oom_score_adj_min = 200.
            score_file
                .write_at(current_task, 0, &mut VecInputBuffer::new(b"200\n"))
                .expect("privileged set 200");
            assert_eq!(unpriv.thread_group().read().oom_score_adj, 200);
            assert_eq!(unpriv.thread_group().read().oom_score_adj_min, 200);

            // Unprivileged caller can raise 200 -> 500 -> 800, re-write 800 -> 800, and lower
            // back down to the oom_score_adj_min floor (800 -> 500 -> 200) via oom_score_adj.
            score_file
                .write_at(&unpriv, 0, &mut VecInputBuffer::new(b"500\n"))
                .expect("raise 200 -> 500");
            score_file
                .write_at(&unpriv, 0, &mut VecInputBuffer::new(b"800\n"))
                .expect("raise 500 -> 800");
            score_file
                .write_at(&unpriv, 0, &mut VecInputBuffer::new(b"800\n"))
                .expect("rewrite 800 -> 800");
            assert_eq!(unpriv.thread_group().read().oom_score_adj, 800);
            assert_eq!(unpriv.thread_group().read().oom_score_adj_min, 200);

            score_file
                .write_at(&unpriv, 0, &mut VecInputBuffer::new(b"500\n"))
                .expect("lower self-raised 800 -> 500 above oom_score_adj_min");
            assert_eq!(unpriv.thread_group().read().oom_score_adj, 500);

            // Legacy /proc/<pid>/oom_adj still compares against current oom_score_adj (500):
            // writing 8 (scaled 470 < 500) fails with EACCES even though 470 >= oom_score_adj_min.
            assert_eq!(
                adj_file.write_at(&unpriv, 0, &mut VecInputBuffer::new(b"8\n")),
                error!(EACCES)
            );

            // Lowering to the exact floor (200) via oom_score_adj succeeds, but below the floor
            // (199 or 0) fails with EACCES.
            score_file
                .write_at(&unpriv, 0, &mut VecInputBuffer::new(b"200\n"))
                .expect("lower to oom_score_adj_min floor 200");
            assert_eq!(
                score_file.write_at(&unpriv, 0, &mut VecInputBuffer::new(b"199\n")),
                error!(EACCES)
            );
            assert_eq!(
                score_file.write_at(&unpriv, 0, &mut VecInputBuffer::new(b"0\n")),
                error!(EACCES)
            );
            assert_eq!(unpriv.thread_group().read().oom_score_adj, 200);

            // Privileged caller (current_task with CAP_SYS_RESOURCE) can lower to -500 and
            // updates oom_score_adj_min accordingly.
            score_file
                .write_at(current_task, 0, &mut VecInputBuffer::new(b"-500\n"))
                .expect("CAP_SYS_RESOURCE lowers to -500");
            assert_eq!(unpriv.thread_group().read().oom_score_adj, -500);
            assert_eq!(unpriv.thread_group().read().oom_score_adj_min, -500);

            // Privileged writes via legacy /proc/<pid>/oom_adj never modify oom_score_adj_min,
            // whether lowering below or raising above the current floor.
            adj_file
                .write_at(current_task, 0, &mut VecInputBuffer::new(b"-17\n"))
                .expect("CAP_SYS_RESOURCE lowers via oom_adj");
            assert_eq!(unpriv.thread_group().read().oom_score_adj, -1000);
            assert_eq!(unpriv.thread_group().read().oom_score_adj_min, -500);

            adj_file
                .write_at(current_task, 0, &mut VecInputBuffer::new(b"0\n"))
                .expect("raise via oom_adj");
            assert_eq!(unpriv.thread_group().read().oom_score_adj, 0);
            assert_eq!(unpriv.thread_group().read().oom_score_adj_min, -500);

            unpriv.thread_group().kill(ExitStatus::Exit(0), None);
            drop(unpriv);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_oom_score_adj_and_oom_adj_preserved_for_zombie_until_reaped() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let mut parent = create_task(current_task.kernel(), "zombie_parent");
            let child = parent.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.get_pid();

            let score_path = format!("/proc/{child_pid}/oom_score_adj");
            let adj_path = format!("/proc/{child_pid}/oom_adj");
            let score_file = current_task
                .open_file(score_path.as_str().into(), OpenFlags::RDWR)
                .expect("open child oom_score_adj");
            score_file
                .write_at(current_task, 0, &mut VecInputBuffer::new(b"-500\n"))
                .expect("write -500");
            drop(score_file);

            // Drop child so it exits and remains an unreaped ProcessEntry::Zombie under `parent`.
            drop(child);
            assert_eq!(parent.thread_group().read().zombie_children.len(), 1);

            let zombie_score_file = current_task
                .open_file(score_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open unreaped zombie oom_score_adj");
            let zombie_adj_file = current_task
                .open_file(adj_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open unreaped zombie oom_adj");

            let mut buf = VecOutputBuffer::new(64);
            let n = zombie_score_file
                .read_at(current_task, 0, &mut buf)
                .expect("read unreaped zombie oom_score_adj");
            assert_eq!(&buf.data()[..n], b"-500\n");

            let mut adj_buf = VecOutputBuffer::new(64);
            let adj_n = zombie_adj_file
                .read_at(current_task, 0, &mut adj_buf)
                .expect("read unreaped zombie oom_adj");
            assert_eq!(&adj_buf.data()[..adj_n], b"-8\n");

            // Reaping the zombie removes it from PidTable.
            let selector =
                ProcessSelector::Pid(parent.kernel().pids.get(child_pid).expect("child pid"));
            let options = WaitingOptions::new_for_wait4(0).expect("WaitingOptions");
            let reaped = wait_on_pid(&mut parent, &selector, &options)
                .expect("wait_on_pid")
                .expect("reaped child");
            assert_eq!(reaped.pid.id, child_pid);
            let mut reaped_buf = VecOutputBuffer::new(64);
            assert_eq!(zombie_score_file.read_at(current_task, 0, &mut reaped_buf), error!(ESRCH));
            assert_eq!(zombie_adj_file.read_at(current_task, 0, &mut reaped_buf), error!(ESRCH));
            assert_matches!(
                current_task.open_file(score_path.as_str().into(), OpenFlags::RDONLY),
                Err(e) if e == errno!(ENOENT)
            );

            parent.thread_group().kill(ExitStatus::Exit(0), None);
            drop(parent);
        })
        .await;
    }

    #[test_case(1001, false, DumpPolicy::User, Err(errno!(EACCES)); "different_user_denied")]
    #[test_case(1001, true, DumpPolicy::User, Ok(()); "different_user_with_cap_sys_ptrace")]
    #[test_case(1000, false, DumpPolicy::User, Ok(()); "same_user_dumpable")]
    #[test_case(1000, false, DumpPolicy::Disable, Err(errno!(EACCES)); "same_user_nondumpable")]
    #[::fuchsia::test]
    async fn test_fdinfo_file_ptrace_access(
        caller_uid: uid_t,
        has_cap_sys_ptrace: bool,
        dumpable: DumpPolicy,
        expected: Result<(), Errno>,
    ) {
        spawn_kernel_with_cached_procfs(async move |current_task| {
            let target_task = create_task(current_task.kernel(), "fdinfo_target");
            target_task.set_creds(Credentials::with_ids(1000, 1000));
            target_task.mm().expect("mm").dumpable.store(dumpable);
            let fd = add_test_fd(&target_task, OpenFlags::RDONLY);
            let path = format!("/proc/{}/fdinfo/{}", target_task.get_pid(), fd.raw());

            // Cache the fdinfo DirEntry via a privileged lookup first.
            assert_cached_lookup(current_task, &path);

            let mut creds = Credentials::with_ids(caller_uid, caller_uid);
            if has_cap_sys_ptrace {
                creds.cap_permitted |= CAP_SYS_PTRACE;
                creds.cap_effective |= CAP_SYS_PTRACE;
            }
            current_task.set_creds(creds);
            assert_eq!(
                current_task.open_file(path.as_str().into(), OpenFlags::RDONLY).map(|_| ()),
                expected
            );

            target_task.write().set_exiting(ExitStatus::Exit(0));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fdinfo_file_nondumpable_self_allowed() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            current_task.mm().expect("mm").dumpable.store(DumpPolicy::Disable);
            let fd = add_test_fd(current_task, OpenFlags::RDONLY);
            let path = format!("/proc/self/fdinfo/{}", fd.raw());
            assert_matches!(current_task.open_file(path.as_str().into(), OpenFlags::RDONLY), Ok(_));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ptrace_checked_node_rejects_chmod() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.get_pid();

            for entry_name in ["environ", "auxv", "maps", "smaps", "smaps_rollup", "mem", "pagemap"]
            {
                let path = format!("/proc/{child_pid}/{entry_name}");
                let node_ns = lookup_no_follow(current_task, &path).expect("lookup entry");
                let initial_mode = node_ns.entry.node.info().mode;
                let initial_ctime = node_ns.entry.node.info().time_status_change;
                for mode in [mode!(IFREG, 0o555), initial_mode] {
                    assert_matches!(
                        node_ns.entry.node.chmod(current_task, &node_ns.mount, mode),
                        Err(e) if e == errno!(EPERM)
                    );
                    assert_eq!(node_ns.entry.node.info().mode, initial_mode);
                    assert_eq!(node_ns.entry.node.info().time_status_change, initial_ctime);
                }

                // Direct `update_attributes` calls without `FsNode::chmod()` must also be rejected
                // by `PtraceCheckedNode::update_attributes()`.
                assert_matches!(
                    node_ns.entry.node.update_attributes(
                        current_task,
                        FsNodeAttrFlags::empty(),
                        |info| {
                            info.chmod(mode!(IFREG, 0o555));
                            Ok(())
                        },
                    ),
                    Err(e) if e == errno!(EPERM)
                );
                assert_eq!(node_ns.entry.node.info().mode, initial_mode);

                // Non-mode updates (chown and timestamp updates) bypass the no-op early return
                // and must succeed through `PtraceCheckedNode::update_attributes()`.
                assert_eq!(
                    node_ns.entry.node.chown(current_task, &node_ns.mount, Some(1000), Some(1000)),
                    Ok(())
                );
                assert_eq!(node_ns.entry.node.info().uid, 1000);
                assert_eq!(node_ns.entry.node.info().gid, 1000);

                let atime = zx::Instant::from_nanos(12_345_000_000_000);
                let mtime = zx::Instant::from_nanos(67_890_000_000_000);
                assert_eq!(
                    node_ns.entry.node.update_atime_mtime(
                        current_task,
                        &node_ns.mount,
                        TimeUpdateType::Time(atime),
                        TimeUpdateType::Time(mtime),
                    ),
                    Ok(())
                );
                assert_eq!(node_ns.entry.node.info().time_access, atime);
                assert_eq!(node_ns.entry.node.info().time_modify, mtime);

                if entry_name == "mem" {
                    assert_eq!(
                        node_ns.entry.node.truncate(current_task, &node_ns.mount, 0),
                        Ok(())
                    );
                }
            }
        })
        .await;
    }

    #[test_case("environ")]
    #[test_case("auxv")]
    #[::fuchsia::test]
    async fn test_environ_and_auxv_pin_mm_across_exec(entry_name: &'static str) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let mut child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.get_pid();
            let child_tid = child.get_tid();

            let set_entry_bytes = |task: &CurrentTask, bytes: &[u8]| {
                let addr = map_memory_anywhere(task, *PAGE_SIZE);
                let mm = task.mm().expect("task mm");
                mm.write_memory(addr, bytes).expect("write entry bytes");
                let mut mm_state = mm.state.write();
                let end = (addr + bytes.len()).expect("entry end");
                match entry_name {
                    "environ" => {
                        mm_state.environ_start = addr;
                        mm_state.environ_end = end;
                    }
                    "auxv" => {
                        mm_state.auxv_start = addr;
                        mm_state.auxv_end = end;
                    }
                    _ => unreachable!(),
                }
            };

            let read_all = |file: &FileHandle| -> Vec<u8> {
                let mut buf = VecOutputBuffer::new(256);
                let n = file.read(current_task, &mut buf).expect("read file");
                buf.data()[..n].to_vec()
            };

            let pre_bytes = b"PRE_EXEC_DATA=1\0";
            let post_bytes = b"POST_EXEC_DATA=2\0";
            set_entry_bytes(&child, pre_bytes);

            let pid_path = format!("/proc/{child_pid}/{entry_name}");
            let tid_path = format!("/proc/{child_pid}/task/{child_tid}/{entry_name}");

            let pinned_file = current_task
                .open_file(pid_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open pinned");
            let unread_file = current_task
                .open_file(pid_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open unread");
            let reread_file = current_task
                .open_file(pid_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open reread");
            let tid_file = current_task
                .open_file(tid_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open tid");

            // Reading before exec returns the pre-exec data.
            assert_eq!(read_all(&reread_file), pre_bytes);

            // Replace the child's MemoryManager to simulate execve().
            let old_weak_mm = Arc::downgrade(child.mm().expect("child mm"));
            let exe_node = child.lookup_path_from_root("/".into()).expect("lookup root");
            let mut old_mappings = None;
            let new_mm = MemoryManager::exec(
                child.thread_group().root_vmar.unowned(),
                child.mm().ok().cloned(),
                exe_node,
                &mut old_mappings,
            )
            .expect("exec child mm");
            child.set_mm_for_test(new_mm);
            set_entry_bytes(&child, post_bytes);

            // While `old_mappings` still holds a strong `Arc<MemoryManager>` for the pre-exec
            // address space (which `MemoryManager::exec()` has already marked torn down),
            // `MmRangeFile::generate()` must ignore the torn-down `MemoryManager` and return EOF
            // rather than `EFAULT` or post-exec data.
            assert!(old_mappings.is_some());
            assert!(old_weak_mm.upgrade().is_some_and(|mm| mm.is_torn_down()));
            assert!(MemoryManager::upgrade_live(&old_weak_mm).is_none());
            {
                let old_mm = old_weak_mm.upgrade().expect("old_mm alive via old_mappings");
                let range_fn: fn(&MemoryManagerState) -> (UserAddress, UserAddress) =
                    match entry_name {
                        "environ" => |state| (state.environ_start, state.environ_end),
                        "auxv" => |state| (state.auxv_start, state.auxv_end),
                        _ => unreachable!(),
                    };
                let mut sink = DynamicFileBuf::default();
                fill_buf_from_mm_range(&old_mm, range_fn, &mut sink)
                    .expect("fill_buf_from_mm_range on torn-down mm");
                assert!(sink.is_empty());
            }
            assert!(read_all(&pinned_file).is_empty());

            drop(old_mappings);
            current_task.trigger_delayed_releaser();
            assert!(old_weak_mm.upgrade().is_none());

            // Pre-exec FDs must still return EOF and never expose post-exec data after
            // `old_mappings` is dropped. (`reread_file` has a non-zero offset from its pre-exec
            // read, so `seek(0)` resets its `DynamicFileState` and re-invokes `generate()`.)
            assert!(read_all(&unread_file).is_empty());
            reread_file.seek(current_task, SeekTarget::Set(0)).expect("seek reread");
            assert!(read_all(&reread_file).is_empty());
            assert!(read_all(&tid_file).is_empty());

            // Freshly opened FDs see the post-exec data; hold separate FDs for zombie and reaped
            // checks so each zero-byte read invokes `MmRangeFile::generate()`.
            let post_file = current_task
                .open_file(pid_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open post-exec");
            assert_eq!(read_all(&post_file), post_bytes);
            let zombie_file = current_task
                .open_file(pid_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open zombie");
            let reaped_file = current_task
                .open_file(pid_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open reaped");

            // An open `/proc/<pid>/task/<worker_tid>/{environ,auxv}` FD must stay readable after
            // `<worker_tid>` exits as long as the thread group's `MemoryManager` is still alive.
            let worker =
                child.clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            let worker_tid = worker.get_tid();
            let worker_tid_path = format!("/proc/{child_pid}/task/{worker_tid}/{entry_name}");
            let worker_file = current_task
                .open_file(worker_tid_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open worker tid");
            assert_eq!(read_all(&worker_file), post_bytes);
            worker.write().set_exiting(ExitStatus::Exit(0));
            drop(worker);
            worker_file.seek(current_task, SeekTarget::Set(0)).expect("seek after worker exit");
            assert_eq!(read_all(&worker_file), post_bytes);

            // Dropping `child` releases its `post_mm` reference and drains the current thread's
            // delayed releaser in `CurrentTask::release()`, allowing `post_mm` to drop before
            // asserting that unreaped zombie and reaped FDs observe EOF.
            let post_weak_mm = Arc::downgrade(child.mm().expect("post mm"));
            drop(child);
            current_task.trigger_delayed_releaser();
            assert!(post_weak_mm.upgrade().is_none());
            assert!(read_all(&zombie_file).is_empty());
            post_file.seek(current_task, SeekTarget::Set(0)).expect("seek zombie");
            assert!(read_all(&post_file).is_empty());
            worker_file.seek(current_task, SeekTarget::Set(0)).expect("seek worker zombie");
            assert!(read_all(&worker_file).is_empty());

            {
                let mut pids = current_task.kernel().pids.lock();
                for zombie in current_task.thread_group().write().zombie_children.drain(..) {
                    zombie.release(&mut pids);
                }
            }
            assert!(read_all(&reaped_file).is_empty());
        })
        .await;
    }

    #[test_case("environ")]
    #[test_case("auxv")]
    #[test_case("cmdline")]
    #[::fuchsia::test]
    async fn test_mm_range_and_cmdline_unmapped_or_empty_range_returns_eof(
        entry_name: &'static str,
    ) {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.get_pid();
            let addr = map_memory_anywhere(&child, *PAGE_SIZE);
            let bytes = match entry_name {
                "environ" => b"UNMAP_ENV=1\0".as_slice(),
                "auxv" => b"UNMAP_AUXV_DATA\0".as_slice(),
                "cmdline" => b"arg0\0arg1\0".as_slice(),
                _ => unreachable!(),
            };
            let mm = child.mm().expect("child mm").clone();
            mm.write_memory(addr, bytes).expect("write entry bytes");
            let end = (addr + bytes.len()).expect("entry end");
            {
                let mut mm_state = mm.state.write();
                match entry_name {
                    "environ" => {
                        mm_state.environ_start = addr;
                        mm_state.environ_end = end;
                    }
                    "auxv" => {
                        mm_state.auxv_start = addr;
                        mm_state.auxv_end = end;
                    }
                    "cmdline" => {
                        mm_state.argv_start = addr;
                        mm_state.argv_end = end;
                    }
                    _ => unreachable!(),
                }
            }

            // Zero-length and inverted ranges return `Ok(())` without reading user memory.
            let mut empty_sink = DynamicFileBuf::default();
            fill_buf_from_mm_range(&mm, |_| (addr, addr), &mut empty_sink).expect("zero-len range");
            assert!(empty_sink.is_empty());
            fill_buf_from_mm_range(&mm, |_| (end, addr), &mut empty_sink).expect("inverted range");
            assert!(empty_sink.is_empty());

            let path = format!("/proc/{child_pid}/{entry_name}");
            let fd = current_task.open_file(path.as_str().into(), OpenFlags::RDONLY).expect("open");
            let mut buf = VecOutputBuffer::new(256);
            let n = fd.read(current_task, &mut buf).expect("read before unmap");
            assert_eq!(&buf.data()[..n], bytes);

            // Unmap the backing page while the `MemoryManager` stays live and verify both direct
            // `fill_buf_from_mm_range()` calls and procfs reads return `Ok(())` / EOF.
            mm.unmap(addr, *PAGE_SIZE as usize).expect("unmap page");

            let mut unmapped_sink = DynamicFileBuf::default();
            fill_buf_from_mm_range(&mm, |_| (addr, end), &mut unmapped_sink)
                .expect("unmapped range returns Ok(())");
            assert!(unmapped_sink.is_empty());

            fd.seek(current_task, SeekTarget::Set(0)).expect("seek after unmap");
            let mut after_buf = VecOutputBuffer::new(256);
            assert_eq!(fd.read(current_task, &mut after_buf).expect("read after unmap"), 0);

            let fresh_fd = current_task
                .open_file(path.as_str().into(), OpenFlags::RDONLY)
                .expect("open after unmap");
            assert_eq!(fresh_fd.read(current_task, &mut after_buf).expect("fresh read"), 0);

            current_task.trigger_delayed_releaser();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_cmdline_and_mm_range_ignore_torn_down_mm_and_defer_drop() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let mut child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let child_pid = child.get_pid();

            let set_argv = |task: &CurrentTask, bytes: &[u8]| {
                let addr = map_memory_anywhere(task, *PAGE_SIZE);
                let mm = task.mm().expect("task mm");
                mm.write_memory(addr, bytes).expect("write argv");
                let mut mm_state = mm.state.write();
                mm_state.argv_start = addr;
                mm_state.argv_end = (addr + bytes.len()).expect("argv end");
            };

            let read_all = |file: &FileHandle| -> Vec<u8> {
                let mut buf = VecOutputBuffer::new(256);
                let n = file.read(current_task, &mut buf).expect("read file");
                buf.data()[..n].to_vec()
            };

            set_argv(&child, b"pre_arg0\0");
            let cmdline_path = format!("/proc/{child_pid}/cmdline");
            let cmdline_file = current_task
                .open_file(cmdline_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open cmdline");
            assert_eq!(read_all(&cmdline_file), b"pre_arg0\0");
            let unread_cmdline_file = current_task
                .open_file(cmdline_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open unread cmdline");

            // Tear down `old_mm` via `MemoryManager::exec()` while `child` still references it
            // in `running_state.mm`: `CmdlineFile::generate()` must re-check `mm.is_torn_down()`
            // under `mm.state.read()` and return EOF.
            let old_weak_mm = Arc::downgrade(child.mm().expect("old mm"));
            let exe_node = child.lookup_path_from_root("/".into()).expect("lookup root");
            let mut old_mappings = None;
            let new_mm = MemoryManager::exec(
                child.thread_group().root_vmar.unowned(),
                child.mm().ok().cloned(),
                exe_node,
                &mut old_mappings,
            )
            .expect("exec child mm");
            assert!(old_weak_mm.upgrade().is_some_and(|mm| mm.is_torn_down()));
            cmdline_file.seek(current_task, SeekTarget::Set(0)).expect("seek cmdline torn down");
            assert!(read_all(&cmdline_file).is_empty());
            assert!(read_all(&unread_cmdline_file).is_empty());

            child.set_mm_for_test(new_mm);
            drop(old_mappings);
            current_task.trigger_delayed_releaser();
            assert!(old_weak_mm.upgrade().is_none());

            // A freshly opened `/proc/<pid>/cmdline` observes the post-exec `new_mm` `argv`.
            set_argv(&child, b"post_arg0\0");
            let post_cmdline_file = current_task
                .open_file(cmdline_path.as_str().into(), OpenFlags::RDONLY)
                .expect("open post cmdline");
            assert_eq!(read_all(&post_cmdline_file), b"post_arg0\0");
            drop(post_cmdline_file);
            drop(cmdline_file);
            drop(unread_cmdline_file);
            drop(child);

            // Verify reads of `cmdline` and `environ` defer dropping `Arc<MemoryManager>` (and
            // `Arc<Task>` for `cmdline`) via `register_delayed_call` using separate targets,
            // flushing open-time deferred drops before reading so `weak_mm` strictly verifies
            // `generate()`.
            for entry_name in ["cmdline", "environ"] {
                let (info_tx, info_rx) = std::sync::mpsc::channel();
                let (exit_tx, exit_rx) = std::sync::mpsc::channel::<()>();
                let (exited_tx, exited_rx) = std::sync::mpsc::channel::<()>();
                let (target_thread, target_req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |helper: &CurrentTask| {
                        let target =
                            create_task(&helper.kernel(), &format!("defer_mm_{entry_name}"));
                        let addr = map_memory_anywhere(&target, *PAGE_SIZE);
                        let mm = target.mm().expect("target mm");
                        let bytes = match entry_name {
                            "cmdline" => b"defer_arg0\0".as_slice(),
                            "environ" => b"DEFER_ENV=1\0".as_slice(),
                            _ => unreachable!(),
                        };
                        mm.write_memory(addr, bytes).expect("write target entry");
                        let end = (addr + bytes.len()).expect("entry end");
                        {
                            let mut mm_state = mm.state.write();
                            match entry_name {
                                "cmdline" => {
                                    mm_state.argv_start = addr;
                                    mm_state.argv_end = end;
                                }
                                "environ" => {
                                    mm_state.environ_start = addr;
                                    mm_state.environ_end = end;
                                }
                                _ => unreachable!(),
                            }
                        }
                        let init_tg = target
                            .kernel()
                            .pids
                            .get(1)
                            .expect("pid 1")
                            .get_thread_group()
                            .expect("init tg");
                        let target_pid = target.get_pid();
                        let weak_mm = Arc::downgrade(mm);
                        let weak_task = Arc::downgrade(&target.task);
                        info_tx.send((target_pid, weak_mm, weak_task)).expect("send target info");
                        exit_rx.recv().expect("wait for target exit");
                        drop(target);
                        {
                            let mut pids = helper.kernel().pids.lock();
                            for zombie in init_tg.write().zombie_children.drain(..) {
                                zombie.release(&mut pids);
                            }
                        }
                        exited_tx.send(()).expect("signal target exited");
                    })
                    .build_with_async_result();
                current_task.kernel().kthreads.spawner().spawn_from_request(target_req);

                let (target_pid, weak_mm, weak_task) = info_rx.recv().expect("recv target info");
                let file = current_task
                    .open_file(
                        format!("/proc/{target_pid}/{entry_name}").as_str().into(),
                        OpenFlags::RDONLY,
                    )
                    .expect("open target entry");
                // Flush open-time delayed drops (such as `PtraceCheckedNode::create_file_ops`)
                // before reading so `weak_mm` only measures `generate()`'s deferred drop.
                current_task.trigger_delayed_releaser();

                let expected = match entry_name {
                    "cmdline" => b"defer_arg0\0".as_slice(),
                    "environ" => b"DEFER_ENV=1\0".as_slice(),
                    _ => unreachable!(),
                };
                assert_eq!(read_all(&file), expected);
                drop(file);

                exit_tx.send(()).expect("signal target exit");
                exited_rx.recv().expect("wait for target exit");
                target_thread.await.expect("join target thread");

                assert!(
                    weak_mm.upgrade().is_some(),
                    "deferred drop from {entry_name} read should keep MemoryManager alive until trigger_delayed_releaser"
                );
                if entry_name == "cmdline" {
                    assert!(
                        weak_task.upgrade().is_some(),
                        "deferred drop from cmdline read should keep Task alive until trigger_delayed_releaser"
                    );
                }

                current_task.trigger_delayed_releaser();
                assert!(weak_mm.upgrade().is_none());
                assert!(weak_task.upgrade().is_none());
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_proc_pid_control_writes_respect_guard_page_bounds() {
        spawn_kernel_with_procfs(KernelFeatures::default(), async move |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let base = map_memory_anywhere(&current_task, 2 * *PAGE_SIZE);
            let guard = (base + page_size).expect("guard address");
            current_task.mm().expect("task mm").unmap(guard, page_size).expect("unmap guard");

            let open_self = |name: &str| {
                current_task
                    .open_file(format!("/proc/self/{name}").as_bytes().into(), OpenFlags::RDWR)
                    .unwrap_or_else(|e| panic!("open /proc/self/{name}: {e}"))
            };

            // `comm`: 15 bytes immediately before the guard page (ending at the guard-page end)
            // succeeds and returns `count`; `count == 0` at the guard page returns 0 without
            // faulting and clears `comm`.
            let comm_file = open_self("comm");
            let comm_addr = (base + (page_size - MAX_COMM_WRITE_BYTES)).expect("comm addr");
            let comm_len = page_size + MAX_COMM_WRITE_BYTES;
            current_task.write_memory(comm_addr, b"0123456789abcde").expect("write comm");
            let mut comm_input =
                UserBuffersInputBuffer::unified_new_at(&current_task, comm_addr, comm_len)
                    .expect("input");
            assert_eq!(comm_file.write(&current_task, &mut comm_input), Ok(comm_len));
            assert_eq!(comm_input.bytes_read(), comm_len);
            assert_eq!(
                current_task.persistent_info.command_guard().comm_name(),
                b"0123456789abcde"
            );

            let mut empty_comm =
                UserBuffersInputBuffer::unified_new_at(&current_task, guard, 0).expect("input");
            assert_eq!(comm_file.write(&current_task, &mut empty_comm), Ok(0));
            assert_eq!(current_task.persistent_info.command_guard().comm_name(), b"");

            // `timerslack_ns`: 66 bytes immediately before the guard page succeeds and returns
            // `count`; `count == 0` returns `EINVAL`.
            let ts_file = open_self("timerslack_ns");
            let ts_addr = (base + (page_size - MAX_TIMERSLACK_WRITE_BYTES)).expect("ts addr");
            let ts_len = page_size + MAX_TIMERSLACK_WRITE_BYTES;
            current_task.write_memory(ts_addr, &[0u8; MAX_TIMERSLACK_WRITE_BYTES]).expect("zero");
            current_task.write_memory(ts_addr, b"77777\n").expect("write timerslack");
            let mut ts_input =
                UserBuffersInputBuffer::unified_new_at(&current_task, ts_addr, ts_len)
                    .expect("input");
            assert_eq!(ts_file.write(&current_task, &mut ts_input), Ok(ts_len));
            assert_eq!(ts_input.bytes_read(), ts_len);
            assert_eq!(current_task.read().timerslack_ns, 77777);

            let mut empty_ts =
                UserBuffersInputBuffer::unified_new_at(&current_task, guard, 0).expect("input");
            assert_eq!(ts_file.write(&current_task, &mut empty_ts), Err(errno!(EINVAL)));

            // Crossing the guard page within the 66-byte window returns `EFAULT`.
            let ts_short_addr =
                (base + (page_size - (MAX_TIMERSLACK_WRITE_BYTES - 1))).expect("ts short addr");
            let ts_short_len = page_size + MAX_TIMERSLACK_WRITE_BYTES - 1;
            let mut ts_fault =
                UserBuffersInputBuffer::unified_new_at(&current_task, ts_short_addr, ts_short_len)
                    .expect("input");
            assert_eq!(ts_file.write(&current_task, &mut ts_fault), Err(errno!(EFAULT)));
            assert_eq!(ts_fault.bytes_read(), 0);

            // `oom_score_adj` and `oom_adj`: 12 bytes immediately before the guard page succeed
            // returning 12; `count == 0` returns `EINVAL`.
            let oom_addr = (base + (page_size - MAX_OOM_ADJ_WRITE_BYTES)).expect("oom addr");
            let oom_len = page_size + MAX_OOM_ADJ_WRITE_BYTES;
            for (name, payload, expected_score) in
                [("oom_score_adj", b"100\n".as_slice(), 100i16), ("oom_adj", b"0\n".as_slice(), 0)]
            {
                let file = open_self(name);
                current_task.write_memory(oom_addr, &[0u8; MAX_OOM_ADJ_WRITE_BYTES]).expect("zero");
                current_task.write_memory(oom_addr, payload).expect("write oom");
                let mut input =
                    UserBuffersInputBuffer::unified_new_at(&current_task, oom_addr, oom_len)
                        .expect("input");
                assert_eq!(file.write(&current_task, &mut input), Ok(MAX_OOM_ADJ_WRITE_BYTES));
                assert_eq!(input.bytes_read(), MAX_OOM_ADJ_WRITE_BYTES);
                assert_eq!(current_task.thread_group().read().oom_score_adj, expected_score);

                let mut empty =
                    UserBuffersInputBuffer::unified_new_at(&current_task, guard, 0).expect("input");
                assert_eq!(file.write(&current_task, &mut empty), Err(errno!(EINVAL)));

                // Crossing the guard page within the 12-byte window returns `EFAULT`.
                let oom_short_addr =
                    (base + (page_size - (MAX_OOM_ADJ_WRITE_BYTES - 1))).expect("oom short addr");
                let oom_short_len = page_size + MAX_OOM_ADJ_WRITE_BYTES - 1;
                let mut oom_fault = UserBuffersInputBuffer::unified_new_at(
                    &current_task,
                    oom_short_addr,
                    oom_short_len,
                )
                .expect("input");
                assert_eq!(file.write(&current_task, &mut oom_fault), Err(errno!(EFAULT)));
                assert_eq!(oom_fault.bytes_read(), 0);
            }

            // `attr/current`: clamps the read to `PAGE_SIZE` bytes (never `EFAULT` at `base`),
            // while starting at `base + 1` crosses into the guard page and returns `EFAULT`.
            let attr_file = open_self("attr/current");
            let mut attr_input =
                UserBuffersInputBuffer::unified_new_at(&current_task, base, page_size + 1)
                    .expect("input");
            assert_eq!(attr_file.write(&current_task, &mut attr_input), Err(errno!(EINVAL)));
            assert_eq!(attr_input.bytes_read(), page_size);

            let attr_offset = (base + 1usize).expect("offset addr");
            let mut attr_fault =
                UserBuffersInputBuffer::unified_new_at(&current_task, attr_offset, page_size)
                    .expect("input");
            assert_eq!(attr_file.write(&current_task, &mut attr_fault), Err(errno!(EFAULT)));
            assert_eq!(attr_fault.bytes_read(), 0);

            // Cross-task `timerslack_ns` and `comm`: unreadable buffers fail with `EFAULT` before
            // task/permission checks, and rejected valid writes do not drain trailing bytes.
            let unpriv = Credentials::with_ids(1000, 1000);
            let other_task = current_task.clone_task_for_test(0, Some(SIGCHLD));
            other_task.set_creds(unpriv.clone());
            current_task.set_creds(unpriv);
            let other_pid = other_task.get_pid();

            let other_ts = current_task
                .open_file(
                    format!("/proc/{other_pid}/timerslack_ns").as_bytes().into(),
                    OpenFlags::WRONLY,
                )
                .expect("open other timerslack_ns");
            let mut other_ts_fault =
                UserBuffersInputBuffer::unified_new_at(&current_task, ts_short_addr, ts_short_len)
                    .expect("input");
            assert_eq!(other_ts.write(&current_task, &mut other_ts_fault), Err(errno!(EFAULT)));
            assert_eq!(other_ts_fault.bytes_read(), 0);

            let mut other_ts_denied =
                UserBuffersInputBuffer::unified_new_at(&current_task, ts_addr, ts_len)
                    .expect("input");
            assert_eq!(other_ts.write(&current_task, &mut other_ts_denied), Err(errno!(EPERM)));
            assert_eq!(other_ts_denied.bytes_read(), MAX_TIMERSLACK_WRITE_BYTES);
            assert_eq!(other_ts_denied.available(), page_size);

            let other_comm = current_task
                .open_file(format!("/proc/{other_pid}/comm").as_bytes().into(), OpenFlags::WRONLY)
                .expect("open other comm");
            let comm_short_addr =
                (base + (page_size - (MAX_COMM_WRITE_BYTES - 1))).expect("comm short addr");
            let comm_short_len = page_size + MAX_COMM_WRITE_BYTES - 1;
            let mut other_comm_fault = UserBuffersInputBuffer::unified_new_at(
                &current_task,
                comm_short_addr,
                comm_short_len,
            )
            .expect("input");
            assert_eq!(other_comm.write(&current_task, &mut other_comm_fault), Err(errno!(EFAULT)));
            assert_eq!(other_comm_fault.bytes_read(), 0);

            let mut other_comm_denied =
                UserBuffersInputBuffer::unified_new_at(&current_task, comm_addr, comm_len)
                    .expect("input");
            assert_eq!(
                other_comm.write(&current_task, &mut other_comm_denied),
                Err(errno!(EINVAL))
            );
            assert_eq!(other_comm_denied.bytes_read(), MAX_COMM_WRITE_BYTES);
            assert_eq!(other_comm_denied.available(), page_size);
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_walk_budget_rate_and_burst() {
        let mut budget = WalkBudgetCore::new(zx::MonotonicDuration::from_millis(100), 3);
        let t0 = zx::MonotonicInstant::from_nanos(1_000_000_000);

        // Initial burst of 3 permits succeeds; 4th is rejected.
        assert!(budget.try_acquire(t0));
        assert!(budget.try_acquire(t0));
        assert!(budget.try_acquire(t0));
        assert!(!budget.try_acquire(t0));

        // Less than one interval later, still exhausted; after 100 ms, 1 permit refills.
        assert!(!budget.try_acquire(t0 + zx::MonotonicDuration::from_millis(50)));
        assert!(budget.try_acquire(t0 + zx::MonotonicDuration::from_millis(100)));
        assert!(!budget.try_acquire(t0 + zx::MonotonicDuration::from_millis(100)));

        // After an idle gap >= burst * interval, the full burst of 3 is available again.
        let t_idle = t0 + zx::MonotonicDuration::from_seconds(10);
        assert!(budget.try_acquire(t_idle));
        assert!(budget.try_acquire(t_idle));
        assert!(budget.try_acquire(t_idle));
        assert!(!budget.try_acquire(t_idle));

        // With reserve=1 out of burst=4, refreshes take 3 and leave 1 reserved for uncached.
        let mut reserved = WalkBudgetCore::new(zx::MonotonicDuration::from_millis(100), 4);
        assert!(reserved.try_acquire_with_reserve(t0, 1));
        assert!(reserved.try_acquire_with_reserve(t0, 1));
        assert!(reserved.try_acquire_with_reserve(t0, 1));
        assert!(!reserved.try_acquire_with_reserve(t0, 1));
        assert!(reserved.try_acquire(t0));
        assert!(!reserved.try_acquire(t0));
        // After 100 ms, the refilled permit goes to uncached while refreshes stay below reserve.
        let t_100 = t0 + zx::MonotonicDuration::from_millis(100);
        assert!(!reserved.try_acquire_with_reserve(t_100, 1));
        assert!(reserved.try_acquire(t_100));

        // Large timestamps at `INFINITE` must still advance `next_ns` and strictly enforce `burst`.
        let mut inf_budget = WalkBudgetCore::new(zx::MonotonicDuration::from_millis(100), 2);
        assert!(inf_budget.try_acquire(zx::MonotonicInstant::INFINITE));
        assert!(inf_budget.try_acquire(zx::MonotonicInstant::INFINITE));
        assert!(!inf_budget.try_acquire(zx::MonotonicInstant::INFINITE));
    }

    #[::fuchsia::test]
    fn test_clamp_cached_stats_preserves_rss_sum() {
        let full = MemoryStats {
            vm_size: 100_000,
            vm_rss: 80_000,
            vm_rss_hwm: 90_000,
            rss_anonymous: 50_000,
            rss_file: 20_000,
            rss_shared: 10_000,
            vm_data: 70_000,
            vm_stack: 16_384,
            vm_exe: 50_000,
            vm_swap: 12_000,
            vm_lck: 60_000,
            rss_locked: 30_000,
        };
        let clamped_small = clamp_cached_stats(full, 32_768, 8_192, 16_384);
        assert_eq!(clamped_small.vm_size, 32_768);
        assert_eq!(clamped_small.vm_stack, 8_192);
        assert_eq!(clamped_small.vm_rss, 32_768);
        assert_eq!(clamped_small.vm_rss_hwm, 90_000);
        assert_eq!(clamped_small.rss_anonymous, 32_768);
        assert_eq!(clamped_small.rss_file, 0);
        assert_eq!(clamped_small.rss_shared, 0);
        assert_eq!(clamped_small.vm_lck, 16_384);
        assert_eq!(clamped_small.rss_locked, 16_384);
        assert_eq!(clamped_small.vm_data, 32_768);
        assert_eq!(clamped_small.vm_exe, 32_768);
        assert_eq!(clamped_small.vm_swap, 0);

        // Even when `vm_rss <= total_usage`, `rss_anonymous + rss_file + rss_shared <= vm_rss`
        // must still be enforced (lockless walks clamp each component individually).
        let unshrunk_skewed = MemoryStats {
            vm_size: 100_000,
            vm_rss: 100_000,
            rss_anonymous: 70_000,
            rss_file: 50_000,
            rss_shared: 10_000,
            ..Default::default()
        };
        let clamped_skewed = clamp_cached_stats(unshrunk_skewed, 120_000, 4_096, 0);
        assert_eq!(clamped_skewed.vm_rss, 100_000);
        assert_eq!(clamped_skewed.rss_anonymous, 70_000);
        assert_eq!(clamped_skewed.rss_file, 30_000);
        assert_eq!(clamped_skewed.rss_shared, 0);
        assert!(
            clamped_skewed.rss_anonymous + clamped_skewed.rss_file + clamped_skewed.rss_shared
                <= clamped_skewed.vm_rss
        );

        // When vm_rss <= total_usage, vm_swap is still clamped to total_usage - vm_rss, and
        // MLOCK_ONFAULT allows vm_lck == locked_usage > vm_rss while clamping rss_locked.
        let onfault = MemoryStats {
            vm_size: 100_000,
            vm_rss: 20_000,
            vm_swap: 40_000,
            vm_lck: 4_096,
            rss_locked: 16_384,
            ..Default::default()
        };
        let clamped_onfault = clamp_cached_stats(onfault, 45_000, 4_096, 32_768);
        assert_eq!(clamped_onfault.vm_rss, 20_000);
        assert_eq!(clamped_onfault.vm_swap, 25_000);
        assert_eq!(clamped_onfault.vm_lck, 32_768);
        assert_eq!(clamped_onfault.rss_locked, 16_384);

        // After munmap/munlock drops locked_usage to 0, both vm_lck and rss_locked clamp to 0.
        let clamped_unlocked = clamp_cached_stats(onfault, 45_000, 4_096, 0);
        assert_eq!(clamped_unlocked.vm_lck, 0);
        assert_eq!(clamped_unlocked.rss_locked, 0);

        // After munmap shrinks vm_rss below locked_usage and rss_locked, rss_locked must clamp to
        // vm_rss even while vm_lck == locked_usage (MLOCK_ONFAULT).
        let shrunk_with_locked = MemoryStats {
            vm_size: 100_000,
            vm_rss: 80_000,
            vm_lck: 60_000,
            rss_locked: 50_000,
            ..Default::default()
        };
        let clamped_locked = clamp_cached_stats(shrunk_with_locked, 20_000, 4_096, 60_000);
        assert_eq!(clamped_locked.vm_rss, 20_000);
        assert_eq!(clamped_locked.vm_lck, 60_000);
        assert_eq!(clamped_locked.rss_locked, 20_000);

        let mixed = MemoryStats {
            vm_size: 100_000,
            vm_rss: 80_000,
            rss_anonymous: 30_000,
            rss_file: 25_000,
            rss_shared: 25_000,
            ..Default::default()
        };
        let clamped_mid = clamp_cached_stats(mixed, 60_000, 4_096, 0);
        assert_eq!(clamped_mid.vm_rss, 60_000);
        assert_eq!(clamped_mid.rss_anonymous, 30_000);
        assert_eq!(clamped_mid.rss_file, 25_000);
        assert_eq!(clamped_mid.rss_shared, 5_000);
        assert_eq!(
            clamped_mid.rss_anonymous + clamped_mid.rss_file + clamped_mid.rss_shared,
            clamped_mid.vm_rss
        );
    }

    fn touch_pages(task: &CurrentTask, addr: UserAddress, pages: usize, byte: u8) {
        let page_size = *PAGE_SIZE as usize;
        let mm = task.mm().expect("task mm");
        for page in 0..pages {
            let ptr = (addr + (page * page_size)).expect("page addr");
            mm.syscall_write_memory(ptr, &[byte]).expect("touch page");
        }
    }

    fn map_and_touch_pages(task: &CurrentTask, pages: usize, byte: u8) -> UserAddress {
        let addr = map_memory_anywhere(task, (pages * *PAGE_SIZE as usize) as u64);
        touch_pages(task, addr, pages, byte);
        addr
    }

    fn read_status_kb(reader: &CurrentTask, status_file: &FileHandle, field: &str) -> usize {
        let mut buf = VecOutputBuffer::new(4096);
        let n = status_file.read_at(reader, 0, &mut buf).expect("read status");
        let text = std::str::from_utf8(&buf.data()[..n]).unwrap();
        text.lines()
            .find_map(|line| {
                line.strip_prefix(field)
                    .and_then(|rest| rest.trim().strip_suffix(" kB"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
            })
            .unwrap_or_else(|| panic!("missing {field} in:\n{text}"))
    }

    fn read_stat_rss_pages(reader: &CurrentTask, stat_file: &FileHandle) -> usize {
        let mut stat_buf = VecOutputBuffer::new(2048);
        let stat_n = stat_file.read_at(reader, 0, &mut stat_buf).expect("read stat");
        let stat_text = std::str::from_utf8(&stat_buf.data()[..stat_n]).unwrap();
        let rparen = stat_text.rfind(')').expect("stat comm rparen");
        let after_comm: Vec<&str> = stat_text[rparen + 2..].split_whitespace().collect();
        after_comm[21].parse().expect("stat rss")
    }

    #[::fuchsia::test]
    async fn test_status_file_memory_stats_by_reader_comm() {
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let map_pages = 32;
                let map_size = map_pages * page_size;
                let addr = map_and_touch_pages(current_task, map_pages, 1);
                let expected_kb = map_size / 1024;

                let status_file = anon_test_file(
                    current_task,
                    Box::new(DynamicFile::new(StatusFile {
                        target: TaskContainer::from_task(&current_task.task),
                    })),
                    OpenFlags::RDONLY,
                );
                let stat_file = anon_test_file(
                    current_task,
                    Box::new(DynamicFile::new(StatFile {
                        target: TaskContainer::from_task(&current_task.task),
                    })),
                    OpenFlags::RDONLY,
                );

                // Add a 4-page file-backed private mapping (`RssFile`) and a 4-page `MLOCK_ONFAULT`
                // mapping (`VmLck`) so reader filtering tests check all real memory fields.
                let mm = current_task.mm().unwrap();
                let file_pages = 4;
                let file_size = file_pages * page_size;
                let file_vmo = zx::Vmo::create(file_size as u64).expect("create VMO");
                let file_addr = mm
                    .map_memory(
                        DesiredAddress::Any,
                        Arc::new(MemoryObject::from(file_vmo)),
                        0,
                        file_size,
                        ProtectionFlags::READ | ProtectionFlags::WRITE,
                        MappingOptions::empty(),
                        MappingName::File(status_file.to_mapping(None).expect("to_mapping")),
                    )
                    .expect("map file");
                touch_pages(current_task, file_addr, file_pages, 2);
                let lock_pages = 4;
                let lock_size = lock_pages * page_size;
                let lock_addr = map_memory_anywhere(current_task, lock_size as u64);
                mm.mlock(current_task, lock_addr, lock_size, true).expect("mlock onfault");

                // `traced_probes` reading `StatFile` before `StatusFile` must stay walk-free
                // (leaving `cached_stats` as `None` and reporting the 1-page fallback).
                *mm.cached_stats.lock() = None;
                current_task.set_command_name(TaskCommand::new(b"traced_probes"));
                assert_eq!(read_stat_rss_pages(current_task, &stat_file), 1);
                assert!(mm.cached_stats.lock().is_none());

                // Even with an expired `cached_stats` entry, `StatFile` as `traced_probes` must
                // reuse the cached value without walking the VMAR or updating the timestamp, and
                // clamp `vm_rss <= vsize` when cached `vm_rss` exceeds `total_usage`.
                *mm.cached_stats.lock() = Some((
                    zx::MonotonicInstant::INFINITE_PAST,
                    MemoryStats { vm_rss: 7 * page_size, ..Default::default() },
                ));
                assert_eq!(read_stat_rss_pages(current_task, &stat_file), 7);
                assert_eq!(
                    mm.cached_stats.lock().map(|(ts, _)| ts),
                    Some(zx::MonotonicInstant::INFINITE_PAST)
                );

                let total_pages = mm.get_total_usage() / page_size;
                *mm.cached_stats.lock() = Some((
                    zx::MonotonicInstant::INFINITE_PAST,
                    MemoryStats { vm_rss: (total_pages + 10) * page_size, ..Default::default() },
                ));
                assert_eq!(read_stat_rss_pages(current_task, &stat_file), total_pages);
                assert_eq!(
                    mm.cached_stats.lock().map(|(ts, _)| ts),
                    Some(zx::MonotonicInstant::INFINITE_PAST)
                );

                // `traced_probes` reads real stats via `StatusFile`, populating `cached_stats`
                // that `StatFile` reuses across all walk-free readers without doing a VMAR walk.
                *mm.cached_stats.lock() = None;
                assert!(
                    read_status_kb(current_task, &status_file, "VmSize:")
                        >= expected_kb + (file_size / 1024)
                );
                assert!(
                    read_status_kb(current_task, &status_file, "VmRSS:")
                        >= expected_kb + (file_size / 1024)
                );
                assert!(read_status_kb(current_task, &status_file, "RssAnon:") >= expected_kb);
                assert!(read_status_kb(current_task, &status_file, "RssFile:") >= file_size / 1024);
                assert_eq!(read_status_kb(current_task, &status_file, "VmLck:"), lock_size / 1024);
                assert!(read_stat_rss_pages(current_task, &stat_file) >= map_pages + file_pages);

                // `traced` and `lmkd` continue to get the 4 kB stub from `StatusFile`, while
                // `StatFile` reflects the populated `cached_stats` rather than reverting to 1 page.
                for stubbed in [b"traced".as_slice(), b"lmkd".as_slice()] {
                    current_task.set_command_name(TaskCommand::new(stubbed));
                    assert_eq!(
                        read_status_kb(current_task, &status_file, "VmSize:"),
                        STUBBED_MEM_BYTES / 1024
                    );
                    assert_eq!(
                        read_status_kb(current_task, &status_file, "VmRSS:"),
                        STUBBED_MEM_BYTES / 1024
                    );
                    assert!(
                        read_stat_rss_pages(current_task, &stat_file) >= map_pages + file_pages
                    );
                }

                // Other readers still get real stats.
                current_task.set_command_name(TaskCommand::new(b"other_reader"));
                assert!(
                    read_status_kb(current_task, &status_file, "VmRSS:")
                        >= expected_kb + (file_size / 1024)
                );

                mm.munlock(current_task, lock_addr, lock_size).expect("munlock");
                mm.unmap(lock_addr, lock_size).expect("unmap lock");
                mm.unmap(file_addr, file_size).expect("unmap file");
                mm.unmap(addr, map_size).expect("unmap");
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_poller_status_respects_default_walk_budget() {
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let map_pages = 16;
                let map_size = map_pages * page_size;
                let expected_kb = map_size / 1024;
                let fallback_kb = page_size / 1024;

                let mut targets = Vec::new();
                for i in 0..30 {
                    let target = create_task(current_task.kernel(), &format!("pollee_{i}"));
                    map_and_touch_pages(&target, map_pages, 1);
                    *target.mm().unwrap().cached_stats.lock() = None;
                    targets.push(target);
                }

                let read_target_rss_kb = |target: &CurrentTask| -> usize {
                    let status_file = anon_test_file(
                        current_task,
                        Box::new(DynamicFile::new(StatusFile {
                            target: TaskContainer::from_task(&target.task),
                        })),
                        OpenFlags::RDONLY,
                    );
                    read_status_kb(current_task, &status_file, "VmRSS:")
                };

                // Pin the kernel's `PollerWalkBudget` clock so the end-to-end `/proc/<pid>/status`
                // path exercises `PollerWalkBudget::default()` (`POLLER_WALK_BURST == 20`,
                // `POLLER_WALK_INTERVAL == 100 ms`) deterministically without CQ scheduling sensitivity.
                let kernel_budget = current_task.kernel().expando.get::<PollerWalkBudget>();
                let t0 = zx::MonotonicInstant::from_nanos(-1_000_000_000_000);
                kernel_budget.set_fake_clock(Some(t0));

                current_task.set_command_name(TaskCommand::new(b"traced_probes"));
                let mut uncached_fallback_count = 0usize;
                for (idx, target) in targets.iter().enumerate() {
                    let rss_kb = read_target_rss_kb(target);
                    if idx < 20 {
                        assert!(rss_kb >= expected_kb, "idx={idx} rss_kb={rss_kb}");
                    } else {
                        assert_eq!(rss_kb, fallback_kb, "idx={idx} rss_kb={rss_kb}");
                        uncached_fallback_count += 1;
                    }
                }
                assert_eq!(uncached_fallback_count, 10);

                // Before `POLLER_WALK_INTERVAL` (`100 ms`) elapses, no permit has refilled; at
                // `t0 + 100 ms`, exactly 1 permit refills; after another `300 ms`, 3 permits refill.
                kernel_budget.set_fake_clock(Some(t0 + zx::MonotonicDuration::from_millis(99)));
                assert_eq!(read_target_rss_kb(&targets[20]), fallback_kb);

                kernel_budget.set_fake_clock(Some(t0 + zx::MonotonicDuration::from_millis(100)));
                assert!(read_target_rss_kb(&targets[20]) >= expected_kb);
                assert_eq!(read_target_rss_kb(&targets[21]), fallback_kb);

                kernel_budget.set_fake_clock(Some(t0 + zx::MonotonicDuration::from_millis(400)));
                assert!(read_target_rss_kb(&targets[21]) >= expected_kb);
                assert!(read_target_rss_kb(&targets[22]) >= expected_kb);
                assert!(read_target_rss_kb(&targets[23]) >= expected_kb);
                assert_eq!(read_target_rss_kb(&targets[24]), fallback_kb);

                kernel_budget.set_fake_clock(None);
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_poller_memory_stats_ttl_budget_and_munmap_clamp() {
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let map_pages = 64;
                let map_size = map_pages * page_size;
                let addr = map_and_touch_pages(current_task, map_pages, 2);
                // Map 4 unpopulated locked pages (MLOCK_ONFAULT) so VmLck tracks locked span.
                let onfault_size = 4 * page_size;
                let onfault_addr = map_memory_anywhere(current_task, onfault_size as u64);
                let mm = current_task.mm().unwrap();
                mm.mlock(current_task, onfault_addr, onfault_size, true).expect("mlock onfault");
                *mm.cached_stats.lock() = None;

                let budget = PollerWalkBudget::new(zx::MonotonicDuration::from_seconds(10), 1, 0);
                // Keep all injected timestamps strictly negative so they stay <= MonotonicInstant::get()
                // even on freshly booted VMs whose monotonic uptime is smaller than 72 s.
                let t0 = zx::MonotonicInstant::from_nanos(-1_000_000_000_000);
                assert!(budget.try_acquire_uncached(t0));

                // Uncached + empty budget returns exact `vm_size` and `vm_lck` with 1-page fallback
                // RSS without populating `cached_stats`.
                let expected_total = mm.get_total_usage();
                let fallback = poller_memory_stats_at(current_task, &mm, &budget, t0);
                assert_eq!(fallback.vm_size, expected_total);
                assert_eq!(fallback.vm_rss, page_size.min(expected_total));
                assert_eq!(fallback.vm_lck, onfault_size);
                assert!(mm.cached_stats.lock().is_none());

                // Once budget refills at t1, poller walks VMAR and stamps `cached_stats` with `t1`.
                let t1 = t0 + zx::MonotonicDuration::from_seconds(10);
                let walked = poller_memory_stats_at(current_task, &mm, &budget, t1);
                assert!(walked.vm_rss >= map_size);
                assert_eq!(walked.vm_lck, onfault_size);
                assert_eq!(mm.cached_stats.lock().map(|(ts, _)| ts), Some(t1));
                assert!(!budget.try_acquire_uncached(t1));

                // Within POLLER_MAX_AGE (at t2 = t1 + 25 s), mapping an unpopulated page changes
                // `total_usage` without invalidating cache; reading reuses cache (without spending
                // the refilled permit) and still runs `clamp_cached_stats`.
                let unpop_addr = map_memory_anywhere(current_task, page_size as u64);
                let t2 = t1 + zx::MonotonicDuration::from_seconds(25);
                let cached_hit = poller_memory_stats_at(current_task, &mm, &budget, t2);
                assert_eq!(cached_hit.vm_size, walked.vm_size + page_size);
                assert!(cached_hit.vm_rss >= map_size);
                assert_eq!(cached_hit.vm_lck, onfault_size);
                assert!(budget.try_acquire_uncached(t2));
                mm.unmap(unpop_addr, page_size).expect("unmap unpop");

                // Past POLLER_MAX_AGE (at t3 = t1 + 31 s, 6 s after draining at t2), budget is
                // still empty so poller clamps cached stats rather than falling back to 1 page.
                let t3 = t1 + zx::MonotonicDuration::from_seconds(31);
                let stale_clamped = poller_memory_stats_at(current_task, &mm, &budget, t3);
                assert!(stale_clamped.vm_rss >= map_size);
                assert_eq!(stale_clamped.vm_lck, onfault_size);
                assert_eq!(mm.cached_stats.lock().map(|(ts, _)| ts), Some(t1));

                // Touch an extra page; once budget refills at t4 (still past POLLER_MAX_AGE),
                // poller MUST refresh via walk, updating the timestamp to t4 and consuming budget.
                let extra_addr = map_memory_anywhere(current_task, page_size as u64);
                current_task.write_memory(extra_addr, &[4]).expect("touch extra page");
                let t4 = t3 + zx::MonotonicDuration::from_seconds(10);
                let refreshed_ttl = poller_memory_stats_at(current_task, &mm, &budget, t4);
                assert_eq!(refreshed_ttl.vm_rss, walked.vm_rss + page_size);
                assert_eq!(mm.cached_stats.lock().map(|(ts, _)| ts), Some(t4));
                assert!(!budget.try_acquire_uncached(t4));

                // Invalidating cached stats (e.g. munlock) while budget is empty keeps clamping
                // previous RSS instead of dropping to the 1-page fallback, while updating `vm_lck`.
                mm.munlock(current_task, onfault_addr, onfault_size).expect("munlock");
                assert_eq!(
                    mm.cached_stats.lock().map(|(ts, _)| ts),
                    Some(zx::MonotonicInstant::INFINITE_PAST)
                );
                let post_unlock_clamped = poller_memory_stats_at(current_task, &mm, &budget, t4);
                assert_eq!(post_unlock_clamped.vm_lck, 0);
                assert!(post_unlock_clamped.vm_rss >= map_size);

                // Even if `now == INFINITE_PAST`, an `INFINITE_PAST`-stamped cache entry must be
                // treated as invalidated (not `fresh`) and walk when budget is available.
                let inf_past_budget =
                    PollerWalkBudget::new(zx::MonotonicDuration::from_seconds(10), 1, 0);
                let refreshed_inf_past = poller_memory_stats_at(
                    current_task,
                    &mm,
                    &inf_past_budget,
                    zx::MonotonicInstant::INFINITE_PAST,
                );
                assert_eq!(refreshed_inf_past.vm_lck, 0);
                assert!(!inf_past_budget.try_acquire_uncached(zx::MonotonicInstant::INFINITE_PAST));

                // Callers passing a future `now` to `get_stats_locked_at` must not pin a future timestamp,
                // and a subsequent `poller_memory_stats_at` at `t5 < stamped` must NOT false-hit via
                // negative saturating duration subtraction.
                let future_now =
                    zx::MonotonicInstant::get() + zx::MonotonicDuration::from_seconds(3600);
                mm.get_stats_locked_at(
                    current_task,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    future_now,
                );
                let stamped = mm.cached_stats.lock().map(|(ts, _)| ts).unwrap();
                assert!(stamped <= zx::MonotonicInstant::get());

                let t5 = t4 + zx::MonotonicDuration::from_seconds(10);
                assert!(t5 < stamped);
                let pre_unmap = poller_memory_stats_at(current_task, &mm, &budget, t5);
                assert_eq!(pre_unmap.vm_lck, 0);
                // `get_stats_locked_at` must not overwrite the strictly newer `stamped` cache entry
                // with the older `t5` timestamp.
                assert_eq!(mm.cached_stats.lock().map(|(ts, _)| ts), Some(stamped));
                assert!(!budget.try_acquire_uncached(t5));
                // Re-seed with `t5` for the subsequent `t5` -> `t6` unmap/refresh check.
                *mm.cached_stats.lock() = Some((t5, pre_unmap));

                // After unmapping shrinks `total_usage` below cached RSS, an empty-budget read at t5
                // clamps `vm_rss <= total_usage` without updating timestamp; once budget refills at
                // t6 (still within POLLER_MAX_AGE), poller MUST do a real walk dropping RSS below the
                // unpopulated `onfault_size` VMA bytes.
                mm.unmap(addr, map_size).expect("unmap");
                let post_unmap_total = mm.get_total_usage();
                assert!(post_unmap_total < map_size);
                let unmap_clamped = poller_memory_stats_at(current_task, &mm, &budget, t5);
                assert_eq!(unmap_clamped.vm_size, post_unmap_total);
                assert_eq!(unmap_clamped.vm_rss, post_unmap_total);
                assert_eq!(mm.cached_stats.lock().map(|(ts, _)| ts), Some(t5));

                let t6 = t5 + zx::MonotonicDuration::from_seconds(10);
                let refreshed = poller_memory_stats_at(current_task, &mm, &budget, t6);
                assert_eq!(refreshed.vm_size, post_unmap_total);
                assert!(refreshed.vm_rss <= post_unmap_total - onfault_size);
                assert!(refreshed.vm_rss < unmap_clamped.vm_rss);
                assert_eq!(mm.cached_stats.lock().map(|(ts, _)| ts), Some(t6));
                assert!(!budget.try_acquire_uncached(t6));

                // Re-lock unpopulated `onfault_addr` (`4` pages) when RSS is only `1` page:
                // `vm_lck == onfault_size` even though `vm_rss < onfault_size`.
                mm.mlock(current_task, onfault_addr, onfault_size, true).expect("relock onfault");
                let t7 = t6 + zx::MonotonicDuration::from_seconds(10);
                let onfault_gt_rss = poller_memory_stats_at(current_task, &mm, &budget, t7);
                assert_eq!(onfault_gt_rss.vm_lck, onfault_size);
                assert!(onfault_gt_rss.vm_rss < onfault_size);
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_poller_uncached_not_starved_by_expired_refreshes() {
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let map_pages = 16;
                let map_size = map_pages * page_size;
                let t0 = zx::MonotonicInstant::from_nanos(-1_000_000_000_000);

                // Create 20 low-PID cached processes whose entries will all be expired at t1, plus
                // `POLLER_UNCACHED_RESERVE + 1` (6) high-PID never-cached processes (`cached_stats == None`).
                let mut low_pid_tasks = Vec::new();
                for i in 0..POLLER_WALK_BURST {
                    let target = create_task(current_task.kernel(), &format!("cached_low_{i}"));
                    map_and_touch_pages(&target, map_pages, 5);
                    let mm = target.mm().unwrap();
                    let stats = mm.get_stats_locked_at(
                        current_task,
                        mm.state.read(),
                        StatsCacheMode::AllowCached,
                        t0,
                    );
                    assert!(stats.vm_rss >= map_size);
                    low_pid_tasks.push(target);
                }

                let mut uncached_high_tasks = Vec::new();
                for i in 0..(POLLER_UNCACHED_RESERVE + 1) {
                    let uncached_high =
                        create_task(current_task.kernel(), &format!("uncached_high_{i}"));
                    map_and_touch_pages(&uncached_high, map_pages, 6);
                    *uncached_high.mm().unwrap().cached_stats.lock() = None;
                    uncached_high_tasks.push(uncached_high);
                }

                // Simulate a 30 s poll cycle: low-PID refreshes consume 15 permits and leave the
                // 5 reserved permits for uncached processes, so the first 5 walk and the 6th falls back.
                let budget = PollerWalkBudget::default();
                let t1 = t0 + POLLER_MAX_AGE;
                let mut refreshed_low = 0;
                for target in &low_pid_tasks {
                    let mm = target.mm().unwrap();
                    let stats = poller_memory_stats_at(current_task, &mm, &budget, t1);
                    assert!(stats.vm_rss >= map_size);
                    if mm.cached_stats.lock().map(|(ts, _)| ts) == Some(t1) {
                        refreshed_low += 1;
                    }
                }
                assert_eq!(refreshed_low, 15);

                for (idx, target) in uncached_high_tasks.iter().enumerate() {
                    let high_mm = target.mm().unwrap();
                    let high_stats = poller_memory_stats_at(current_task, &high_mm, &budget, t1);
                    if idx < 5 {
                        assert!(high_stats.vm_rss >= map_size, "idx={idx}");
                        assert_eq!(high_mm.cached_stats.lock().map(|(ts, _)| ts), Some(t1));
                    } else {
                        assert_eq!(high_stats.vm_rss, page_size, "6th uncached should fall back");
                        assert!(high_mm.cached_stats.lock().is_none());
                    }
                }

                // Re-reading a freshly cached process 20 times in 200 ms (simulating `/proc/<pid>/task/*/status`)
                // hits the fresh cache and spends only 1 permit, leaving 14 refresh permits for expired processes.
                let mixed_budget = PollerWalkBudget::default();
                let t_mix = t1 + zx::MonotonicDuration::from_seconds(60);
                for target in &low_pid_tasks {
                    let mm = target.mm().unwrap();
                    let _ = mm.get_stats_locked_at(
                        current_task,
                        mm.state.read(),
                        StatsCacheMode::AllowCached,
                        t_mix - POLLER_MAX_AGE,
                    );
                }
                let newly_cached = &uncached_high_tasks[0];
                let newly_mm = newly_cached.mm().unwrap();
                *newly_mm.cached_stats.lock() = None;
                let mut t_mt = t_mix;
                for _thread in 0..20 {
                    let mt_stats =
                        poller_memory_stats_at(current_task, &newly_mm, &mixed_budget, t_mt);
                    assert!(mt_stats.vm_rss >= map_size);
                    t_mt += zx::MonotonicDuration::from_millis(2);
                }
                let mut expired_refreshed = 0usize;
                for target in &low_pid_tasks {
                    let mm = target.mm().unwrap();
                    let _ = poller_memory_stats_at(current_task, &mm, &mixed_budget, t_mt);
                    if mm.cached_stats.lock().map(|(ts, _)| ts) == Some(t_mt) {
                        expired_refreshed += 1;
                    }
                }
                assert_eq!(expired_refreshed, 14);
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_mrelease_drops_stat_and_poller_rss_immediately() {
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let map_pages = 64;
                let map_size = map_pages * page_size;
                let addr = map_and_touch_pages(current_task, map_pages, 9);

                let mm = current_task.mm().unwrap();
                let t0 = zx::MonotonicInstant::from_nanos(-1_000_000_000_000);
                let populated = mm.get_stats_locked_at(
                    current_task,
                    mm.state.read(),
                    StatsCacheMode::AllowCached,
                    t0,
                );
                assert!(populated.vm_rss >= map_size);

                let stat_file = anon_test_file(
                    current_task,
                    Box::new(DynamicFile::new(StatFile {
                        target: TaskContainer::from_task(&current_task.task),
                    })),
                    OpenFlags::RDONLY,
                );

                // Empty poller budget (`0` permits available after exhausting the 1-permit burst).
                let empty_budget =
                    PollerWalkBudget::new(zx::MonotonicDuration::from_seconds(10), 1, 0);
                assert!(empty_budget.try_acquire_uncached(t0));

                // Non-reclaiming `madvise(MADV_NORMAL)` preserves `cached_stats`.
                mm.madvise(current_task, addr, map_size / 2, uapi::MADV_NORMAL)
                    .expect("madvise normal");
                assert!(mm.cached_stats.lock().is_some());

                // `madvise(MADV_DONTNEED)` preserves `cached_stats` (does not drop pollers to
                // 4 KiB or force a walk).
                mm.madvise(current_task, addr, map_size / 2, uapi::MADV_DONTNEED)
                    .expect("madvise dontneed");
                assert_eq!(mm.cached_stats.lock().as_ref().map(|c| c.0), Some(t0));
                assert!(
                    poller_memory_stats_at(current_task, &mm, &empty_budget, t0).vm_rss >= map_size
                );

                // Re-populate before testing `process_mrelease(2)`.
                touch_pages(current_task, addr, map_pages, 9);
                let repopulated = mm.get_stats_locked_at(
                    current_task,
                    mm.state.read(),
                    StatsCacheMode::BypassForSelf,
                    t0,
                );
                assert!(repopulated.vm_rss >= map_size);

                for reader in
                    [b"traced_probes".as_slice(), b"traced".as_slice(), b"lmkd".as_slice()]
                {
                    current_task.set_command_name(TaskCommand::new(reader));
                    assert!(read_stat_rss_pages(current_task, &stat_file) >= map_pages);
                }
                assert!(
                    poller_memory_stats_at(current_task, &mm, &empty_budget, t0).vm_rss >= map_size
                );

                // `process_mrelease(2)` zeroes private anonymous memory and must drop cached RSS
                // immediately for `/proc/<pid>/stat` (all walk-free readers) and budget-exhausted pollers.
                mm.mrelease().expect("mrelease");
                assert!(mm.cached_stats.lock().is_none());
                for reader in
                    [b"traced_probes".as_slice(), b"traced".as_slice(), b"lmkd".as_slice()]
                {
                    current_task.set_command_name(TaskCommand::new(reader));
                    assert_eq!(read_stat_rss_pages(current_task, &stat_file), 1);
                }
                let post_mrelease = poller_memory_stats_at(current_task, &mm, &empty_budget, t0);
                assert_eq!(post_mrelease.vm_rss, page_size);
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }

    #[::fuchsia::test]
    async fn test_statm_file_kthread_and_stubbed_readers() {
        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let page_size = *PAGE_SIZE as usize;
                let map_pages = 32;
                let map_size = map_pages * page_size;
                let addr = map_and_touch_pages(current_task, map_pages, 3);

                let user_statm = anon_test_file(
                    current_task,
                    Box::new(DynamicFile::new(StatmFile {
                        target: TaskContainer::from_task(&current_task.task),
                    })),
                    OpenFlags::RDONLY,
                );
                let kthread_pid =
                    current_task.kernel().kthreads.system_thread_group().leader.clone();
                let kthread_statm = anon_test_file(
                    current_task,
                    Box::new(DynamicFile::new(StatmFile {
                        target: TaskContainer::from_pid(kthread_pid),
                    })),
                    OpenFlags::RDONLY,
                );

                let read_statm_fields = |file: &FileHandle| -> Vec<usize> {
                    let mut buf = VecOutputBuffer::new(256);
                    let n = file.read_at(current_task, 0, &mut buf).expect("read statm");
                    std::str::from_utf8(&buf.data()[..n])
                        .unwrap()
                        .split_whitespace()
                        .map(|s| s.parse::<usize>().expect("statm number"))
                        .collect()
                };

                current_task.set_command_name(TaskCommand::new(b"default_reader"));
                let real_fields = read_statm_fields(&user_statm);
                assert!(real_fields[0] >= map_pages);
                assert!(real_fields[1] >= map_pages);
                assert_eq!(read_statm_fields(&kthread_statm), vec![0; 7]);

                // Watchdog in `traced_probes` as well as `traced` / `lmkd` keeps the 1-page stub.
                for reader in
                    [b"traced_probes".as_slice(), b"traced".as_slice(), b"lmkd".as_slice()]
                {
                    current_task.set_command_name(TaskCommand::new(reader));
                    assert_eq!(read_statm_fields(&user_statm), vec![1, 1, 0, 1, 0, 1, 0]);
                    assert_eq!(read_statm_fields(&kthread_statm), vec![0; 7]);
                }

                current_task.mm().unwrap().unmap(addr, map_size).expect("unmap");
            },
            KernelFeatures { cached_zx_map_info_bytes: 4096, ..Default::default() },
        )
        .await;
    }
}
