// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::task::{CurrentTask, confirm_fs_syscall_trace, confirm_fs_syscall_trace_if};
use starnix_core::vfs::{FdNumber, checked_add_offset_and_length};
use starnix_uapi::errors::Errno;
use starnix_uapi::{error, off_t, uapi};

pub fn sys_sync(current_task: &CurrentTask) -> Result<(), Errno> {
    confirm_fs_syscall_trace();
    current_task.kernel().mounts.sync_all(current_task)
}

pub fn sys_syncfs(current_task: &CurrentTask, fd: FdNumber) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    file.fs.sync(current_task)
}

pub fn sys_fsync(current_task: &CurrentTask, fd: FdNumber) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    file.sync(current_task)
}

pub fn sys_fdatasync(current_task: &CurrentTask, fd: FdNumber) -> Result<(), Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    file.data_sync(current_task)
}

pub fn sys_sync_file_range(
    current_task: &CurrentTask,
    fd: FdNumber,
    offset: off_t,
    length: off_t,
    flags: u32,
) -> Result<(), Errno> {
    const KNOWN_FLAGS: u32 = uapi::SYNC_FILE_RANGE_WAIT_BEFORE
        | uapi::SYNC_FILE_RANGE_WRITE
        | uapi::SYNC_FILE_RANGE_WAIT_AFTER;
    if flags & !KNOWN_FLAGS != 0 {
        return error!(EINVAL);
    }

    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());

    if offset < 0 || length < 0 {
        return error!(EINVAL);
    }

    checked_add_offset_and_length(offset as usize, length as usize)?;

    // From <https://linux.die.net/man/2/sync_file_range>:
    //
    //   fd refers to something other than a regular file, a block device, a directory, or a symbolic link.
    let mode = file.node().info().mode;
    if !mode.is_reg() && !mode.is_blk() && !mode.is_dir() && !mode.is_lnk() {
        return error!(ESPIPE);
    }

    if flags == 0 {
        return Ok(());
    }

    // Syncing the whole file is much more than we need for sync_file_range, which only needs to
    // sync the specified data range.
    file.data_sync(current_task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::FdFlags;
    use starnix_uapi::open_flags::OpenFlags;

    #[::fuchsia::test]
    async fn test_sys_sync() -> Result<(), Errno> {
        spawn_kernel_and_run(async |current_task| {
            sys_sync(current_task)?;
            Ok(())
        })
        .await
    }

    #[::fuchsia::test]
    async fn test_sys_syncfs() -> Result<(), Errno> {
        spawn_kernel_and_run(async |current_task| {
            let file_handle = current_task.open_file(".".into(), OpenFlags::RDONLY)?;
            let fd = current_task.add_file(file_handle, FdFlags::empty())?;
            sys_syncfs(current_task, fd)?;
            Ok(())
        })
        .await
    }
}
