// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::mm::MemoryAccessorExt;
use starnix_core::security;
use starnix_core::task::{CurrentTask, confirm_fs_syscall_trace_if};
use starnix_core::vfs::pipe::new_pipe;
use starnix_core::vfs::syscalls::get_fd_flags;
use starnix_core::vfs::{
    FdFlags, FdNumber, FileAsyncOwner, FlockOperation, RecordLockCommand, TargetFdNumber, new_memfd,
};
use starnix_logging::{log_trace, track_stub};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_uapi::auth::CAP_LEASE;
use starnix_uapi::errors::{ENAMETOOLONG, Errno};
use starnix_uapi::file_lease::FileLeaseType;
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::seal_flags::SealFlags;
use starnix_uapi::user_address::{UserAddress, UserCString, UserRef};
use starnix_uapi::{
    CLOSE_RANGE_CLOEXEC, CLOSE_RANGE_UNSHARE, F_ADD_SEALS, F_DUPFD, F_DUPFD_CLOEXEC, F_GET_SEALS,
    F_GETFD, F_GETFL, F_GETLEASE, F_GETLK, F_GETLK64, F_GETOWN, F_GETOWN_EX, F_OFD_GETLK,
    F_OFD_SETLK, F_OFD_SETLKW, F_SETFD, F_SETFL, F_SETLEASE, F_SETLK, F_SETLK64, F_SETLKW,
    F_SETLKW64, F_SETOWN, F_SETOWN_EX, F_SETSIG, FIOCLEX, FIONCLEX, MFD_ALLOW_SEALING, MFD_CLOEXEC,
    MFD_EXEC, MFD_HUGE_MASK, MFD_HUGE_SHIFT, MFD_HUGETLB, MFD_NOEXEC_SEAL, O_CLOEXEC,
    O_NOTIFICATION_PIPE, errno, error, uapi,
};

pub fn sys_close(current_task: &CurrentTask, fd: FdNumber) -> Result<(), Errno> {
    current_task.files().close(fd)?;
    Ok(())
}

pub fn sys_close_range(
    current_task: &CurrentTask,
    first: u32,
    last: u32,
    flags: u32,
) -> Result<(), Errno> {
    // From close_range(2): "EINVAL: flags is not valid, or first is greater than last."
    if first > last || flags & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) != 0 {
        return error!(EINVAL);
    }
    // CLOSE_RANGE_UNSHARE: "Unshare the specified file descriptors from any other processes
    // before closing them."
    if flags & CLOSE_RANGE_UNSHARE != 0 {
        current_task.running_state().unshare_files(current_task);
    }
    let files = current_task.files();
    let range = first..=last;
    if flags & CLOSE_RANGE_CLOEXEC != 0 {
        // CLOSE_RANGE_CLOEXEC: "Set the close-on-exec flag on the specified file descriptors,
        // rather than immediately closing them."
        files.retain(|fd, fd_flags| {
            if range.contains(&(fd.raw() as u32)) {
                *fd_flags |= FdFlags::CLOEXEC;
            }
            true
        });
    } else {
        files.retain(|fd, _| !range.contains(&(fd.raw() as u32)));
    }
    Ok(())
}

pub fn sys_fcntl(
    current_task: &CurrentTask,
    fd: FdNumber,
    cmd: u32,
    arg: u64,
) -> Result<SyscallResult, Errno> {
    let file = match cmd {
        F_DUPFD | F_DUPFD_CLOEXEC | F_GETFD | F_SETFD | F_GETFL => {
            current_task.get_file_allowing_opath(fd)?
        }
        _ => current_task.get_file(fd)?,
    };

    security::check_file_fcntl_access(current_task, &file, cmd, arg)?;

    match cmd {
        F_DUPFD | F_DUPFD_CLOEXEC => {
            let fd_number = arg as i32;
            let flags = if cmd == F_DUPFD_CLOEXEC { FdFlags::CLOEXEC } else { FdFlags::empty() };
            let newfd = current_task.files().duplicate(
                current_task,
                fd,
                TargetFdNumber::Minimum(FdNumber::from_raw(fd_number)),
                flags,
            )?;
            Ok(newfd.into())
        }
        F_GETOWN => Ok(file.get_async_owner().get_owner().into()),
        F_GETOWN_EX => {
            let owner = file.get_async_owner().get_owner_ex();
            let user_owner = UserRef::<uapi::f_owner_ex>::new(UserAddress::from(arg));
            current_task.write_object(user_owner, &owner)?;
            Ok(SUCCESS)
        }
        F_SETOWN => {
            let pid = (arg as u32) as i32;
            let owner = FileAsyncOwner::new(current_task, pid)?;
            // TODO: https://fxbug.dev/364569860 - Integrate with LSM file_setfowner hook.
            file.set_async_owner(owner);
            Ok(SUCCESS)
        }
        F_SETOWN_EX => {
            let user_owner = UserRef::<uapi::f_owner_ex>::new(UserAddress::from(arg));
            let requested_owner = current_task.read_object(user_owner)?;
            let owner = FileAsyncOwner::new_ex(current_task, requested_owner)?;
            file.set_async_owner(owner);
            Ok(SUCCESS)
        }
        F_GETFD => Ok(current_task.files().get_fd_flags_allowing_opath(fd)?.into()),
        F_SETFD => {
            current_task
                .files()
                .set_fd_flags_allowing_opath(fd, FdFlags::from_bits_truncate(arg as u32))?;
            Ok(SUCCESS)
        }
        F_GETFL => {
            // O_PATH allowed for:
            //
            //   Retrieving open file status flags using the fcntl(2)
            //   F_GETFL operation: the returned flags will include the
            //   bit O_PATH.
            //
            // See https://man7.org/linux/man-pages/man2/open.2.html
            Ok(file.flags().into())
        }
        F_SETFL => {
            let settable_flags = OpenFlags::APPEND
                | OpenFlags::DIRECT
                | OpenFlags::NOATIME
                | OpenFlags::NONBLOCK
                | OpenFlags::ASYNC;
            let requested_flags =
                OpenFlags::from_bits_truncate((arg as u32) & settable_flags.bits());

            // If `NOATIME` flag is being set then check that it's allowed.
            if requested_flags.contains(OpenFlags::NOATIME)
                && !file.flags().contains(OpenFlags::NOATIME)
            {
                file.name.check_o_noatime_allowed(current_task)?;
            }

            file.update_file_flags(requested_flags, settable_flags);
            Ok(SUCCESS)
        }
        F_SETLK | F_SETLKW | F_GETLK => {
            let flock_ref = UserRef::<uapi::flock>::new(UserAddress::from(arg));
            let flock = current_task.read_object(flock_ref)?;
            let cmd = RecordLockCommand::from_raw(cmd).ok_or_else(|| errno!(EINVAL))?;
            if let Some(flock) = file.record_lock(current_task, cmd, flock)? {
                current_task.write_object(flock_ref, &flock)?;
            }
            Ok(SUCCESS)
        }
        F_SETLK64 | F_SETLKW64 | F_GETLK64 | F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW => {
            let flock_ref = UserRef::<uapi::flock>::new(UserAddress::from(arg));
            let flock = current_task.read_object(flock_ref)?;
            let cmd = RecordLockCommand::from_raw(cmd).ok_or_else(|| errno!(EINVAL))?;
            if let Some(flock) = file.record_lock(current_task, cmd, flock)? {
                current_task.write_object(flock_ref, &flock)?;
            }
            Ok(SUCCESS)
        }
        F_ADD_SEALS => {
            if !file.can_write() {
                // Cannot add seals if the file is not writable
                return error!(EPERM);
            }
            let node = file.node();
            let mut flags = SealFlags::from_bits_truncate(arg as u32);
            // Hold `node.info()` across `node.write_guard_state.lock()` when adding `F_SEAL_EXEC`
            // so concurrent `chmod` updates serialize with checking execute mode bits.
            let _info = flags.contains(SealFlags::NO_EXEC).then(|| {
                let info = node.info();
                if info.mode.intersects(FileMode::IXUSR | FileMode::IXGRP | FileMode::IXOTH) {
                    flags |= SealFlags::SHRINK
                        | SealFlags::GROW
                        | SealFlags::WRITE
                        | SealFlags::FUTURE_WRITE;
                }
                info
            });
            let mut state = node.write_guard_state.lock();
            state.try_add_seal(flags)?;
            Ok(SUCCESS)
        }
        F_GET_SEALS => {
            let state = file.name.entry.node.write_guard_state.lock();
            Ok(state.get_seals()?.into())
        }
        F_SETLEASE => {
            let fsuid = current_task.current_creds().fsuid;
            if fsuid != file.node().info().uid {
                security::check_task_capable(current_task, CAP_LEASE)?;
            }
            let lease = FileLeaseType::from_bits(arg as u32)?;
            file.set_lease(current_task, lease)?;
            Ok(SUCCESS)
        }
        F_GETLEASE => Ok(file.get_lease().into()),
        F_SETSIG => {
            track_stub!(TODO("https://fxbug.dev/437972675"), "F_SETSIG");
            return error!(EINVAL);
        }
        _ => file.fcntl(current_task, cmd, arg),
    }
}

#[cfg(target_arch = "x86_64")]
pub fn sys_pipe(current_task: &CurrentTask, user_pipe: UserRef<FdNumber>) -> Result<(), Errno> {
    sys_pipe2(current_task, user_pipe, 0)
}

pub fn sys_pipe2(
    current_task: &CurrentTask,
    user_pipe: UserRef<FdNumber>,
    flags: u32,
) -> Result<(), Errno> {
    let supported_file_flags = OpenFlags::NONBLOCK | OpenFlags::DIRECT;
    // Unknown flags take precedence over `O_NOTIFICATION_PIPE` and fail with EINVAL.
    if flags & !(O_CLOEXEC | O_NOTIFICATION_PIPE | supported_file_flags.bits()) != 0 {
        return error!(EINVAL);
    }
    if flags & O_NOTIFICATION_PIPE != 0 {
        // Since Starnix doesn't support notifications (CONFIG_WATCH_QUEUE) and
        // O_NOTIFICATION_PIPE was passed in flags, return ENOPKG (see pipe(2)).
        return error!(ENOPKG);
    }
    let (read, write) = new_pipe(current_task)?;

    let file_flags = OpenFlags::from_bits_truncate(flags & supported_file_flags.bits());
    read.update_file_flags(file_flags, supported_file_flags);
    write.update_file_flags(file_flags, supported_file_flags);

    let fd_flags = get_fd_flags(flags);
    let fd_read = current_task.add_file(read, fd_flags)?;
    let fd_write = current_task.add_file(write, fd_flags)?;
    log_trace!("pipe2 -> [{:#x}, {:#x}]", fd_read.raw(), fd_write.raw());

    current_task.write_object(user_pipe, &fd_read)?;
    let user_pipe = user_pipe.next()?;
    current_task.write_object(user_pipe, &fd_write)?;

    Ok(())
}

pub fn sys_ioctl(
    current_task: &CurrentTask,
    fd: FdNumber,
    request: u32,
    arg: SyscallArg,
) -> Result<SyscallResult, Errno> {
    match request {
        FIOCLEX | FIONCLEX => {
            current_task.files().ioctl_fd_flags(current_task, fd, request)?;
            Ok(SUCCESS)
        }
        _ => {
            let file = current_task.get_file(fd)?;
            confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
            file.ioctl(current_task, request, arg)
        }
    }
}

pub fn sys_dup(current_task: &CurrentTask, oldfd: FdNumber) -> Result<FdNumber, Errno> {
    current_task.files().duplicate(current_task, oldfd, TargetFdNumber::Default, FdFlags::empty())
}

#[cfg(target_arch = "x86_64")]
pub fn sys_dup2(
    current_task: &CurrentTask,
    oldfd: FdNumber,
    newfd: FdNumber,
) -> Result<FdNumber, Errno> {
    if oldfd == newfd {
        // O_PATH allowed for:
        //
        //  Duplicating the file descriptor (dup(2), fcntl(2)
        //  F_DUPFD, etc.).
        //
        // See https://man7.org/linux/man-pages/man2/open.2.html
        current_task.files().get_allowing_opath(oldfd)?;
        return Ok(newfd);
    }
    sys_dup3(current_task, oldfd, newfd, 0)
}

pub fn sys_dup3(
    current_task: &CurrentTask,
    oldfd: FdNumber,
    newfd: FdNumber,
    flags: u32,
) -> Result<FdNumber, Errno> {
    if oldfd == newfd {
        return error!(EINVAL);
    }
    if flags & !O_CLOEXEC != 0 {
        return error!(EINVAL);
    }
    let fd_flags = get_fd_flags(flags);
    current_task.files().duplicate(
        current_task,
        oldfd,
        TargetFdNumber::Specific(newfd),
        fd_flags,
    )?;
    Ok(newfd)
}

/// A memfd file descriptor cannot have a name longer than 250 bytes, including
/// the null terminator.
///
/// See Errors section of https://man7.org/linux/man-pages/man2/memfd_create.2.html
const MEMFD_NAME_MAX_LEN: usize = 250;

pub fn sys_memfd_create(
    current_task: &CurrentTask,
    user_name: UserCString,
    flags: u32,
) -> Result<FdNumber, Errno> {
    const HUGE_SHIFTED_MASK: u32 = MFD_HUGE_MASK << MFD_HUGE_SHIFT;

    if flags
        & !(MFD_CLOEXEC
            | MFD_ALLOW_SEALING
            | MFD_HUGETLB
            | HUGE_SHIFTED_MASK
            | MFD_NOEXEC_SEAL
            | MFD_EXEC)
        != 0
    {
        track_stub!(TODO("https://fxbug.dev/322875665"), "memfd_create unknown flags", flags);
        return error!(EINVAL);
    }

    if flags & MFD_NOEXEC_SEAL != 0 && flags & MFD_EXEC != 0 {
        return error!(EINVAL);
    }

    let _huge_page_size = if flags & MFD_HUGETLB != 0 {
        Some(flags & HUGE_SHIFTED_MASK)
    } else {
        if flags & HUGE_SHIFTED_MASK != 0 {
            return error!(EINVAL);
        }
        None
    };

    let name = current_task
        .read_c_string_to_vec(user_name, MEMFD_NAME_MAX_LEN)
        .map_err(|e| if e == ENAMETOOLONG { errno!(EINVAL) } else { e })?;

    // This behavior matches MEMFD_NOEXEC_SCOPE_EXEC, which states:
    //   > memfd_create() without MFD_EXEC nor MFD_NOEXEC_SEAL acts like MFD_EXEC was set.
    //
    // This behavior can be changed on Linux via sysctl vm.memfd_noexec, which is pid namespaced.
    // We do not currently support changing this behavior.
    let seals = if flags & MFD_NOEXEC_SEAL != 0 {
        SealFlags::NO_EXEC
    } else if flags & MFD_ALLOW_SEALING != 0 {
        SealFlags::empty()
    } else {
        // Forbid sealing, by sealing the seal operation.
        SealFlags::SEAL
    };

    let file = new_memfd(current_task, name, seals, OpenFlags::RDWR)?;

    let mut fd_flags = FdFlags::empty();
    if flags & MFD_CLOEXEC != 0 {
        fd_flags |= FdFlags::CLOEXEC;
    }
    let fd = current_task.add_file(file, fd_flags)?;
    Ok(fd)
}

pub fn sys_flock(current_task: &CurrentTask, fd: FdNumber, operation: u32) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    let operation = FlockOperation::from_flags(operation)?;
    file.flock(current_task, operation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_uapi::vfs::ResolveFlags;
    use std::sync::Arc;

    #[::fuchsia::test]
    async fn test_sys_dup() -> Result<(), Errno> {
        spawn_kernel_and_run(async |current_task| {
            let file_handle = current_task.open_file_at(
                FdNumber::AT_FDCWD,
                "testfile.txt".into(),
                OpenFlags::RDWR | OpenFlags::CREAT,
                FileMode::ALLOW_ALL,
                ResolveFlags::empty(),
            )?;
            let oldfd = current_task.add_file(file_handle, FdFlags::empty())?;
            let newfd = sys_dup(current_task, oldfd)?;

            assert_ne!(oldfd, newfd);
            let files = current_task.files();
            assert!(Arc::ptr_eq(&files.get(oldfd).unwrap(), &files.get(newfd).unwrap()));

            assert_eq!(sys_dup(current_task, FdNumber::from_raw(3)), error!(EBADF));

            Ok(())
        })
        .await
    }

    #[cfg(target_arch = "x86_64")]
    #[::fuchsia::test]
    async fn test_sys_dup2() {
        // Most tests are handled by test_sys_dup3, only test the case where both fds are equals.
        spawn_kernel_and_run(async |current_task| {
            let fd = FdNumber::from_raw(42);
            assert_eq!(sys_dup2(current_task, fd, fd), error!(EBADF));
            let file_handle = current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    "testfile.txt".into(),
                    OpenFlags::RDWR | OpenFlags::CREAT,
                    FileMode::ALLOW_ALL,
                    ResolveFlags::empty(),
                )
                .expect("open_file");
            let fd = current_task.add_file(file_handle, FdFlags::empty()).expect("add");
            assert_eq!(sys_dup2(current_task, fd, fd), Ok(fd));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sys_dup3() -> Result<(), Errno> {
        spawn_kernel_and_run(async |current_task| {
            let file_handle = current_task.open_file_at(
                FdNumber::AT_FDCWD,
                "testfile.txt".into(),
                OpenFlags::RDWR | OpenFlags::CREAT,
                FileMode::ALLOW_ALL,
                ResolveFlags::empty(),
            )?;
            let oldfd = current_task.add_file(file_handle, FdFlags::empty())?;
            let newfd = FdNumber::from_raw(2);
            sys_dup3(current_task, oldfd, newfd, O_CLOEXEC)?;

            assert_ne!(oldfd, newfd);
            let files = current_task.files();
            assert!(Arc::ptr_eq(&files.get(oldfd).unwrap(), &files.get(newfd).unwrap()));
            assert_eq!(files.get_fd_flags_allowing_opath(oldfd).unwrap(), FdFlags::empty());
            assert_eq!(files.get_fd_flags_allowing_opath(newfd).unwrap(), FdFlags::CLOEXEC);

            assert_eq!(sys_dup3(current_task, oldfd, oldfd, O_CLOEXEC), error!(EINVAL));

            // Pass invalid flags.
            let invalid_flags = 1234;
            assert_eq!(sys_dup3(current_task, oldfd, newfd, invalid_flags), error!(EINVAL));

            // Makes sure that dup closes the old file handle before the fd points
            // to the new file handle.
            let second_file_handle =
                current_task.open_file("testfile.txt".into(), OpenFlags::RDONLY)?;
            let different_file_fd = current_task.add_file(second_file_handle, FdFlags::empty())?;
            assert!(!Arc::ptr_eq(
                &files.get(oldfd).unwrap(),
                &files.get(different_file_fd).unwrap()
            ));
            sys_dup3(current_task, oldfd, different_file_fd, O_CLOEXEC)?;
            assert!(Arc::ptr_eq(
                &files.get(oldfd).unwrap(),
                &files.get(different_file_fd).unwrap()
            ));

            Ok(())
        })
        .await
    }
}
