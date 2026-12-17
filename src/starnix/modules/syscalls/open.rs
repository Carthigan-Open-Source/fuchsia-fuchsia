// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::mm::{MemoryAccessorExt, PAGE_SIZE};
use starnix_core::task::CurrentTask;
use starnix_core::vfs::syscalls::get_fd_flags;
use starnix_core::vfs::{FdNumber, FileHandle};
use starnix_logging::{log_trace, track_stub};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserCString, UserRef};
use starnix_uapi::vfs::ResolveFlags;
use starnix_uapi::{O_CREAT, O_TMPFILE, errno, error, uapi};

/// A convenient wrapper for Task::open_file_at.
///
/// Reads user_path from user memory and then calls through to Task::open_file_at.
fn open_file_at(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    flags: u32,
    mode: FileMode,
    resolve_flags: ResolveFlags,
) -> Result<FileHandle, Errno> {
    let path = current_task.read_path(user_path)?;
    let mut open_flags = OpenFlags::from_bits_truncate(flags);
    // Match Linux open(2)/openat2(2) behavior: bare __O_SYNC implies O_DSYNC (i.e., full O_SYNC).
    if flags & uapi::__O_SYNC != 0 {
        open_flags |= OpenFlags::SYNC;
    }
    log_trace!(dir_fd:%, path:%; "open_file_at");
    current_task.open_file_at(dir_fd, path.as_ref(), open_flags, mode, resolve_flags)
}

fn do_openat(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    flags: u32,
    mode: FileMode,
    resolve_flags: ResolveFlags,
) -> Result<FdNumber, Errno> {
    let file = open_file_at(current_task, dir_fd, user_path, flags, mode, resolve_flags)?;
    let fd_flags = get_fd_flags(flags);
    current_task.add_file(file, fd_flags)
}

pub fn sys_openat(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    flags: u32,
    mode: FileMode,
) -> Result<FdNumber, Errno> {
    do_openat(current_task, dir_fd, user_path, flags, mode, ResolveFlags::empty())
}

pub fn sys_openat2(
    current_task: &CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    how_ref: UserRef<uapi::open_how>,
    size: usize,
) -> Result<FdNumber, Errno> {
    const EXPECTED_SIZE: usize = std::mem::size_of::<uapi::open_how>();
    if size < EXPECTED_SIZE {
        return error!(EINVAL);
    }

    let how = current_task.read_object(how_ref)?;

    // If the `size` is greater than expected, then we need to check that any extra bytes after
    // `open_how` are set to 0. This is needed to properly handle the case when `open_how` is
    // extended with new fields in the future. There is no upper limit on the buffer size, so we
    // limit size of each read to one page.
    let mut pos = EXPECTED_SIZE;
    while pos < size {
        let length = std::cmp::min(size - pos, *PAGE_SIZE as usize);
        let extra_bytes =
            current_task.read_buffer(&UserBuffer { address: (how_ref.addr() + pos)?, length })?;
        for b in extra_bytes {
            if b != 0 {
                return error!(E2BIG);
            }
        }
        pos += length;
    }

    let flags: u32 = how.flags.try_into().map_err(|_| errno!(EINVAL))?;

    // `mode` can be specified only with `O_CREAT` or `O_TMPFILE`.
    // `O_TMPFILE` is a compound flag (`__O_TMPFILE | O_DIRECTORY`), so require all of its bits;
    // plain `O_DIRECTORY` or bare `__O_TMPFILE` must not permit a non-zero `mode`.
    let allowed_mode_flags =
        if (flags & O_CREAT) != 0 || (flags & O_TMPFILE) == O_TMPFILE { 0o7777 } else { 0 };
    if (how.mode & !allowed_mode_flags) != 0 {
        return error!(EINVAL);
    }

    let mode = FileMode::from_bits(how.mode.try_into().map_err(|_| errno!(EINVAL))?);
    let resolve_flags =
        ResolveFlags::from_bits(how.resolve.try_into().map_err(|_| errno!(EINVAL))?)
            .ok_or_else(|| errno!(EINVAL))?;

    if resolve_flags.contains(ResolveFlags::BENEATH | ResolveFlags::IN_ROOT) {
        return error!(EINVAL);
    }

    if resolve_flags.contains(ResolveFlags::CACHED) {
        track_stub!(TODO("https://fxbug.dev/326474574"), "openat2: RESOLVE_CACHED");
        return error!(EAGAIN);
    }

    do_openat(current_task, dir_fd, user_path, flags, mode, resolve_flags)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_open(
    current_task: &CurrentTask,
    user_path: UserCString,
    flags: u32,
    mode: FileMode,
) -> Result<FdNumber, Errno> {
    sys_openat(current_task, FdNumber::AT_FDCWD, user_path, flags, mode)
}

// https://pubs.opengroup.org/onlinepubs/9699919799/functions/creat.html
#[cfg(target_arch = "x86_64")]
pub fn sys_creat(
    current_task: &CurrentTask,
    user_path: UserCString,
    mode: FileMode,
) -> Result<FdNumber, Errno> {
    sys_open(
        current_task,
        user_path,
        (OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC).bits(),
        mode,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::mm::MemoryAccessor;
    use starnix_core::testing::{map_memory, spawn_kernel_and_run};
    use starnix_core::vfs::FdFlags;
    use starnix_uapi::user_address::UserAddress;
    use starnix_uapi::{O_CLOEXEC, O_RDONLY};

    #[::fuchsia::test]
    async fn test_sys_open_cloexec() -> Result<(), Errno> {
        spawn_kernel_and_run(async |current_task| {
            let _file = current_task.open_file_at(
                FdNumber::AT_FDCWD,
                "testfile.txt".into(),
                OpenFlags::RDWR | OpenFlags::CREAT,
                FileMode::ALLOW_ALL,
                ResolveFlags::empty(),
            )?;
            let path_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let path = b"testfile.txt\0";
            current_task.write_memory(path_addr, path)?;
            let fd = sys_openat(
                &current_task,
                FdNumber::AT_FDCWD,
                UserCString::new(path_addr),
                O_RDONLY | O_CLOEXEC,
                FileMode::default(),
            )?;
            assert!(
                current_task.files().get_fd_flags_allowing_opath(fd)?.contains(FdFlags::CLOEXEC)
            );
            Ok(())
        })
        .await
    }

    #[cfg(target_arch = "x86_64")]
    #[::fuchsia::test]
    async fn test_sys_creat() {
        spawn_kernel_and_run(async |current_task| {
            let path_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let path = "newfile.txt";
            current_task.write_memory(path_addr, path.as_bytes()).unwrap();
            let fd =
                sys_creat(current_task, UserCString::new(path_addr), FileMode::default()).unwrap();
            let _file_handle = current_task.open_file(path.into(), OpenFlags::RDONLY).unwrap();
            assert!(
                !current_task
                    .files()
                    .get_fd_flags_allowing_opath(fd)
                    .unwrap()
                    .contains(FdFlags::CLOEXEC)
            );
        })
        .await;
    }
}
