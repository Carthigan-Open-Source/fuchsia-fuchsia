// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::security;
use starnix_core::task::CurrentTask;
use starnix_core::vfs::pidfd::new_pidfd;
use starnix_core::vfs::{FdFlags, FdNumber};
use starnix_uapi::auth::PTRACE_MODE_ATTACH_REALCREDS;
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::{PIDFD_NONBLOCK, error, pid_t};

pub fn sys_pidfd_open(
    current_task: &CurrentTask,
    pid: pid_t,
    flags: u32,
) -> Result<FdNumber, Errno> {
    if flags & !PIDFD_NONBLOCK != 0 {
        return error!(EINVAL);
    }
    if pid <= 0 {
        return error!(EINVAL);
    }

    let blocking = (flags & PIDFD_NONBLOCK) == 0;
    let open_flags = if blocking { OpenFlags::empty() } else { OpenFlags::NONBLOCK };

    let pid_entry = current_task.kernel().pids.get(pid)?;
    let file = new_pidfd(current_task, pid_entry, open_flags)?;
    current_task.add_file(file, FdFlags::CLOEXEC)
}

pub fn sys_pidfd_getfd(
    current_task: &CurrentTask,
    pidfd: FdNumber,
    targetfd: FdNumber,
    flags: u32,
) -> Result<FdNumber, Errno> {
    if flags != 0 {
        return error!(EINVAL);
    }

    let file = current_task.get_file(pidfd)?;
    let tg = file.as_pid()?.get_thread_group()?;
    let task = tg.read().get_running_task_with_files()?;

    let target_file = current_task.file_access(PTRACE_MODE_ATTACH_REALCREDS, &task, targetfd)?;
    security::file_receive(current_task, &target_file)?;
    current_task.add_file(target_file, FdFlags::CLOEXEC)
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::mm::DumpPolicy;
    use starnix_core::testing::{create_task, spawn_kernel_and_run};
    use starnix_core::vfs::new_memfd;
    use starnix_uapi::auth::Credentials;
    use starnix_uapi::seal_flags::SealFlags;
    use std::sync::Arc;

    #[::fuchsia::test]
    async fn test_pidfd_getfd_self_flags_and_opath() {
        spawn_kernel_and_run(async move |current_task| {
            let file =
                new_memfd(current_task, b"pidfd_self".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd");
            let target_fd =
                current_task.add_file(file.clone(), FdFlags::empty()).expect("add target_fd");
            let opath_file =
                current_task.open_file("/".into(), OpenFlags::PATH).expect("open_file O_PATH");
            let opath_fd =
                current_task.add_file(opath_file.clone(), FdFlags::empty()).expect("add opath");
            let pidfd = sys_pidfd_open(current_task, current_task.get_pid(), 0)
                .expect("sys_pidfd_open self");

            // Non-zero flags are rejected with `EINVAL`.
            assert_eq!(sys_pidfd_getfd(current_task, pidfd, target_fd, 1), error!(EINVAL));

            // Invalid/unopened descriptors are rejected with `EBADF`.
            assert_eq!(
                sys_pidfd_getfd(current_task, pidfd, FdNumber::from_raw(9999), 0),
                error!(EBADF)
            );

            // `O_PATH` descriptors can be duplicated, preserving `OpenFlags::PATH` and setting
            // `FD_CLOEXEC`.
            let dup_opath_fd =
                sys_pidfd_getfd(current_task, pidfd, opath_fd, 0).expect("sys_pidfd_getfd O_PATH");
            assert_ne!(dup_opath_fd, opath_fd);
            let (dup_opath_file, dup_opath_flags) = current_task
                .files()
                .get_allowing_opath_with_flags(dup_opath_fd)
                .expect("get duplicated O_PATH fd");
            assert!(Arc::ptr_eq(&dup_opath_file, &opath_file));
            assert!(dup_opath_file.flags().contains(OpenFlags::PATH));
            assert_eq!(dup_opath_flags, FdFlags::CLOEXEC);

            // Same-process duplication succeeds, references the same file, and sets `FD_CLOEXEC`.
            let dup_fd =
                sys_pidfd_getfd(current_task, pidfd, target_fd, 0).expect("sys_pidfd_getfd self");
            assert_ne!(dup_fd, target_fd);
            let (dup_file, dup_flags) = current_task
                .files()
                .get_allowing_opath_with_flags(dup_fd)
                .expect("get duplicated fd");
            assert!(Arc::ptr_eq(&dup_file, &file));
            assert_eq!(dup_flags, FdFlags::CLOEXEC);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_pidfd_getfd_cross_process_permissions() {
        spawn_kernel_and_run(async move |current_task| {
            let unpriv_creds = Arc::new(Credentials::with_ids(1000, 1000));
            let other_creds = Arc::new(Credentials::with_ids(2000, 2000));
            let target_task = create_task(current_task.kernel(), "pidfd_getfd_target");
            target_task.set_creds(Credentials::with_ids(1000, 1000));
            let target_file =
                new_memfd(&target_task, b"pidfd_cross".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .expect("new_memfd");
            let target_fd =
                target_task.add_file(target_file.clone(), FdFlags::empty()).expect("add target_fd");
            let pidfd = sys_pidfd_open(current_task, target_task.get_pid(), 0)
                .expect("sys_pidfd_open target");

            // `set_creds` resets `dumpable` to `Disable`, so even a same-UID caller gets `EPERM`
            // for both open and unopened target descriptors.
            assert_eq!(
                current_task.override_creds(unpriv_creds.clone(), || {
                    sys_pidfd_getfd(current_task, pidfd, target_fd, 0)
                }),
                error!(EPERM)
            );
            assert_eq!(
                current_task.override_creds(unpriv_creds.clone(), || {
                    sys_pidfd_getfd(current_task, pidfd, FdNumber::from_raw(9999), 0)
                }),
                error!(EPERM)
            );

            // Once dumpable, same-UID caller succeeds with `FD_CLOEXEC`, while a different UID
            // without `CAP_SYS_PTRACE` still receives `EPERM`.
            target_task.mm().expect("target mm").dumpable.store(DumpPolicy::User);
            let dup_fd = current_task
                .override_creds(unpriv_creds, || sys_pidfd_getfd(current_task, pidfd, target_fd, 0))
                .expect("same-UID dumpable sys_pidfd_getfd");
            let (dup_file, dup_flags) = current_task
                .files()
                .get_allowing_opath_with_flags(dup_fd)
                .expect("get duplicated fd");
            assert!(Arc::ptr_eq(&dup_file, &target_file));
            assert_eq!(dup_flags, FdFlags::CLOEXEC);

            assert_eq!(
                current_task.override_creds(other_creds, || {
                    sys_pidfd_getfd(current_task, pidfd, target_fd, 0)
                }),
                error!(EPERM)
            );
        })
        .await;
    }
}
