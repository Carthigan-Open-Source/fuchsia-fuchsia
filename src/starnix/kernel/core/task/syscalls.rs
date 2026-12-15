// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::execution::execute_task;
use crate::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use crate::ptrace::PtraceOptions;
use crate::security;
use crate::task::{
    CurrentTask, NormalPriority, RealtimePriority, SCHED_CAPACITY_SCALE, SchedulerState,
    SchedulingPolicy, SyslogAccess, Task, max_priority_for_sched_policy,
    min_priority_for_sched_policy,
};
use crate::vfs::{FdNumber, UserBuffersOutputBuffer};
use starnix_logging::{log_error, track_stub};
use starnix_uapi::auth::CAP_SYS_NICE;
use starnix_uapi::errors::Errno;
use starnix_uapi::resource_limits::Resource;
use starnix_uapi::signals::{Signal, UncheckedSignal};
use starnix_uapi::syslog::SyslogAction;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::{
    CLONE_SETTLS, CLONE_VFORK, PRIO_PROCESS, SCHED_ATTR_SIZE_VER0, SCHED_ATTR_SIZE_VER1,
    SCHED_FLAG_KEEP_ALL, SCHED_FLAG_KEEP_PARAMS, SCHED_FLAG_KEEP_POLICY, SCHED_FLAG_RESET_ON_FORK,
    SCHED_FLAG_UTIL_CLAMP, SCHED_FLAG_UTIL_CLAMP_MAX, SCHED_FLAG_UTIL_CLAMP_MIN,
    SCHED_RESET_ON_FORK, clone_args, errno, error, pid_t, sched_attr, sched_param,
};
use static_assertions::const_assert;
use std::sync::Arc;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

pub fn do_clone(current_task: &mut CurrentTask, args: &clone_args) -> Result<pid_t, Errno> {
    security::check_task_create_access(current_task)?;

    let child_exit_signal = if args.exit_signal == 0 {
        None
    } else {
        Some(Signal::try_from(UncheckedSignal::new(args.exit_signal))?)
    };

    let mut new_task = current_task.clone_task(
        args.flags,
        child_exit_signal,
        UserRef::<pid_t>::new(UserAddress::from(args.parent_tid)),
        UserRef::<pid_t>::new(UserAddress::from(args.child_tid)),
        UserRef::<FdNumber>::new(UserAddress::from(args.pidfd)),
    )?;

    // Set the result register to 0 for the return value from clone in the
    // cloned process.
    new_task.thread_state.registers.set_return_register(0);

    if args.stack != 0 {
        // In clone() the `stack` argument points to the top of the stack, while in clone3()
        // `stack` points to the bottom of the stack. Therefore, in clone3() we need to add
        // `stack_size` to calculate the stack pointer. Note that in clone() `stack_size` is 0.
        new_task
            .thread_state
            .registers
            .set_stack_pointer_register(args.stack.wrapping_add(args.stack_size));
    }

    if args.flags & (CLONE_SETTLS as u64) != 0 {
        new_task.thread_state.registers.set_thread_pointer_register(args.tls);
    }

    let tid = new_task.task.tid.id;
    let task_ref = Arc::downgrade(&new_task.task);
    let trace_kind = current_task.ptrace().on_clone(args, &new_task);
    execute_task(new_task, |_| Ok(()), |_| {})?;

    current_task.ptrace().on_event(trace_kind, tid as u64);

    if args.flags & (CLONE_VFORK as u64) != 0 {
        if current_task.wait_for_execve(task_ref).is_ok() {
            current_task.ptrace().on_event(PtraceOptions::TRACEVFORKDONE, tid as u64);
        }
    }

    Ok(tid)
}

fn get_task_or_current(current_task: &CurrentTask, pid: pid_t) -> Result<Arc<Task>, Errno> {
    if pid == 0 { Ok(current_task.task.clone()) } else { current_task.get_task(pid) }
}

impl CurrentTask {
    /// Returns true if the `current_task`'s effective user ID (EUID) is the same as the
    /// EUID or UID of the `target_task`. We describe this as the current task being
    /// "EUID-friendly" to the target and it enables actions to be performed that would
    /// otherwise require additional privileges.
    ///
    /// See "The caller needs an effective user ID equal to the real user ID or effective
    /// user ID of the [target]" at sched_setaffinity(2), comparable language at
    /// setpriority(2), more ambiguous language at sched_setscheduler(2), and no
    /// particular specification at sched_setparam(2).
    fn is_euid_friendly_with(&self, target_task: &Task) -> bool {
        let self_creds = self.current_creds();
        let target_creds = target_task.real_creds();
        self_creds.euid == target_creds.uid || self_creds.euid == target_creds.euid
    }
}

pub fn sys_sched_getscheduler(current_task: &CurrentTask, pid: pid_t) -> Result<u32, Errno> {
    if pid < 0 {
        return error!(EINVAL);
    }

    let target_task = get_task_or_current(current_task, pid)?;
    security::check_task_getscheduler_access(current_task, target_task.as_ref())?;
    Ok(target_task.scheduler_state.lock().policy_for_sched_getscheduler())
}

fn verify_sched_permissions(
    current_task: &CurrentTask,
    target_task: &Task,
    current_state: &SchedulerState,
    new_policy: SchedulingPolicy,
    new_realtime_priority: RealtimePriority,
    new_normal_priority: NormalPriority,
    new_reset_on_fork: bool,
) -> Result<(), Errno> {
    let euid_friendly = current_task.is_euid_friendly_with(target_task);
    let rt_strengthening = current_state.realtime_priority < new_realtime_priority;
    let rt_rlimited = rt_strengthening
        && new_realtime_priority.exceeds(target_task.thread_group().get_rlimit(Resource::RTPRIO));
    let nice_strengthening = current_state.normal_priority < new_normal_priority;
    let nice_rlimited = nice_strengthening
        && new_normal_priority.exceeds(target_task.thread_group().get_rlimit(Resource::NICE));
    let clearing_reset_on_fork = current_state.reset_on_fork && !new_reset_on_fork;
    let caught_in_idle_trap = current_state.policy == SchedulingPolicy::Idle
        && new_policy != SchedulingPolicy::Idle
        && current_state
            .normal_priority
            .exceeds(target_task.thread_group().get_rlimit(Resource::NICE));
    if !euid_friendly
        || rt_rlimited
        || nice_rlimited
        || clearing_reset_on_fork
        || caught_in_idle_trap
    {
        security::check_task_capable(current_task, CAP_SYS_NICE)?;
    }

    security::check_task_setscheduler_access(current_task, target_task)
}

pub fn sys_sched_setscheduler(
    current_task: &CurrentTask,
    pid: pid_t,
    policy: u32,
    param: UserRef<sched_param>,
) -> Result<(), Errno> {
    // Parse & validate the arguments.
    if pid < 0 || param.is_null() {
        return error!(EINVAL);
    }

    let target_task = get_task_or_current(current_task, pid)?;

    let reset_on_fork = policy & SCHED_RESET_ON_FORK != 0;

    let policy = SchedulingPolicy::try_from(policy & !SCHED_RESET_ON_FORK)?;
    let realtime_priority =
        policy.realtime_priority_from(current_task.read_object(param)?.sched_priority)?;

    target_task.update_scheduler_state_then_role(|scheduler_state| {
        // Check capabilities and permissions, if required, for the operation.
        verify_sched_permissions(
            current_task,
            &target_task,
            scheduler_state,
            policy,
            realtime_priority,
            scheduler_state.normal_priority,
            reset_on_fork,
        )?;

        scheduler_state.policy = policy;
        scheduler_state.realtime_priority = realtime_priority;
        scheduler_state.reset_on_fork = reset_on_fork;
        Ok(())
    })
}

const CPU_SET_SIZE: usize = 128;

#[repr(C)]
#[derive(Debug, Copy, Clone, IntoBytes, FromBytes, KnownLayout, Immutable)]
pub struct CpuSet {
    bits: [u8; CPU_SET_SIZE],
}

impl Default for CpuSet {
    fn default() -> Self {
        Self { bits: [0; CPU_SET_SIZE] }
    }
}

fn check_cpu_set_alignment(cpusetsize: u32) -> Result<(), Errno> {
    let alignment = 8;
    if cpusetsize < alignment || cpusetsize % alignment != 0 {
        return error!(EINVAL);
    }
    Ok(())
}

fn get_default_cpu_set() -> CpuSet {
    let mut result = CpuSet::default();
    let mut cpus_count = zx::system_get_num_cpus();
    let cpus_count_max = (CPU_SET_SIZE * 8) as u32;
    if cpus_count > cpus_count_max {
        log_error!("cpus_count={cpus_count}, greater than the {cpus_count_max} max supported.");
        cpus_count = cpus_count_max;
    }
    let mut index = 0;
    while cpus_count > 0 {
        let count = std::cmp::min(cpus_count, 8);
        let (shl, overflow) = 1_u8.overflowing_shl(count);
        let mask = if overflow { u8::MAX } else { shl - 1 };
        result.bits[index] = mask;
        index += 1;
        cpus_count -= count;
    }
    result
}

pub fn sys_sched_getaffinity(
    current_task: &CurrentTask,
    pid: pid_t,
    cpusetsize: u32,
    user_mask: UserAddress,
) -> Result<usize, Errno> {
    if pid < 0 {
        return error!(EINVAL);
    }

    check_cpu_set_alignment(cpusetsize)?;

    let target_task = get_task_or_current(current_task, pid)?;
    security::check_task_getscheduler_access(current_task, &target_task)?;

    // sched_setaffinity() is not implemented. Fake affinity mask based on the number of CPUs.
    let mask = get_default_cpu_set();
    let mask_size = std::cmp::min(cpusetsize as usize, CPU_SET_SIZE);
    current_task.write_memory(user_mask, &mask.bits[..mask_size])?;
    track_stub!(TODO("https://fxbug.dev/322874659"), "sched_getaffinity");
    Ok(mask_size)
}

pub fn sys_sched_setaffinity(
    current_task: &CurrentTask,
    pid: pid_t,
    cpusetsize: u32,
    user_mask: UserAddress,
) -> Result<(), Errno> {
    if pid < 0 {
        return error!(EINVAL);
    }
    let target_task = get_task_or_current(current_task, pid)?;

    check_cpu_set_alignment(cpusetsize)?;

    let mask_size = std::cmp::min(cpusetsize as usize, CPU_SET_SIZE);
    let mut mask = CpuSet::default();
    current_task.read_memory_to_slice(user_mask, &mut mask.bits[..mask_size])?;

    // Specified mask must include at least one valid CPU.
    let max_mask = get_default_cpu_set();
    let mut has_valid_cpu_in_mask = false;
    for (l1, l2) in std::iter::zip(max_mask.bits, mask.bits) {
        has_valid_cpu_in_mask = has_valid_cpu_in_mask || (l1 & l2 > 0);
    }
    if !has_valid_cpu_in_mask {
        return error!(EINVAL);
    }

    if !current_task.is_euid_friendly_with(&target_task) {
        security::check_task_capable(current_task, CAP_SYS_NICE)?;
    }

    security::check_task_setscheduler_access(current_task, &target_task)?;

    // Currently, we ignore the mask and act as if the system reset the mask
    // immediately to allowing all CPUs.
    track_stub!(TODO("https://fxbug.dev/322874889"), "sched_setaffinity");
    Ok(())
}

pub fn sys_sched_getparam(
    current_task: &CurrentTask,
    pid: pid_t,
    param: UserRef<sched_param>,
) -> Result<(), Errno> {
    if pid < 0 || param.is_null() {
        return error!(EINVAL);
    }

    let target_task = get_task_or_current(current_task, pid)?;
    let param_value = target_task.scheduler_state.lock().get_sched_param();
    current_task.write_object(param, &param_value)?;
    Ok(())
}

pub fn sys_sched_setparam(
    current_task: &CurrentTask,
    pid: pid_t,
    param: UserRef<sched_param>,
) -> Result<(), Errno> {
    // Parse & validate the arguments.
    if pid < 0 || param.is_null() {
        return error!(EINVAL);
    }
    let target_task = get_task_or_current(current_task, pid)?;
    let param = current_task.read_object(param)?;

    target_task.update_scheduler_state_then_role(|scheduler_state| {
        let realtime_priority =
            scheduler_state.policy.realtime_priority_from(param.sched_priority)?;

        // Check capabilities and permissions, if required, for the operation.
        verify_sched_permissions(
            current_task,
            &target_task,
            scheduler_state,
            scheduler_state.policy,
            realtime_priority,
            scheduler_state.normal_priority,
            scheduler_state.reset_on_fork,
        )?;

        scheduler_state.realtime_priority = realtime_priority;
        Ok(())
    })
}

const_assert!(std::mem::size_of::<sched_attr>() == SCHED_ATTR_SIZE_VER1 as usize);

/// Reads a `sched_attr` structure from userspace, following the Linux size-extensible ABI
/// (`sched_setattr(2)`):
/// - `size == 0` defaults to `SCHED_ATTR_SIZE_VER0` (48 bytes).
/// - If `size` is out of bounds (`< SCHED_ATTR_SIZE_VER0` or `> PAGE_SIZE`) or has non-zero
///   trailing bytes beyond `size_of::<sched_attr>()`, writes the kernel's `sched_attr` size back
///   to `attr_addr` and returns `E2BIG`.
/// - If `size < size_of::<sched_attr>()`, zero-fills the remaining fields via
///   `read_object_partial`.
fn read_sched_attr(
    current_task: &CurrentTask,
    attr_addr: UserAddress,
) -> Result<sched_attr, Errno> {
    let size_ref = UserRef::<u32>::new(attr_addr);
    let mut attr_size = current_task.read_object(size_ref)?;
    if attr_size == 0 {
        attr_size = SCHED_ATTR_SIZE_VER0;
    }
    if attr_size < SCHED_ATTR_SIZE_VER0 || (attr_size as usize) > *PAGE_SIZE as usize {
        let _ = current_task.write_object(size_ref, &SCHED_ATTR_SIZE_VER1);
        return error!(E2BIG);
    }

    let mut attr_size = attr_size as usize;
    let sizeof_attr = std::mem::size_of::<sched_attr>();
    if attr_size > sizeof_attr {
        let tail_addr = attr_addr.checked_add(sizeof_attr).ok_or_else(|| errno!(EFAULT))?;
        let tail = current_task.read_memory_to_vec(tail_addr, attr_size - sizeof_attr)?;
        if tail.into_iter().any(|byte| byte != 0) {
            let _ = current_task.write_object(size_ref, &SCHED_ATTR_SIZE_VER1);
            return error!(E2BIG);
        }
        attr_size = sizeof_attr;
    }

    let kattr: sched_attr = current_task.read_object_partial(UserRef::new(attr_addr), attr_size)?;
    if (kattr.sched_flags & (SCHED_FLAG_UTIL_CLAMP as u64)) != 0 && attr_size < sizeof_attr {
        return error!(EINVAL);
    }
    Ok(kattr)
}

pub fn sys_sched_setattr(
    current_task: &CurrentTask,
    pid: pid_t,
    attr: UserAddress,
    flags: u32,
) -> Result<(), Errno> {
    if pid < 0 || attr.is_null() || flags != 0 {
        return error!(EINVAL);
    }

    let kattr = read_sched_attr(current_task, attr)?;
    const SUPPORTED_SCHED_FLAGS: u64 =
        (SCHED_FLAG_RESET_ON_FORK | SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP) as u64;
    if (kattr.sched_flags & !SUPPORTED_SCHED_FLAGS) != 0 {
        return error!(EINVAL);
    }

    let target_task = get_task_or_current(current_task, pid)?;
    let keep_policy = (kattr.sched_flags & (SCHED_FLAG_KEEP_POLICY as u64)) != 0;
    let keep_params = (kattr.sched_flags & (SCHED_FLAG_KEEP_PARAMS as u64)) != 0;

    target_task.update_scheduler_state_then_role(|scheduler_state| {
        let reset_on_fork = if keep_policy {
            scheduler_state.reset_on_fork
        } else {
            (kattr.sched_flags & (SCHED_FLAG_RESET_ON_FORK as u64)) != 0
        };

        let policy = if keep_policy {
            scheduler_state.policy
        } else {
            if (kattr.sched_policy & SCHED_RESET_ON_FORK) != 0 {
                return error!(EINVAL);
            }
            SchedulingPolicy::try_from(kattr.sched_policy)?
        };

        let (realtime_priority, normal_priority) = if keep_params {
            let rt_priority = if keep_policy {
                scheduler_state.realtime_priority
            } else {
                policy.realtime_priority_from(scheduler_state.get_sched_param().sched_priority)?
            };
            (rt_priority, scheduler_state.normal_priority)
        } else {
            let priority_i32 = i32::try_from(kattr.sched_priority).map_err(|_| errno!(EINVAL))?;
            let rt_priority = policy.realtime_priority_from(priority_i32)?;
            let normal_priority = match policy {
                SchedulingPolicy::Normal | SchedulingPolicy::Batch => {
                    NormalPriority::from_setpriority_syscall(kattr.sched_nice)
                }
                SchedulingPolicy::Idle | SchedulingPolicy::Fifo | SchedulingPolicy::RoundRobin => {
                    scheduler_state.normal_priority
                }
            };
            (rt_priority, normal_priority)
        };

        const UCLAMP_RESET_TO_DEFAULT: u32 = u32::MAX;
        let uclamp_min = if (kattr.sched_flags & (SCHED_FLAG_UTIL_CLAMP_MIN as u64)) != 0 {
            if kattr.sched_util_min == UCLAMP_RESET_TO_DEFAULT { 0 } else { kattr.sched_util_min }
        } else {
            scheduler_state.uclamp_min
        };
        let uclamp_max = if (kattr.sched_flags & (SCHED_FLAG_UTIL_CLAMP_MAX as u64)) != 0 {
            if kattr.sched_util_max == UCLAMP_RESET_TO_DEFAULT {
                SCHED_CAPACITY_SCALE
            } else {
                kattr.sched_util_max
            }
        } else {
            scheduler_state.uclamp_max
        };
        if uclamp_min > SCHED_CAPACITY_SCALE
            || uclamp_max > SCHED_CAPACITY_SCALE
            || uclamp_min > uclamp_max
        {
            return error!(EINVAL);
        }

        verify_sched_permissions(
            current_task,
            &target_task,
            scheduler_state,
            policy,
            realtime_priority,
            normal_priority,
            reset_on_fork,
        )?;

        // The SCHED_FLAG_KEEP_PARAMS flag always preserves the existing policy, even when
        // SCHED_FLAG_KEEP_POLICY is unset.
        if !keep_params {
            scheduler_state.policy = policy;
            scheduler_state.realtime_priority = realtime_priority;
            scheduler_state.normal_priority = normal_priority;
        }
        scheduler_state.reset_on_fork = reset_on_fork;
        scheduler_state.uclamp_min = uclamp_min;
        scheduler_state.uclamp_max = uclamp_max;
        Ok(())
    })
}

pub fn sys_sched_getattr(
    current_task: &CurrentTask,
    pid: pid_t,
    attr: UserAddress,
    size: u32,
    flags: u32,
) -> Result<(), Errno> {
    if pid < 0
        || attr.is_null()
        || size < SCHED_ATTR_SIZE_VER0
        || (size as usize) > *PAGE_SIZE as usize
        || flags != 0
    {
        return error!(EINVAL);
    }

    let target_task = get_task_or_current(current_task, pid)?;
    security::check_task_getscheduler_access(current_task, &target_task)?;

    let state = target_task.scheduler_state.lock().clone();
    let copy_size = std::cmp::min(size, SCHED_ATTR_SIZE_VER1) as usize;

    let kattr = sched_attr {
        size: copy_size as u32,
        sched_policy: state.policy_for_sched_getscheduler() & !SCHED_RESET_ON_FORK,
        sched_flags: if state.reset_on_fork { SCHED_FLAG_RESET_ON_FORK as u64 } else { 0 },
        sched_nice: match state.policy {
            SchedulingPolicy::Normal | SchedulingPolicy::Batch | SchedulingPolicy::Idle => {
                state.normal_priority.as_nice() as i32
            }
            SchedulingPolicy::Fifo | SchedulingPolicy::RoundRobin => 0,
        },
        sched_priority: state.get_sched_param().sched_priority as u32,
        sched_runtime: 0,
        sched_deadline: 0,
        sched_period: 0,
        sched_util_min: state.uclamp_min,
        sched_util_max: state.uclamp_max,
    };

    current_task.write_memory(attr, &kattr.as_bytes()[..copy_size])?;
    Ok(())
}

pub fn sys_sched_get_priority_min(_ctx: &CurrentTask, policy: u32) -> Result<u8, Errno> {
    min_priority_for_sched_policy(policy)
}

pub fn sys_sched_get_priority_max(_ctx: &CurrentTask, policy: u32) -> Result<u8, Errno> {
    max_priority_for_sched_policy(policy)
}

// Note the asymmetry with sys_setpriority: this returns "kernel nice" which ranges
// from 1 (weakest) to 40 (strongest). (It is part of Linux history that this syscall
// deals with niceness but has "priority" in its name.)
pub fn sys_getpriority(current_task: &CurrentTask, which: u32, who: i32) -> Result<u8, Errno> {
    match which {
        PRIO_PROCESS => {}
        // TODO: https://fxbug.dev/287121196 - support PRIO_PGRP and PRIO_USER?
        _ => return error!(EINVAL),
    }
    track_stub!(TODO("https://fxbug.dev/322893809"), "getpriority permissions");
    let target_task = get_task_or_current(current_task, who)?;
    Ok(target_task.scheduler_state.lock().normal_priority.raw_priority())
}

// Note the asymmetry with sys_getpriority: this call's `priority` parameter is a
// "user nice" which ranges from -20 (strongest) to 19 (weakest) (other values can be
// passed and are clamped to that range and interpretation). (It is part of Linux
// history that this syscall deals with niceness but has "priority" in its name.)
pub fn sys_setpriority(
    current_task: &CurrentTask,
    which: u32,
    who: i32,
    priority: i32,
) -> Result<(), Errno> {
    // Parse & validate the arguments.
    match which {
        PRIO_PROCESS => {}
        // TODO: https://fxbug.dev/287121196 - support PRIO_PGRP and PRIO_USER?
        _ => return error!(EINVAL),
    }

    let target_task = get_task_or_current(current_task, who)?;

    let normal_priority = NormalPriority::from_setpriority_syscall(priority);

    // TODO: https://fxbug.dev/425143440 - we probably want to improve the locking here.
    let current_priority = target_task.scheduler_state.lock().normal_priority;

    // Check capabilities and permissions, if required, for the operation.
    let euid_friendly = current_task.is_euid_friendly_with(&target_task);
    let strengthening = current_priority < normal_priority;
    let rlimited = strengthening
        && normal_priority.exceeds(target_task.thread_group().get_rlimit(Resource::NICE));
    if !euid_friendly {
        security::check_task_capable(current_task, CAP_SYS_NICE)?;
    } else if rlimited {
        security::check_task_capable(current_task, CAP_SYS_NICE).map_err(|_| errno!(EACCES))?;
    }

    security::check_task_setnice_access(current_task, &target_task)?;

    // Apply the new scheduler configuration to the task.
    target_task.set_scheduler_nice(normal_priority)?;

    Ok(())
}

pub fn sys_syslog(
    current_task: &CurrentTask,
    action_type: i32,
    address: UserAddress,
    length: i32,
) -> Result<i32, Errno> {
    let action = SyslogAction::try_from(action_type)?;
    let syslog =
        current_task.kernel().syslog.access(&current_task, SyslogAccess::Syscall(action))?;
    match action {
        SyslogAction::Read => {
            if address.is_null() || length < 0 {
                return error!(EINVAL);
            }
            let mut output_buffer =
                UserBuffersOutputBuffer::unified_new_at(current_task, address, length as usize)?;
            syslog.blocking_read(current_task, &mut output_buffer)
        }
        SyslogAction::ReadAll => {
            if address.is_null() || length < 0 {
                return error!(EINVAL);
            }
            let mut output_buffer =
                UserBuffersOutputBuffer::unified_new_at(current_task, address, length as usize)?;
            syslog.read_all(current_task.kernel(), &mut output_buffer)
        }
        SyslogAction::SizeUnread => syslog.size_unread(),
        SyslogAction::SizeBuffer => syslog.size_buffer(),
        SyslogAction::Close | SyslogAction::Open => Ok(0),
        SyslogAction::ReadClear => {
            track_stub!(TODO("https://fxbug.dev/322894145"), "syslog: read clear");
            Ok(0)
        }
        SyslogAction::Clear => {
            track_stub!(TODO("https://fxbug.dev/322893673"), "syslog: clear");
            Ok(0)
        }
        SyslogAction::ConsoleOff => {
            track_stub!(TODO("https://fxbug.dev/322894399"), "syslog: console off");
            Ok(0)
        }
        SyslogAction::ConsoleOn => {
            track_stub!(TODO("https://fxbug.dev/322894106"), "syslog: console on");
            Ok(0)
        }
        SyslogAction::ConsoleLevel => {
            if length <= 0 || length >= 8 {
                return error!(EINVAL);
            }
            track_stub!(TODO("https://fxbug.dev/322894199"), "syslog: console level");
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::SchedulerManager;
    use crate::testing::{
        map_memory, spawn_kernel_and_run, spawn_kernel_with_scheduler_and_run_sync,
    };
    use fidl_fuchsia_scheduler::{
        RoleManagerMarker, RoleManagerRequest, RoleManagerSetRoleResponse,
    };
    use futures::StreamExt;
    use role_overrides::RoleOverrides;
    use starnix_sync::Mutex;
    use starnix_task_command::TaskCommand;
    use starnix_uapi::{SCHED_BATCH, SCHED_FIFO, SCHED_FLAG_KEEP_ALL, SCHED_NORMAL, uapi};

    #[::fuchsia::test]
    async fn test_get_affinity_size() {
        spawn_kernel_and_run(async |current_task| {
            let mapped_address = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let pid = current_task.get_pid();
            assert_eq!(sys_sched_getaffinity(&current_task, pid, 16, mapped_address), Ok(16));
            assert_eq!(
                sys_sched_getaffinity(&current_task, pid, 1024, mapped_address),
                Ok(std::mem::size_of::<CpuSet>())
            );
            assert_eq!(
                sys_sched_getaffinity(&current_task, pid, 1, mapped_address),
                error!(EINVAL)
            );
            assert_eq!(
                sys_sched_getaffinity(&current_task, pid, 9, mapped_address),
                error!(EINVAL)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_affinity_size() {
        spawn_kernel_and_run(async |current_task| {
            let mapped_address = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(mapped_address, &[0xffu8]).expect("failed to cpumask");
            let pid = current_task.get_pid();
            assert_eq!(
                sys_sched_setaffinity(&current_task, pid, *PAGE_SIZE as u32, mapped_address),
                Ok(())
            );
            assert_eq!(
                sys_sched_setaffinity(&current_task, pid, 1, mapped_address),
                error!(EINVAL)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sched_get_priority_min_max() {
        spawn_kernel_and_run(async |current_task| {
            let non_rt_min = sys_sched_get_priority_min(&current_task, SCHED_NORMAL).unwrap();
            assert_eq!(non_rt_min, 0);
            let non_rt_max = sys_sched_get_priority_max(&current_task, SCHED_NORMAL).unwrap();
            assert_eq!(non_rt_max, 0);

            let rt_min = sys_sched_get_priority_min(&current_task, SCHED_FIFO).unwrap();
            assert_eq!(rt_min, 1);
            let rt_max = sys_sched_get_priority_max(&current_task, SCHED_FIFO).unwrap();
            assert_eq!(rt_max, 99);

            let min_bad_policy_error =
                sys_sched_get_priority_min(&current_task, u32::MAX).unwrap_err();
            assert_eq!(min_bad_policy_error, errno!(EINVAL));

            let max_bad_policy_error =
                sys_sched_get_priority_max(&current_task, u32::MAX).unwrap_err();
            assert_eq!(max_bad_policy_error, errno!(EINVAL));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sched_setscheduler() {
        spawn_kernel_and_run(async |current_task| {
            current_task
                .thread_group()
                .limits
                .lock()
                .set(Resource::RTPRIO, uapi::rlimit { rlim_cur: 255, rlim_max: 255 });

            let scheduler = sys_sched_getscheduler(&current_task, 0).unwrap();
            assert_eq!(scheduler, SCHED_NORMAL, "tasks should have normal scheduler by default");

            let mapped_address = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let requested_params = sched_param { sched_priority: 15 };
            current_task.write_object(mapped_address.into(), &requested_params).unwrap();

            sys_sched_setscheduler(&current_task, 0, SCHED_FIFO, mapped_address.into()).unwrap();

            let new_scheduler = sys_sched_getscheduler(&current_task, 0).unwrap();
            assert_eq!(new_scheduler, SCHED_FIFO, "task should have been assigned fifo scheduler");

            let mapped_address = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            sys_sched_getparam(&current_task, 0, mapped_address.into()).expect("sched_getparam");
            let param_value: sched_param =
                current_task.read_object(mapped_address.into()).expect("read_object");
            assert_eq!(param_value.sched_priority, 15);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sched_getparam() {
        spawn_kernel_and_run(async |current_task| {
            let mapped_address = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            sys_sched_getparam(&current_task, 0, mapped_address.into()).expect("sched_getparam");
            let param_value: sched_param =
                current_task.read_object(mapped_address.into()).expect("read_object");
            assert_eq!(param_value.sched_priority, 0);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_sched_setattr_getattr_uclamp_and_role_override() {
        let committed_role = Arc::new(Mutex::new(None::<String>));
        let committed_role_server = committed_role.clone();
        let (stop_tx, stop_rx) = futures::channel::oneshot::channel::<()>();
        let (role_manager, server_end) = fidl::endpoints::create_sync_proxy::<RoleManagerMarker>();
        let server_thread = std::thread::spawn(move || {
            let mut executor = fuchsia_async::LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server_end.into_stream().take_until(stop_rx);
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        RoleManagerRequest::GetProfileForRole { responder, .. } => {
                            let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                        }
                        RoleManagerRequest::SetRole { payload, responder } => {
                            *committed_role_server.lock() = payload.role.map(|r| r.role);
                            let _ = responder.send(Ok(RoleManagerSetRoleResponse::default()));
                        }
                        _ => panic!("unexpected RoleManagerRequest"),
                    }
                }
            });
        });

        let mut builder = RoleOverrides::new();
        builder.add("render_thread_boosted").threads(["RenderThread"]).uclamp_min((1, 1024));
        builder.add("render_thread_default").threads(["RenderThread"]);
        let overrides = builder.build().unwrap();
        let scheduler_manager = SchedulerManager::new_for_tests(Some(role_manager), overrides);

        spawn_kernel_with_scheduler_and_run_sync(scheduler_manager, move |current_task| {
            current_task.set_command_name(TaskCommand::new(b"RenderThread"));

            let attr_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let attr_ref = UserRef::<sched_attr>::new(attr_addr);

            let current_role = || {
                let state = current_task.scheduler_state.lock().clone();
                current_task.kernel().scheduler.role_name(current_task, &state)
            };

            // Initial sched_getattr returns default uclamp values (0, 1024).
            sys_sched_getattr(current_task, 0, attr_addr, SCHED_ATTR_SIZE_VER1, 0)
                .expect("sched_getattr");
            let initial: sched_attr = current_task.read_object(attr_ref).unwrap();
            assert_eq!(initial.size, SCHED_ATTR_SIZE_VER1);
            assert_eq!(initial.sched_policy, SCHED_NORMAL);
            assert_eq!(initial.sched_util_min, 0);
            assert_eq!(initial.sched_util_max, 1024);
            assert_eq!(current_role(), "render_thread_default");
            assert_eq!(committed_role.lock().as_deref(), Some("render_thread_default"));

            // Apply a uclamp_min boost via SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP.
            let boost_attr = sched_attr {
                size: SCHED_ATTR_SIZE_VER1,
                sched_flags: (SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP) as u64,
                sched_util_min: 384,
                sched_util_max: 1024,
                ..Default::default()
            };
            current_task.write_object(attr_ref, &boost_attr).unwrap();
            sys_sched_setattr(current_task, 0, attr_addr, 0).expect("sched_setattr boost");

            sys_sched_getattr(current_task, 0, attr_addr, SCHED_ATTR_SIZE_VER1, 0)
                .expect("sched_getattr after boost");
            let boosted: sched_attr = current_task.read_object(attr_ref).unwrap();
            assert_eq!(boosted.sched_util_min, 384);
            assert_eq!(boosted.sched_util_max, 1024);
            assert_eq!(current_role(), "render_thread_boosted");
            assert_eq!(committed_role.lock().as_deref(), Some("render_thread_boosted"));

            // Reset uclamp_min using UINT32_MAX (-1) and verify role reverts to default.
            let reset_attr = sched_attr {
                size: SCHED_ATTR_SIZE_VER1,
                sched_flags: (SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MIN) as u64,
                sched_util_min: u32::MAX,
                ..Default::default()
            };
            current_task.write_object(attr_ref, &reset_attr).unwrap();
            sys_sched_setattr(current_task, 0, attr_addr, 0).expect("sched_setattr reset");
            assert_eq!(current_task.scheduler_state.lock().uclamp_min, 0);
            assert_eq!(current_role(), "render_thread_default");
            assert_eq!(committed_role.lock().as_deref(), Some("render_thread_default"));

            // SCHED_FLAG_KEEP_PARAMS (without SCHED_FLAG_KEEP_POLICY) updates reset_on_fork while
            // preserving the existing policy and nice value;
            // SCHED_FLAG_KEEP_POLICY (without SCHED_FLAG_KEEP_PARAMS) updates nice while
            // preserving policy and reset_on_fork.
            let initial_batch = sched_attr {
                size: SCHED_ATTR_SIZE_VER1,
                sched_policy: SCHED_BATCH,
                sched_nice: 3,
                ..Default::default()
            };
            current_task.write_object(attr_ref, &initial_batch).unwrap();
            sys_sched_setattr(current_task, 0, attr_addr, 0).expect("sched_setattr initial_batch");

            let keep_params_attr = sched_attr {
                size: SCHED_ATTR_SIZE_VER1,
                sched_policy: SCHED_NORMAL,
                sched_flags: (SCHED_FLAG_KEEP_PARAMS | SCHED_FLAG_RESET_ON_FORK) as u64,
                sched_nice: 15,
                ..Default::default()
            };
            current_task.write_object(attr_ref, &keep_params_attr).unwrap();
            sys_sched_setattr(current_task, 0, attr_addr, 0).expect("sched_setattr keep_params");
            sys_sched_getattr(current_task, 0, attr_addr, SCHED_ATTR_SIZE_VER1, 0)
                .expect("sched_getattr after keep_params");
            let after_keep_params: sched_attr = current_task.read_object(attr_ref).unwrap();
            assert_eq!(after_keep_params.sched_policy, SCHED_BATCH);
            assert_eq!(after_keep_params.sched_flags, SCHED_FLAG_RESET_ON_FORK as u64);
            assert_eq!(after_keep_params.sched_nice, 3);

            let keep_policy_attr = sched_attr {
                size: SCHED_ATTR_SIZE_VER1,
                sched_policy: SCHED_NORMAL,
                sched_flags: SCHED_FLAG_KEEP_POLICY as u64,
                sched_nice: 7,
                ..Default::default()
            };
            current_task.write_object(attr_ref, &keep_policy_attr).unwrap();
            sys_sched_setattr(current_task, 0, attr_addr, 0).expect("sched_setattr keep_policy");
            sys_sched_getattr(current_task, 0, attr_addr, SCHED_ATTR_SIZE_VER1, 0)
                .expect("sched_getattr after keep_policy");
            let after_keep_policy: sched_attr = current_task.read_object(attr_ref).unwrap();
            assert_eq!(after_keep_policy.sched_policy, SCHED_BATCH);
            assert_eq!(after_keep_policy.sched_flags, SCHED_FLAG_RESET_ON_FORK as u64);
            assert_eq!(after_keep_policy.sched_nice, 7);

            // Validation errors: uclamp_min > uclamp_max, uclamp_max > 1024, non-zero syscall flags.
            let invalid_order = sched_attr {
                size: SCHED_ATTR_SIZE_VER1,
                sched_flags: (SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP) as u64,
                sched_util_min: 800,
                sched_util_max: 400,
                ..Default::default()
            };
            current_task.write_object(attr_ref, &invalid_order).unwrap();
            assert_eq!(sys_sched_setattr(current_task, 0, attr_addr, 0), error!(EINVAL));

            let invalid_scale = sched_attr {
                size: SCHED_ATTR_SIZE_VER1,
                sched_flags: (SCHED_FLAG_KEEP_ALL | SCHED_FLAG_UTIL_CLAMP_MAX) as u64,
                sched_util_max: 1025,
                ..Default::default()
            };
            current_task.write_object(attr_ref, &invalid_scale).unwrap();
            assert_eq!(sys_sched_setattr(current_task, 0, attr_addr, 0), error!(EINVAL));

            let valid_attr = sched_attr {
                size: SCHED_ATTR_SIZE_VER1,
                sched_flags: SCHED_FLAG_KEEP_ALL as u64,
                ..Default::default()
            };
            current_task.write_object(attr_ref, &valid_attr).unwrap();
            assert_eq!(sys_sched_setattr(current_task, 0, attr_addr, 1), error!(EINVAL));
        })
        .await;
        let _ = stop_tx.send(());
        server_thread.join().unwrap();
    }
}
