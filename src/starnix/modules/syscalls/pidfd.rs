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

    current_task.check_ptrace_access_mode(PTRACE_MODE_ATTACH_REALCREDS, &task)?;

    let target_file = task.files()?.get(targetfd)?;
    security::file_receive(current_task, &target_file)?;
    current_task.add_file(target_file, FdFlags::CLOEXEC)
}
