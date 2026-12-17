// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::mm::IOVecPtr;
use starnix_core::task::{CurrentTask, confirm_fs_syscall_trace_if};
use starnix_core::vfs::syscalls::{do_pread, do_pwrite, do_read, do_readv, do_write, do_writev};
use starnix_core::vfs::{FdNumber, SeekTarget};
use starnix_syscalls::SyscallArg;
use starnix_uapi::errors::Errno;
use starnix_uapi::off_t;
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::user_value::UserValue;

pub fn sys_read(
    current_task: &CurrentTask,
    fd: FdNumber,
    address: UserAddress,
    length: usize,
) -> Result<usize, Errno> {
    do_read(current_task, fd, address, length)
}

pub fn sys_write(
    current_task: &CurrentTask,
    fd: FdNumber,
    address: UserAddress,
    length: usize,
) -> Result<usize, Errno> {
    do_write(current_task, fd, address, length)
}

pub fn sys_pread64(
    current_task: &CurrentTask,
    fd: FdNumber,
    address: UserAddress,
    length: usize,
    offset: off_t,
) -> Result<usize, Errno> {
    do_pread(current_task, fd, address, length, offset)
}

pub fn sys_pwrite64(
    current_task: &CurrentTask,
    fd: FdNumber,
    address: UserAddress,
    length: usize,
    offset: off_t,
) -> Result<usize, Errno> {
    do_pwrite(current_task, fd, address, length, offset)
}

pub fn sys_readv(
    current_task: &CurrentTask,
    fd: FdNumber,
    iovec_addr: IOVecPtr,
    iovec_count: UserValue<i32>,
) -> Result<usize, Errno> {
    do_readv(current_task, fd, iovec_addr, iovec_count, None, 0)
}

pub fn sys_preadv(
    current_task: &CurrentTask,
    fd: FdNumber,
    iovec_addr: IOVecPtr,
    iovec_count: UserValue<i32>,
    offset: off_t,
) -> Result<usize, Errno> {
    do_readv(current_task, fd, iovec_addr, iovec_count, Some(offset), 0)
}

pub fn sys_preadv2(
    current_task: &CurrentTask,
    fd: FdNumber,
    iovec_addr: IOVecPtr,
    iovec_count: UserValue<i32>,
    offset: off_t,
    _unused: SyscallArg, // On 32-bit systems, holds the upper 32 bits of offset.
    flags: u32,
) -> Result<usize, Errno> {
    let offset = if offset == -1 { None } else { Some(offset) };
    do_readv(current_task, fd, iovec_addr, iovec_count, offset, flags)
}

pub fn sys_writev(
    current_task: &CurrentTask,
    fd: FdNumber,
    iovec_addr: IOVecPtr,
    iovec_count: UserValue<i32>,
) -> Result<usize, Errno> {
    do_writev(current_task, fd, iovec_addr, iovec_count, None, 0)
}

pub fn sys_pwritev(
    current_task: &CurrentTask,
    fd: FdNumber,
    iovec_addr: IOVecPtr,
    iovec_count: UserValue<i32>,
    offset: off_t,
) -> Result<usize, Errno> {
    do_writev(current_task, fd, iovec_addr, iovec_count, Some(offset), 0)
}

pub fn sys_pwritev2(
    current_task: &CurrentTask,
    fd: FdNumber,
    iovec_addr: IOVecPtr,
    iovec_count: UserValue<i32>,
    offset: off_t,
    _unused: SyscallArg, // On 32-bit systems, holds the upper 32 bits of offset.
    flags: u32,
) -> Result<usize, Errno> {
    let offset = if offset == -1 { None } else { Some(offset) };
    do_writev(current_task, fd, iovec_addr, iovec_count, offset, flags)
}

pub fn sys_lseek(
    current_task: &CurrentTask,
    fd: FdNumber,
    offset: off_t,
    whence: u32,
) -> Result<off_t, Errno> {
    let file = current_task.get_file(fd)?;
    confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    file.seek(current_task, SeekTarget::from_raw(whence, offset)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::buffers::VecInputBuffer;
    use starnix_uapi::file_mode::FileMode;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::vfs::ResolveFlags;
    use starnix_uapi::{SEEK_CUR, SEEK_END, SEEK_SET, error};

    #[::fuchsia::test]
    async fn test_sys_lseek() -> Result<(), Errno> {
        spawn_kernel_and_run(async |current_task| {
            let fd = FdNumber::from_raw(10);
            let file_handle = current_task.open_file_at(
                FdNumber::AT_FDCWD,
                "testfile.txt".into(),
                OpenFlags::RDWR | OpenFlags::CREAT,
                FileMode::ALLOW_ALL,
                ResolveFlags::empty(),
            )?;
            file_handle.write_at(current_task, 0, &mut VecInputBuffer::new(b"hello world\n"))?;
            let file_size = file_handle.node().stat(current_task).unwrap().st_size;
            current_task.files().insert(current_task, fd, file_handle).unwrap();

            assert_eq!(sys_lseek(current_task, fd, 0, SEEK_CUR)?, 0);
            assert_eq!(sys_lseek(current_task, fd, 1, SEEK_CUR)?, 1);
            assert_eq!(sys_lseek(current_task, fd, 3, SEEK_SET)?, 3);
            assert_eq!(sys_lseek(current_task, fd, -3, SEEK_CUR)?, 0);
            assert_eq!(sys_lseek(current_task, fd, 0, SEEK_END)?, file_size);
            assert_eq!(sys_lseek(current_task, fd, -5, SEEK_SET), error!(EINVAL));

            // Make sure that the failed call above did not change the offset.
            assert_eq!(sys_lseek(current_task, fd, 0, SEEK_CUR)?, file_size);

            // Prepare for an overflow.
            assert_eq!(sys_lseek(current_task, fd, 3, SEEK_SET)?, 3);

            // Check for overflow.
            assert_eq!(sys_lseek(current_task, fd, i64::MAX, SEEK_CUR), error!(EINVAL));

            Ok(())
        })
        .await
    }
}
