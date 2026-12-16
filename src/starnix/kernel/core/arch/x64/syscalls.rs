// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::MemoryAccessorExt;
use crate::task::CurrentTask;
use crate::task::syscalls::do_clone;
use crate::time::utc;
use crate::vfs::{DirentSink32, FdNumber};
use starnix_logging::track_stub;
use starnix_types::time::{duration_from_timeval, timeval_from_duration};
use starnix_uapi::errors::Errno;
use starnix_uapi::restricted_aspace::RESTRICTED_ASPACE_HIGHEST_ADDRESS;
use starnix_uapi::signals::SIGCHLD;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::{
    __kernel_time_t, ARCH_GET_FS, ARCH_GET_GS, ARCH_SET_FS, ARCH_SET_GS, CLONE_VFORK, CLONE_VM,
    CSIGNAL, ITIMER_REAL, clone_args, errno, error, itimerval, pid_t, tid_t, uapi,
};

pub fn sys_alarm(current_task: &CurrentTask, duration: u32) -> Result<u32, Errno> {
    let duration = zx::MonotonicDuration::from_seconds(duration.into());
    let new_value = timeval_from_duration(duration);
    let old_value = current_task.thread_group().set_itimer(
        current_task,
        ITIMER_REAL,
        itimerval { it_value: new_value, it_interval: Default::default() },
    )?;

    let remaining = duration_from_timeval(old_value.it_value)?;

    let old_value_seconds = remaining.into_seconds();
    if old_value_seconds == 0 && remaining != zx::MonotonicDuration::default() {
        // We can't return a zero value if the alarm was scheduled even if it had
        // less than one second remaining. Return 1 instead.
        return Ok(1);
    }
    old_value_seconds.try_into().map_err(|_| errno!(EDOM))
}

pub fn sys_arch_prctl(
    current_task: &mut CurrentTask,
    code: u32,
    addr: UserAddress,
) -> Result<(), Errno> {
    // From `arch_prctl(2)`:
    // EPERM: `addr` is outside the process address space.
    match code {
        ARCH_SET_FS => {
            if addr.ptr() >= RESTRICTED_ASPACE_HIGHEST_ADDRESS {
                return error!(EPERM);
            }
            current_task.thread_state.registers.fs_base = addr.ptr() as u64;
            Ok(())
        }
        ARCH_SET_GS => {
            if addr.ptr() >= RESTRICTED_ASPACE_HIGHEST_ADDRESS {
                return error!(EPERM);
            }
            current_task.thread_state.registers.gs_base = addr.ptr() as u64;
            Ok(())
        }
        ARCH_GET_FS => {
            current_task
                .write_object(UserRef::new(addr), &current_task.thread_state.registers.fs_base)?;
            Ok(())
        }
        ARCH_GET_GS => {
            current_task
                .write_object(UserRef::new(addr), &current_task.thread_state.registers.gs_base)?;
            Ok(())
        }
        _ => {
            track_stub!(TODO("https://fxbug.dev/322874054"), "arch_prctl", code);
            error!(ENOSYS)
        }
    }
}

/// The parameter order for `clone` varies by architecture.
pub fn sys_clone(
    current_task: &mut CurrentTask,
    flags: u64,
    user_stack: UserAddress,
    user_parent_tid: UserRef<tid_t>,
    user_child_tid: UserRef<tid_t>,
    user_tls: UserAddress,
) -> Result<tid_t, Errno> {
    // Our flags parameter uses the low 8 bits (CSIGNAL mask) of flags to indicate the exit
    // signal. The CloneArgs struct separates these as `flags` and `exit_signal`.
    do_clone(
        current_task,
        &clone_args {
            flags: flags & !(CSIGNAL as u64),
            child_tid: user_child_tid.addr().ptr() as u64,
            parent_tid: user_parent_tid.addr().ptr() as u64,
            pidfd: user_parent_tid.addr().ptr() as u64,
            exit_signal: flags & (CSIGNAL as u64),
            stack: user_stack.ptr() as u64,
            tls: user_tls.ptr() as u64,
            ..Default::default()
        },
    )
}

pub fn sys_fork(current_task: &mut CurrentTask) -> Result<tid_t, Errno> {
    do_clone(current_task, &clone_args { exit_signal: uapi::SIGCHLD.into(), ..Default::default() })
}

pub fn sys_getdents(
    current_task: &CurrentTask,
    fd: FdNumber,
    user_buffer: UserAddress,
    user_capacity: usize,
) -> Result<usize, Errno> {
    let file = current_task.get_file(fd)?;
    crate::task::confirm_fs_syscall_trace_if(|| file.fs.is_storage_backed());
    let mut offset = file.offset.copy();
    let mut sink = DirentSink32::new(current_task, &mut *offset, user_buffer, user_capacity);
    let result = file.readdir(current_task, &mut sink);
    let ret = sink.map_result_with_actual(result);
    offset.update();
    ret
}

pub fn sys_getpgrp(current_task: &CurrentTask) -> Result<pid_t, Errno> {
    Ok(current_task.thread_group().pgid().id)
}

pub fn sys_time(
    current_task: &CurrentTask,
    time_addr: UserRef<__kernel_time_t>,
) -> Result<__kernel_time_t, Errno> {
    let time = (utc::utc_now().into_nanos() / zx::MonotonicDuration::from_seconds(1).into_nanos())
        as __kernel_time_t;
    if !time_addr.is_null() {
        current_task.write_object(time_addr, &time)?;
    }
    Ok(time)
}

pub fn sys_vfork(current_task: &mut CurrentTask) -> Result<tid_t, Errno> {
    do_clone(
        current_task,
        &clone_args {
            flags: (CLONE_VFORK | CLONE_VM) as u64,
            exit_signal: SIGCHLD.number() as u64,
            ..Default::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{map_memory, spawn_kernel_and_run};

    #[::fuchsia::test]
    async fn test_time() {
        spawn_kernel_and_run(async |current_task| {
            let time1 = sys_time(&current_task, Default::default()).expect("time");
            assert!(time1 > 0);
            let address = map_memory(
                &current_task,
                UserAddress::default(),
                std::mem::size_of::<__kernel_time_t>() as u64,
            );
            std::thread::sleep(std::time::Duration::from_secs(2));
            let time2 = sys_time(&current_task, address.into()).expect("time");
            assert!(time2 >= time1 + 2);
            assert!(time2 < time1 + 10);
            let time3: __kernel_time_t =
                current_task.read_object(address.into()).expect("read_object");
            assert_eq!(time2, time3);
        })
        .await;
    }
}
