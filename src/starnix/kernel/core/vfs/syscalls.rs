// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::{IOVecPtr, MemoryAccessorExt};
use crate::task::{
    CurrentTask, EventHandler, ReadyItem, ReadyItemKey, Waiter, confirm_fs_syscall_trace_if,
};
use crate::time::TimeSpecPtr;
use crate::vfs::buffers::{UserBuffersInputBuffer, UserBuffersOutputBuffer};
use crate::vfs::{
    DirectoryMode, FdFlags, FdNumber, FileHandle, FsStr, LookupContext, NamespaceNode, StatxFlags,
    SymlinkMode,
};
use starnix_logging::{log_trace, track_stub};
use starnix_sync::{EventHandlerReadyQueueLock, LockDepMutex};
use starnix_types::time::duration_from_timespec;
use starnix_uapi::errors::{EFAULT, ETIMEDOUT, Errno, ErrnoResultExt};
use starnix_uapi::resource_limits::Resource;
use starnix_uapi::signals::SigSet;
use starnix_uapi::user_address::{UserAddress, UserCString, UserRef};
use starnix_uapi::user_value::UserValue;
use starnix_uapi::vfs::{FdEvents, ResolveFlags};
use starnix_uapi::{
    AT_EMPTY_PATH, AT_NO_AUTOMOUNT, AT_SYMLINK_FOLLOW, AT_SYMLINK_NOFOLLOW, O_CLOEXEC, O_NOFOLLOW,
    O_PATH, RWF_SUPPORTED, errno, error, iocb, off_t, pollfd, uapi,
};
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::Arc;

pub type OffsetPtr = UserRef<uapi::off_t>;
pub type IocbPtr = UserRef<iocb>;
pub type IocbPtrPtr = UserRef<IocbPtr>;

pub fn do_read(
    current_task: &CurrentTask,
    fd: FdNumber,
    address: UserAddress,
    length: usize,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    file.read(
        current_task,
        &mut UserBuffersOutputBuffer::unified_new_at(current_task, address, length)?,
    )
    .map_eintr(|| errno!(ERESTARTSYS))
}

pub fn do_write(
    current_task: &CurrentTask,
    fd: FdNumber,
    address: UserAddress,
    length: usize,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    file.write(
        current_task,
        &mut UserBuffersInputBuffer::unified_new_at(current_task, address, length)?,
    )
    .map_eintr(|| errno!(ERESTARTSYS))
}

pub fn do_pread(
    current_task: &CurrentTask,
    fd: FdNumber,
    address: UserAddress,
    length: usize,
    offset: off_t,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    let offset = offset.try_into().map_err(|_| errno!(EINVAL))?;
    file.read_at(
        current_task,
        offset,
        &mut UserBuffersOutputBuffer::unified_new_at(current_task, address, length)?,
    )
}

pub fn do_pwrite(
    current_task: &CurrentTask,
    fd: FdNumber,
    address: UserAddress,
    length: usize,
    offset: off_t,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    let offset = offset.try_into().map_err(|_| errno!(EINVAL))?;
    file.write_at(
        current_task,
        offset,
        &mut UserBuffersInputBuffer::unified_new_at(current_task, address, length)?,
    )
}

pub fn do_readv(
    current_task: &CurrentTask,
    fd: FdNumber,
    iovec_addr: IOVecPtr,
    iovec_count: UserValue<i32>,
    offset: Option<off_t>,
    flags: u32,
) -> Result<usize, Errno> {
    if flags & !RWF_SUPPORTED != 0 {
        return error!(EOPNOTSUPP);
    }
    if flags != 0 {
        track_stub!(TODO("https://fxbug.dev/322875072"), "preadv2 flags", flags);
    }
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    let iovec = current_task.read_iovec(iovec_addr, iovec_count)?;
    let mut data = UserBuffersOutputBuffer::unified_new(current_task, iovec)?;
    if let Some(offset) = offset {
        file.read_at(current_task, offset.try_into().map_err(|_| errno!(EINVAL))?, &mut data)
    } else {
        file.read(current_task, &mut data)
    }
}

pub fn do_writev(
    current_task: &CurrentTask,
    fd: FdNumber,
    iovec_addr: IOVecPtr,
    iovec_count: UserValue<i32>,
    offset: Option<off_t>,
    flags: u32,
) -> Result<usize, Errno> {
    if flags & !RWF_SUPPORTED != 0 {
        return error!(EOPNOTSUPP);
    }
    if flags != 0 {
        track_stub!(TODO("https://fxbug.dev/322874523"), "pwritev2 flags", flags);
    }

    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    let iovec = current_task.read_iovec(iovec_addr, iovec_count)?;
    let mut data = UserBuffersInputBuffer::unified_new(current_task, iovec)?;
    let res = if let Some(offset) = offset {
        file.write_at(current_task, offset.try_into().map_err(|_| errno!(EINVAL))?, &mut data)
    } else {
        file.write(current_task, &mut data)
    };

    match &res {
        Err(e) if e.code == EFAULT => {
            track_stub!(TODO("https://fxbug.dev/297370529"), "allow partial writes")
        }
        _ => (),
    }

    res
}

pub fn lookup_parent_at<T, F>(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    callback: F,
) -> Result<T, Errno>
where
    F: Fn(LookupContext, NamespaceNode, &FsStr) -> Result<T, Errno>,
{
    let path = current_task.read_path(user_path)?;
    log_trace!(dir_fd:%, path:%; "lookup_parent_at");
    if path.is_empty() {
        return error!(ENOENT);
    }
    let mut context = LookupContext::default();
    let (parent, basename) = current_task.lookup_parent_at(&mut context, dir_fd, path.as_ref())?;
    confirm_fs_syscall_trace_if(|| parent.entry.node.fs().is_storage_backed());
    callback(context, parent, basename)
}

/// Options for lookup_at.
#[derive(Debug, Default, Copy, Clone)]
pub struct LookupFlags {
    /// Whether AT_EMPTY_PATH was supplied.
    allow_empty_path: bool,

    /// Used to implement AT_SYMLINK_NOFOLLOW.
    symlink_mode: SymlinkMode,

    /// Automount directories on the path.
    // TODO(https://fxbug.dev/297370602): Support the `AT_NO_AUTOMOUNT` flag.
    #[allow(dead_code)]
    automount: bool,

    /// Whether the lookup requires the target to be a directory.
    directory_mode: DirectoryMode,
}

impl LookupFlags {
    pub fn no_follow() -> Self {
        Self { symlink_mode: SymlinkMode::NoFollow, ..Default::default() }
    }

    pub fn with_allow_empty_path(mut self) -> Self {
        self.allow_empty_path = true;
        self
    }

    pub fn directory() -> Self {
        Self { directory_mode: DirectoryMode::MustBeDirectory, ..Default::default() }
    }

    /// Returns the lookup flags for `fstatat(2)` (`newfstatat`, `fstatat64`, and the `stat` and
    /// `lstat` wrappers).
    ///
    /// From <https://man7.org/linux/man-pages/man2/fstatat.2.html>:
    ///
    ///   AT_NO_AUTOMOUNT (since Linux 2.6.38)
    ///          Don't automount the terminal ("basename") component of
    ///          path.  Since Linux 3.1 this flag is ignored.  Since Linux
    ///          4.11 this flag is implied.
    ///
    /// Implying it here also keeps the per-call `LookupFlags::automount` stub tracking off this
    /// hot path.
    pub fn for_fstatat(flags: u32) -> Result<Self, Errno> {
        Self::from_bits(
            flags | AT_NO_AUTOMOUNT,
            AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT,
        )
    }

    pub fn from_bits(flags: u32, allowed_flags: u32) -> Result<Self, Errno> {
        if flags & !allowed_flags != 0 {
            return error!(EINVAL);
        }
        let follow_symlinks = if allowed_flags & AT_SYMLINK_FOLLOW != 0 {
            flags & AT_SYMLINK_FOLLOW != 0
        } else {
            flags & AT_SYMLINK_NOFOLLOW == 0
        };
        let automount =
            if allowed_flags & AT_NO_AUTOMOUNT != 0 { flags & AT_NO_AUTOMOUNT == 0 } else { false };
        if automount {
            track_stub!(TODO("https://fxbug.dev/297370602"), "LookupFlags::automount");
        }
        Ok(LookupFlags {
            allow_empty_path: (flags & AT_EMPTY_PATH != 0)
                || (flags & O_PATH != 0 && flags & O_NOFOLLOW != 0),
            symlink_mode: if follow_symlinks { SymlinkMode::Follow } else { SymlinkMode::NoFollow },
            automount,
            directory_mode: DirectoryMode::AllowAny,
        })
    }
}

impl From<StatxFlags> for LookupFlags {
    fn from(flags: StatxFlags) -> Self {
        let lookup_flags = StatxFlags::AT_SYMLINK_NOFOLLOW
            | StatxFlags::AT_EMPTY_PATH
            | StatxFlags::AT_NO_AUTOMOUNT;
        Self::from_bits((flags & lookup_flags).bits(), lookup_flags.bits()).unwrap()
    }
}

pub fn lookup_at(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    options: LookupFlags,
) -> Result<NamespaceNode, Errno> {
    let path = current_task.read_path(user_path)?;
    log_trace!(dir_fd:%, path:%; "lookup_at");
    if path.is_empty() {
        if options.allow_empty_path {
            let (node, _) =
                current_task.resolve_dir_fd(dir_fd, path.as_ref(), ResolveFlags::empty())?;
            confirm_fs_syscall_trace_if(|| node.entry.node.fs().is_storage_backed());
            return Ok(node);
        }
        return error!(ENOENT);
    }

    let mut parent_context = LookupContext::default();
    let (parent, basename) =
        current_task.lookup_parent_at(&mut parent_context, dir_fd, path.as_ref())?;

    let directory_mode = match (parent_context.directory_mode, options.directory_mode) {
        (DirectoryMode::MustBeDirectory, _) | (_, DirectoryMode::MustBeDirectory) => {
            DirectoryMode::MustBeDirectory
        }
        _ => DirectoryMode::AllowAny,
    };
    let symlink_mode = if directory_mode == DirectoryMode::MustBeDirectory {
        // The child must resolve to a directory. This is because a trailing slash
        // was found in the path or the caller specified that the lookup must be a directory.
        // If the child is a symlink, we should follow it.
        // See https://pubs.opengroup.org/onlinepubs/9699919799/xrat/V4_xbd_chap03.html#tag_21_03_00_75
        SymlinkMode::Follow
    } else {
        options.symlink_mode
    };
    let mut child_context = parent_context.with(symlink_mode, directory_mode);

    let child = parent.lookup_child(current_task, &mut child_context, basename);
    match &child {
        Ok(node) => confirm_fs_syscall_trace_if(|| node.entry.node.fs().is_storage_backed()),
        Err(_) => confirm_fs_syscall_trace_if(|| parent.entry.node.fs().is_storage_backed()),
    }
    child
}

pub fn get_fd_flags(flags: u32) -> FdFlags {
    if flags & O_CLOEXEC != 0 { FdFlags::CLOEXEC } else { FdFlags::empty() }
}

pub fn deadline_after_timespec(
    current_task: &CurrentTask,
    user_timespec: TimeSpecPtr,
) -> Result<zx::MonotonicInstant, Errno> {
    if user_timespec.is_null() {
        Ok(zx::MonotonicInstant::INFINITE)
    } else {
        let timespec = current_task.read_object(user_timespec)?;
        Ok(zx::MonotonicInstant::after(duration_from_timespec(timespec)?))
    }
}

/// Returns whether a wait until `deadline` would time out right away.
pub fn deadline_has_passed(deadline: zx::MonotonicInstant) -> bool {
    deadline != zx::MonotonicInstant::INFINITE && deadline <= zx::MonotonicInstant::get()
}

/// Fails with EINTR if a blocking wait would be interrupted before blocking.
///
/// Mirrors the check that `CurrentTask::run_in_state` performs before a `Waiter` blocks. Waits that
/// do not block at all call it to keep reporting pending signals like a wait whose deadline has
/// passed.
pub fn check_wait_not_interrupted(current_task: &CurrentTask) -> Result<(), Errno> {
    if current_task.is_exitted()
        || current_task.is_work_cancelled()
        || current_task.is_interrupt_pending()
    {
        return error!(EINTR);
    }
    Ok(())
}

/// Completes a poll(2) or select(2) call that found no file ready after its deadline passed,
/// without the waiter that `FileWaiter::wait` would use: applies `signal_mask` and fails with
/// EINTR if a signal is pending, exactly as `FileWaiter::wait` does in that case.
pub fn finish_wait_without_waiter(
    current_task: &mut CurrentTask,
    signal_mask: Option<SigSet>,
) -> Result<(), Errno> {
    match signal_mask {
        Some(signal_mask) => {
            current_task.wait_with_temporary_mask(signal_mask, check_wait_not_interrupted)
        }
        // `FileWaiter::wait` then sets the current mask as the temporary mask, which is a no-op.
        None => check_wait_not_interrupted(current_task),
    }
}

pub struct FileWaiter<Key: Into<ReadyItemKey>> {
    waiter: Waiter,
    pub ready_items: Arc<LockDepMutex<VecDeque<ReadyItem>, EventHandlerReadyQueueLock>>,
    _marker: PhantomData<Key>,
}

impl<Key: Into<ReadyItemKey>> Default for FileWaiter<Key> {
    fn default() -> Self {
        Self { waiter: Waiter::new(), ready_items: Default::default(), _marker: PhantomData }
    }
}

impl<Key: Into<ReadyItemKey>> FileWaiter<Key> {
    pub fn add(
        &self,
        current_task: &CurrentTask,
        key: Key,
        file: Option<&FileHandle>,
        requested_events: FdEvents,
    ) -> Result<(), Errno> {
        let key = key.into();

        if let Some(file) = file {
            let sought_events = requested_events | FdEvents::POLLERR | FdEvents::POLLHUP;

            let handler =
                EventHandler::Enqueue { key, queue: self.ready_items.clone(), sought_events };
            file.wait_async(current_task, &self.waiter, sought_events, handler);
            let current_events = file.query_events(current_task)? & sought_events;
            if !current_events.is_empty() {
                self.ready_items.lock().push_back(ReadyItem { key, events: current_events });
            }
        } else {
            self.ready_items.lock().push_back(ReadyItem { key, events: FdEvents::POLLNVAL });
        }
        Ok(())
    }

    pub fn wait(
        &self,
        current_task: &mut CurrentTask,
        signal_mask: Option<SigSet>,
        deadline: zx::MonotonicInstant,
    ) -> Result<(), Errno> {
        if self.ready_items.lock().is_empty() {
            // When wait_until() returns Ok() it means there was a wake up; however there may not
            // be a ready item, for example if waiting on a sync file with multiple sync points.
            // Keep waiting until there's at least one ready item.
            let signal_mask = signal_mask.unwrap_or_else(|| current_task.read().signal_mask());
            let mut result = current_task.wait_with_temporary_mask(signal_mask, |current_task| {
                self.waiter.wait_until(current_task, deadline)
            });
            loop {
                match result {
                    Err(err) if err == ETIMEDOUT => return Ok(()),
                    Ok(()) => {
                        if !self.ready_items.lock().is_empty() {
                            break;
                        }
                    }
                    result => result?,
                };
                result = self.waiter.wait_until(current_task, deadline);
            }
        }
        Ok(())
    }
}

pub fn poll(
    current_task: &mut CurrentTask,
    user_pollfds: UserRef<pollfd>,
    num_fds: i32,
    mask: Option<SigSet>,
    deadline: zx::MonotonicInstant,
) -> Result<usize, Errno> {
    if num_fds < 0 || num_fds as u64 > current_task.thread_group().get_rlimit(Resource::NOFILE) {
        return error!(EINVAL);
    }

    let mut pollfds =
        current_task.read_objects_to_smallvec::<pollfd, 16>(user_pollfds, num_fds as usize)?;
    for poll_descriptor in &mut pollfds {
        poll_descriptor.revents = 0;
    }

    // Like Linux, only register for notifications if the call may block.
    if let Some(num_ready) = poll_without_waiting(current_task, &mut pollfds, mask, deadline)? {
        write_pollfds(current_task, user_pollfds, &pollfds)?;
        return Ok(num_ready);
    }

    let waiter = FileWaiter::<usize>::default();
    for (index, poll_descriptor) in pollfds.iter().enumerate() {
        if poll_descriptor.fd < 0 {
            continue;
        }
        let file = current_task.get_file(FdNumber::from_raw(poll_descriptor.fd)).ok();
        waiter.add(
            current_task,
            index,
            file.as_ref(),
            FdEvents::from_bits_truncate(poll_descriptor.events as u32),
        )?;
    }

    waiter.wait(current_task, mask, deadline)?;

    let mut ready_items = waiter.ready_items.lock();
    let mut num_ready = 0;
    for ReadyItem { key: ready_key, events: ready_events } in ready_items.drain(..) {
        let ready_key = assert_matches::assert_matches!(
            ready_key,
            ReadyItemKey::Usize(v) => v
        );
        let interested_events = FdEvents::from_bits_truncate(pollfds[ready_key].events as u32)
            | FdEvents::POLLERR
            | FdEvents::POLLHUP
            | FdEvents::POLLNVAL;
        let return_events = (interested_events & ready_events).bits() as i16;
        if return_events != 0 {
            if pollfds[ready_key].revents == 0 {
                num_ready += 1;
            }
            pollfds[ready_key].revents |= return_events;
        }
    }
    drop(ready_items);

    write_pollfds(current_task, user_pollfds, &pollfds)?;

    Ok(num_ready)
}

/// Polls `pollfds` by querying their files, without creating a waiter.
///
/// Returns the number of ready entries, after setting their `revents`, if `poll` does not need to
/// block: an entry is ready or refers to an fd that is not open, or `deadline` has passed. Returns
/// `None`, leaving `pollfds` untouched, if `poll` has to wait or if a file must be waited on before
/// `query_events` reports its readiness.
fn poll_without_waiting(
    current_task: &mut CurrentTask,
    pollfds: &mut [pollfd],
    mask: Option<SigSet>,
    deadline: zx::MonotonicInstant,
) -> Result<Option<usize>, Errno> {
    let mut num_ready = 0;
    for index in 0..pollfds.len() {
        let poll_descriptor = pollfds[index];
        if poll_descriptor.fd < 0 {
            continue;
        }
        let ready_events = match current_task.get_file(FdNumber::from_raw(poll_descriptor.fd)) {
            Ok(file) => {
                if !file.can_query_events_without_wait() {
                    pollfds[..index].iter_mut().for_each(|p| p.revents = 0);
                    return Ok(None);
                }
                let sought_events = FdEvents::from_bits_truncate(poll_descriptor.events as u32)
                    | FdEvents::POLLERR
                    | FdEvents::POLLHUP;
                file.query_events(current_task)? & sought_events
            }
            Err(_) => FdEvents::POLLNVAL,
        };
        if !ready_events.is_empty() {
            pollfds[index].revents = ready_events.bits() as i16;
            num_ready += 1;
        }
    }
    if num_ready == 0 {
        if !deadline_has_passed(deadline) {
            return Ok(None);
        }
        finish_wait_without_waiter(current_task, mask)?;
    }
    Ok(Some(num_ready))
}

fn write_pollfds(
    current_task: &CurrentTask,
    user_pollfds: UserRef<pollfd>,
    pollfds: &[pollfd],
) -> Result<(), Errno> {
    current_task.write_objects(user_pollfds, pollfds)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::{MemoryAccessor, PAGE_SIZE};
    use crate::testing::{map_memory, spawn_kernel_and_run};
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::FileMode;
    use starnix_uapi::open_flags::OpenFlags;

    #[::fuchsia::test]
    fn test_fstatat_lookup_flags_imply_no_automount() {
        for flags in [
            0,
            AT_SYMLINK_NOFOLLOW,
            AT_EMPTY_PATH,
            AT_NO_AUTOMOUNT,
            AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT,
        ] {
            let lookup_flags = LookupFlags::for_fstatat(flags).expect("valid fstatat flags");
            assert!(!lookup_flags.automount, "flags {flags:#x}");
            assert_eq!(
                lookup_flags.allow_empty_path,
                flags & AT_EMPTY_PATH != 0,
                "flags {flags:#x}"
            );
            let symlink_mode = if flags & AT_SYMLINK_NOFOLLOW != 0 {
                SymlinkMode::NoFollow
            } else {
                SymlinkMode::Follow
            };
            assert_eq!(lookup_flags.symlink_mode, symlink_mode, "flags {flags:#x}");
        }
        assert_eq!(LookupFlags::for_fstatat(AT_SYMLINK_FOLLOW).unwrap_err(), errno!(EINVAL));

        // statx(2) still asks for an automount unless the caller passes AT_NO_AUTOMOUNT.
        assert!(LookupFlags::from(StatxFlags::empty()).automount);
        assert!(!LookupFlags::from(StatxFlags::AT_NO_AUTOMOUNT).automount);
    }

    #[::fuchsia::test]
    async fn test_lookup_at_directory() {
        spawn_kernel_and_run(async |current_task| {
            let dir_path = b"testdir\0";
            let dir_path_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(dir_path_addr, dir_path).expect("failed to write path");
            let dir_user_path = UserCString::new(dir_path_addr);
            lookup_parent_at(
                &current_task,
                FdNumber::AT_FDCWD,
                dir_user_path,
                |_, parent, basename| {
                    parent.create_node(
                        &current_task,
                        basename,
                        FileMode::ALLOW_ALL.with_type(FileMode::IFDIR),
                        DeviceId::NONE,
                    )
                },
            )
            .unwrap();

            let file_path = b"testfile\0";
            let file_path_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(file_path_addr, file_path).expect("failed to write path");
            let file_user_path = UserCString::new(file_path_addr);
            current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    "testfile".into(),
                    OpenFlags::CREAT | OpenFlags::RDWR,
                    FileMode::ALLOW_ALL,
                    ResolveFlags::empty(),
                )
                .unwrap();

            // Directory lookup on directory succeeds.
            assert!(
                lookup_at(
                    &current_task,
                    FdNumber::AT_FDCWD,
                    dir_user_path,
                    LookupFlags::directory()
                )
                .is_ok()
            );

            // Directory lookup on regular file fails with ENOTDIR.
            let error = lookup_at(
                &current_task,
                FdNumber::AT_FDCWD,
                file_user_path,
                LookupFlags::directory(),
            )
            .unwrap_err();
            assert_eq!(error, errno!(ENOTDIR));
        })
        .await;
    }
}
