// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::mm::MemoryAccessorExt;
use starnix_core::task::{CurrentTask, confirm_fs_syscall_trace_if};
use starnix_core::time::TimeSpecPtr;
use starnix_core::vfs::pipe::PipeFileObject;
use starnix_core::vfs::syscalls::{LookupFlags, lookup_at};
use starnix_core::vfs::{FallocMode, FdNumber, TimeUpdateType};
use starnix_logging::track_stub;
use starnix_types::time::time_from_timespec;
use starnix_uapi::errors::Errno;
use starnix_uapi::inotify_mask::InotifyMask;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::UserCString;
use starnix_uapi::{
    AT_EMPTY_PATH, AT_SYMLINK_NOFOLLOW, POSIX_FADV_DONTNEED, POSIX_FADV_NOREUSE, POSIX_FADV_NORMAL,
    POSIX_FADV_RANDOM, POSIX_FADV_SEQUENTIAL, POSIX_FADV_WILLNEED, errno, error, off_t, timespec,
};

// Constants from bionic/libc/include/sys/stat.h
const UTIME_NOW: i64 = 0x3fffffff;
const UTIME_OMIT: i64 = 0x3ffffffe;

pub fn sys_truncate(
    current_task: &CurrentTask,
    user_path: UserCString,
    length: off_t,
) -> Result<(), Errno> {
    let length = length.try_into().map_err(|_| errno!(EINVAL))?;
    let name = lookup_at(current_task, FdNumber::AT_FDCWD, user_path, LookupFlags::default())?;
    name.truncate(current_task, length)?;
    Ok(())
}

pub fn sys_ftruncate(current_task: &CurrentTask, fd: FdNumber, length: off_t) -> Result<(), Errno> {
    let length = length.try_into().map_err(|_| errno!(EINVAL))?;
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    file.ftruncate(current_task, length)?;
    Ok(())
}

pub fn sys_fadvise64(
    current_task: &CurrentTask,
    fd: FdNumber,
    offset: off_t,
    len: off_t,
    advice: u32,
) -> Result<(), Errno> {
    match advice {
        POSIX_FADV_NORMAL => track_stub!(TODO("https://fxbug.dev/297434181"), "POSIX_FADV_NORMAL"),
        POSIX_FADV_RANDOM => track_stub!(TODO("https://fxbug.dev/297434181"), "POSIX_FADV_RANDOM"),
        POSIX_FADV_SEQUENTIAL => {
            track_stub!(TODO("https://fxbug.dev/297434181"), "POSIX_FADV_SEQUENTIAL")
        }
        POSIX_FADV_WILLNEED => {
            track_stub!(TODO("https://fxbug.dev/297434181"), "POSIX_FADV_WILLNEED")
        }
        POSIX_FADV_DONTNEED => {
            track_stub!(TODO("https://fxbug.dev/297434181"), "POSIX_FADV_DONTNEED")
        }
        POSIX_FADV_NOREUSE => {
            track_stub!(TODO("https://fxbug.dev/297434181"), "POSIX_FADV_NOREUSE")
        }
        _ => {
            track_stub!(TODO("https://fxbug.dev/322875684"), "fadvise64 unknown advice", advice);
            return error!(EINVAL);
        }
    }

    if offset < 0 || len < 0 {
        return error!(EINVAL);
    }

    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    // fadvise does not work on pipes.
    if file.downcast_file::<PipeFileObject>().is_some() {
        return error!(ESPIPE);
    }

    // fadvise does not work on paths.
    if file.flags().contains(OpenFlags::PATH) {
        return error!(EBADF);
    }

    Ok(())
}

pub fn sys_fallocate(
    current_task: &CurrentTask,
    fd: FdNumber,
    mode: u32,
    offset: off_t,
    len: off_t,
) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());

    // Offset must not be less than 0.
    // Length must not be less than or equal to 0.
    // See https://man7.org/linux/man-pages/man2/fallocate.2.html#ERRORS
    if offset < 0 || len <= 0 {
        return error!(EINVAL);
    }

    let mode = FallocMode::from_bits(mode).ok_or_else(|| errno!(EINVAL))?;
    file.fallocate(current_task, mode, offset as u64, len as u64)?;

    Ok(())
}

pub fn sys_utimensat(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    user_times: TimeSpecPtr,
    flags: u32,
) -> Result<(), Errno> {
    let (atime, mtime) = if user_times.addr().is_null() {
        // If user_times is null, the timestamps are updated to the current time.
        (TimeUpdateType::Now, TimeUpdateType::Now)
    } else {
        let ts = current_task.read_objects_to_vec(user_times, 2)?;
        let atime = ts[0];
        let mtime = ts[1];
        let parse_timespec = |spec: timespec| match spec.tv_nsec {
            UTIME_NOW => Ok(TimeUpdateType::Now),
            UTIME_OMIT => Ok(TimeUpdateType::Omit),
            _ => time_from_timespec(spec).map(TimeUpdateType::Time),
        };
        (parse_timespec(atime)?, parse_timespec(mtime)?)
    };

    if let (TimeUpdateType::Omit, TimeUpdateType::Omit) = (atime, mtime) {
        return Ok(());
    };

    // From `utimensat(2)`:
    //
    //   On Linux, futimens() is a library function implemented on top of
    //   the utimensat() system call.  To support this, the Linux
    //   utimensat() system call implements a nonstandard feature: if
    //   pathname is NULL, then the call modifies the timestamps of the
    //   file referred to by the file descriptor dirfd (which may refer to
    //   any type of file).
    //
    //   EFAULT times pointed to an invalid address; or, dirfd was
    //          AT_FDCWD, and pathname is NULL or an invalid address.
    //
    //   EINVAL Invalid value in flags.
    //
    //   EINVAL pathname is NULL, dirfd is not AT_FDCWD, and flags
    //          contains AT_SYMLINK_NOFOLLOW.
    //
    // From `open(2)` (`O_PATH`):
    //
    //   The file itself is not opened, and other file operations (e.g.,
    //   read(2), write(2), fchmod(2), fchown(2), fgetxattr(2), ioctl(2),
    //   mmap(2)) fail with the error EBADF.
    //
    // Because a `NULL` pathname operates directly on the open file referred to by
    // `dir_fd` rather than performing path resolution relative to `dir_fd`,
    // look up `dir_fd` via `current_task.files().get` (which rejects `O_PATH` file descriptors
    // with `EBADF`) instead of `CurrentTask::resolve_dir_fd` (which calls
    // `get_allowing_opath`).
    let name = if user_path.addr().is_null() {
        if dir_fd == FdNumber::AT_FDCWD {
            return error!(EFAULT);
        }
        if flags != 0 {
            return error!(EINVAL);
        }
        let file = current_task.get_file(dir_fd)?;
        confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
        file.name.clone()
    } else {
        let lookup_flags = LookupFlags::from_bits(flags, AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW)?;
        lookup_at(current_task, dir_fd, user_path, lookup_flags)?
    };
    name.entry.node.update_atime_mtime(current_task, &name.mount, atime, mtime)?;
    let event_mask = match (atime, mtime) {
        (_, TimeUpdateType::Omit) => InotifyMask::ACCESS,
        (TimeUpdateType::Omit, _) => InotifyMask::MODIFY,
        (_, _) => InotifyMask::ATTRIB,
    };
    name.entry.notify_ignoring_excl_unlink(event_mask);
    Ok(())
}

pub fn sys_readahead(
    current_task: &CurrentTask,
    fd: FdNumber,
    offset: off_t,
    length: usize,
) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    // Allow only non-negative values of `offset`. Some versions of Linux allow it to be negative,
    // but GVisor tests require `readahead()` to fail in this case.
    let offset: usize = offset.try_into().map_err(|_| errno!(EINVAL))?;
    file.readahead(current_task, offset, length)
}
