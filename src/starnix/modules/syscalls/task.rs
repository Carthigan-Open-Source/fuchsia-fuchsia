// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::mm::{DumpPolicy, MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use starnix_core::ptrace::{
    PR_SET_PTRACER_ANY, PtraceAllowedPtracers, PtraceAttachType, Tracee, ptrace_attach,
    ptrace_dispatch, ptrace_traceme,
};
use starnix_core::security;
use starnix_core::task::syscalls::do_clone;
use starnix_core::task::{
    CurrentTask, ExitStatus, RUsagePtr, SeccompAction, SeccompStateValue, Task, TaskExecReadScope,
    ThreadGroup,
};
use starnix_core::vfs::{FdNumber, MountNamespaceFile, PidFdFileObject, VecOutputBuffer};
use starnix_logging::{log_info, log_trace, track_stub};
use starnix_syscalls::SyscallResult;
use starnix_types::time::timeval_from_duration;
use starnix_uapi::auth::{
    CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN, CAP_SYS_RESOURCE, CAP_SYS_TTY_CONFIG, Capabilities,
    Credentials, PTRACE_MODE_READ_REALCREDS,
};
use starnix_uapi::errors::{ENAMETOOLONG, Errno};
use starnix_uapi::kcmp::KcmpResource;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::resource_limits::Resource;
#[cfg(target_arch = "x86_64")]
use starnix_uapi::restricted_aspace::RESTRICTED_ASPACE_HIGHEST_ADDRESS;
#[cfg(target_arch = "x86_64")]
use starnix_uapi::signals::SIGCHLD;
use starnix_uapi::signals::{Signal, UncheckedSignal};
use starnix_uapi::user_address::{UserAddress, UserCString, UserCStringPtr, UserRef};
use starnix_uapi::{
    __user_cap_data_struct, __user_cap_header_struct, _LINUX_CAPABILITY_VERSION_1,
    _LINUX_CAPABILITY_VERSION_2, _LINUX_CAPABILITY_VERSION_3, AT_EMPTY_PATH, AT_SYMLINK_NOFOLLOW,
    BPF_MAXINSNS, CLONE_ARGS_SIZE_VER0, CLONE_ARGS_SIZE_VER1, CLONE_ARGS_SIZE_VER2, CLONE_FILES,
    CLONE_FS, CLONE_NEWNS, CLONE_NEWUTS, CSIGNAL, NGROUPS_MAX, PR_GET_CHILD_SUBREAPER,
    PR_GET_DUMPABLE, PR_GET_NAME, PR_GET_NO_NEW_PRIVS, PR_GET_PDEATHSIG, PR_GET_SECCOMP,
    PR_GET_TIMERSLACK, PR_SET_CHILD_SUBREAPER, PR_SET_DUMPABLE, PR_SET_NAME, PR_SET_NO_NEW_PRIVS,
    PR_SET_PDEATHSIG, PR_SET_PTRACER, PR_SET_SECCOMP, PR_SET_TIMERSLACK, PR_SET_VMA,
    PR_SET_VMA_ANON_NAME, PTRACE_ATTACH, PTRACE_SEIZE, PTRACE_TRACEME, RUSAGE_CHILDREN,
    SECCOMP_FILTER_FLAG_LOG, SECCOMP_FILTER_FLAG_NEW_LISTENER, SECCOMP_FILTER_FLAG_SPEC_ALLOW,
    SECCOMP_FILTER_FLAG_TSYNC, SECCOMP_FILTER_FLAG_TSYNC_ESRCH, SECCOMP_GET_ACTION_AVAIL,
    SECCOMP_GET_NOTIF_SIZES, SECCOMP_MODE_FILTER, SECCOMP_MODE_STRICT, SECCOMP_SET_MODE_FILTER,
    SECCOMP_SET_MODE_STRICT, c_char, c_int, clone_args, errno, error, gid_t, pid_t, rusage,
    sock_filter, tid_t, uapi, uid_t,
};
#[cfg(target_arch = "x86_64")]
use starnix_uapi::{ARCH_GET_FS, ARCH_GET_GS, ARCH_SET_FS, ARCH_SET_GS, CLONE_VFORK, CLONE_VM};
use static_assertions::const_assert;
use std::cmp;
use std::ffi::CString;
use std::sync::{Arc, LazyLock};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

type SockFProgPtr = UserRef<uapi::sock_fprog>;
type SockFilterPtr = UserRef<uapi::sock_filter>;

struct SockFProg {
    len: u32,
    filter: SockFilterPtr,
}

uapi::translate_data! {
    BidiTryFrom<SockFProg, uapi::sock_fprog> {
        len = len;
        filter = filter;
        .., Default::default()
    }
}

#[cfg(target_arch = "aarch64")]
use starnix_uapi::{PR_GET_TAGGED_ADDR_CTRL, PR_SET_TAGGED_ADDR_CTRL, PR_TAGGED_ADDR_ENABLE};

fn do_clone_legacy(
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

/// The parameter order for `clone` varies by architecture.
#[cfg(target_arch = "x86_64")]
pub fn sys_clone(
    current_task: &mut CurrentTask,
    flags: u64,
    user_stack: UserAddress,
    user_parent_tid: UserRef<tid_t>,
    user_child_tid: UserRef<tid_t>,
    user_tls: UserAddress,
) -> Result<tid_t, Errno> {
    do_clone_legacy(current_task, flags, user_stack, user_parent_tid, user_child_tid, user_tls)
}

/// The parameter order for `clone` varies by architecture.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub fn sys_clone(
    current_task: &mut CurrentTask,
    flags: u64,
    user_stack: UserAddress,
    user_parent_tid: UserRef<tid_t>,
    user_tls: UserAddress,
    user_child_tid: UserRef<tid_t>,
) -> Result<tid_t, Errno> {
    do_clone_legacy(current_task, flags, user_stack, user_parent_tid, user_child_tid, user_tls)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_fork(current_task: &mut CurrentTask) -> Result<tid_t, Errno> {
    do_clone(current_task, &clone_args { exit_signal: uapi::SIGCHLD.into(), ..Default::default() })
}

#[cfg(target_arch = "x86_64")]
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

pub fn sys_clone3(
    current_task: &mut CurrentTask,
    user_clone_args: UserRef<clone_args>,
    user_clone_args_size: usize,
) -> Result<pid_t, Errno> {
    // Only these specific sized versions are supported.
    if !(user_clone_args_size == CLONE_ARGS_SIZE_VER0 as usize
        || user_clone_args_size == CLONE_ARGS_SIZE_VER1 as usize
        || user_clone_args_size == CLONE_ARGS_SIZE_VER2 as usize)
    {
        return error!(EINVAL);
    }

    // The most recent version of the struct size should match our definition.
    const_assert!(std::mem::size_of::<clone_args>() == CLONE_ARGS_SIZE_VER2 as usize);

    let clone_args = current_task.read_object_partial(user_clone_args, user_clone_args_size)?;
    do_clone(current_task, &clone_args)
}

/// Reads a null-terminated vector of C strings from user memory, enforcing a per-element byte
/// limit (`elem_limit`) and deducting the bytes consumed by pointers and string data (including
/// null terminators) from `total_limit`.
fn read_c_string_vector(
    mm: &CurrentTask,
    user_vector: UserCStringPtr,
    elem_limit: usize,
    total_limit: &mut usize,
) -> Result<Vec<CString>, Errno> {
    let mut user_current = user_vector;
    let mut vector: Vec<CString> = vec![];
    let ptr_size = std::mem::size_of::<*const u8>();

    loop {
        // Account for the size of the pointer in the vector.
        *total_limit = total_limit.checked_sub(ptr_size).ok_or_else(|| errno!(E2BIG))?;

        let user_string = mm.read_object(user_current)?;
        if user_string.is_null() {
            return Ok(vector);
        }
        let string = mm
            .read_c_string_to_vec(user_string, elem_limit)
            .map_err(|e| if e.code == ENAMETOOLONG { errno!(E2BIG) } else { e })?;
        let cstring = CString::new(string).map_err(|_| errno!(EINVAL))?;
        let arg_size = cstring.as_bytes_with_nul().len();

        // Account for the size of the string data.
        *total_limit = total_limit.checked_sub(arg_size).ok_or_else(|| errno!(E2BIG))?;

        vector.push(cstring);
        user_current = user_current.next()?;
    }
}

/// Reads `argv` for `execve(2)` / `execveat(2)`, deducting its pointer and string byte cost from
/// `total_limit`. When `argv` is empty (`NULL` or `{NULL}`), injects a single empty string `""`
/// and accounts for its pointer and NUL byte (as well as the terminating `NULL` pointer when
/// `user_argv` is `NULL`) so `argc >= 1` and `NULL`, `{NULL}`, and `{"", NULL}` consume the same
/// budget.
fn read_exec_argv(
    mm: &CurrentTask,
    user_argv: UserCStringPtr,
    elem_limit: usize,
    total_limit: &mut usize,
) -> Result<Vec<CString>, Errno> {
    let ptr_size = std::mem::size_of::<*const u8>();
    let mut argv = if user_argv.is_null() {
        // Account for the terminating NULL pointer of the argv array on the new stack.
        *total_limit = total_limit.checked_sub(ptr_size).ok_or_else(|| errno!(E2BIG))?;
        Vec::new()
    } else {
        read_c_string_vector(mm, user_argv, elem_limit, total_limit)?
    };

    // Match Linux behavior (see NOTES in `man 2 execve`): when `argv` is empty (`NULL` or
    // `{NULL}`), inject a single empty string so `argc >= 1` and `argv[0]` is never `NULL`
    // directly adjacent to `envp[0]`.
    if argv.is_empty() {
        let empty_arg = CString::default();
        let injected_cost = ptr_size + empty_arg.as_bytes_with_nul().len();
        *total_limit = total_limit.checked_sub(injected_cost).ok_or_else(|| errno!(E2BIG))?;
        argv.push(empty_arg);
    }

    Ok(argv)
}

pub fn sys_execve(
    current_task: &mut CurrentTask,
    user_path: UserCString,
    user_argv: UserCStringPtr,
    user_environ: UserCStringPtr,
) -> Result<(), Errno> {
    sys_execveat(current_task, FdNumber::AT_FDCWD, user_path, user_argv, user_environ, 0)
}

pub fn sys_execveat(
    current_task: &mut CurrentTask,
    dir_fd: FdNumber,
    user_path: UserCString,
    user_argv: UserCStringPtr,
    user_environ: UserCStringPtr,
    flags: u32,
) -> Result<(), Errno> {
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW) != 0 {
        return error!(EINVAL);
    }

    // Calculate the limit for argv and environ size as 1/4 of the stack size, floored at 32 pages
    // and capped at 3/4 of _STK_LIM.
    // See the Limits sections in https://man7.org/linux/man-pages/man2/execve.2.html
    const PAGE_LIMIT: usize = 32;
    let page_limit_size: usize = PAGE_LIMIT * *PAGE_SIZE as usize;
    let stack_rlimit = current_task.thread_group().get_rlimit(Resource::STACK);
    let stack_limit = cmp::min(stack_rlimit / 4, uapi::_STK_LIM as u64 / 4 * 3);
    let mut argv_env_limit = cmp::max(page_limit_size, stack_limit as usize);

    // The limit per argument or environment variable is 32 pages.
    // See the Limits sections in https://man7.org/linux/man-pages/man2/execve.2.html
    let argv = read_exec_argv(current_task, user_argv, page_limit_size, &mut argv_env_limit)?;

    let environ = if user_environ.is_null() {
        Vec::new()
    } else {
        read_c_string_vector(current_task, user_environ, page_limit_size, &mut argv_env_limit)?
    };

    let path = &current_task.read_path(user_path)?;

    log_trace!(argv:?, environ:?, flags:?; "execveat({dir_fd}, {path})");

    let mut open_flags = OpenFlags::empty();

    if flags & AT_SYMLINK_NOFOLLOW != 0 {
        open_flags |= OpenFlags::NOFOLLOW;
    }

    if path.is_empty() && flags & AT_EMPTY_PATH == 0 {
        // If AT_EMPTY_PATH is not set, an empty path is an error.
        return error!(ENOENT);
    }

    let executable = current_task.open_file_for_exec(dir_fd, path.as_ref(), open_flags)?;

    // This path can affect script resolution (the path is appended to the script args)
    // and the auxiliary value `AT_EXECFN` from the syscall `getauxval()`
    let path = if dir_fd == FdNumber::AT_FDCWD {
        // The file descriptor is CWD, so the path is exactly
        // what the user specified.
        path.to_vec()
    } else {
        // The path is `/dev/fd/N/P` where N is the file descriptor
        // number and P is the user-provided path (if relative and non-empty).
        //
        // See https://man7.org/linux/man-pages/man2/execveat.2.html#NOTES
        match path.first() {
            Some(b'/') => {
                // The user-provided path is absolute, so dir_fd is ignored.
                path.to_vec()
            }
            Some(_) => {
                // User-provided path is relative, append it.
                let mut new_path = format!("/dev/fd/{}/", dir_fd.raw()).into_bytes();
                new_path.append(&mut path.to_vec());
                new_path
            }
            // User-provided path is empty
            None => format!("/dev/fd/{}", dir_fd.raw()).into_bytes(),
        }
    };

    let path = CString::new(path).map_err(|_| errno!(EINVAL))?;

    current_task.exec(executable, path, argv, environ)?;
    Ok(())
}

pub fn sys_getcpu(
    current_task: &CurrentTask,
    cpu_out: UserRef<u32>,
    node_out: UserRef<u32>,
) -> Result<(), Errno> {
    // "When either cpu or node is NULL nothing is written to the respective pointer."
    // from https://man7.org/linux/man-pages/man2/getcpu.2.html
    if !cpu_out.is_null() {
        let thread_stats = current_task
            .running_state()
            .thread
            .get()
            .expect("current thread is never None when executing")
            .thread
            .stats()
            .map_err(|e| errno!(EINVAL, format!("getting thread stats failed {e:?}")))?;
        current_task.write_object(cpu_out, &thread_stats.last_scheduled_cpu)?;
    }
    if !node_out.is_null() {
        // Zircon does not yet have a concept of NUMA task scheduling, always tell userspace that
        // it's on the "first" node which should be true for non-NUMA systems.
        track_stub!(TODO("https://fxbug.dev/325643815"), "getcpu() numa node");
        current_task.write_object(node_out, &0)?;
    }
    Ok(())
}

pub fn sys_getpid(current_task: &CurrentTask) -> Result<pid_t, Errno> {
    Ok(current_task.get_pid())
}

pub fn sys_gettid(current_task: &CurrentTask) -> Result<pid_t, Errno> {
    Ok(current_task.get_tid())
}

pub fn sys_getppid(current_task: &CurrentTask) -> Result<pid_t, Errno> {
    Ok(current_task.thread_group().read().get_ppid())
}

pub(crate) fn get_task_or_current(
    current_task: &CurrentTask,
    pid: pid_t,
) -> Result<Arc<Task>, Errno> {
    if pid == 0 { Ok(current_task.task.clone()) } else { current_task.get_task(pid) }
}

pub fn sys_getsid(current_task: &CurrentTask, pid: pid_t) -> Result<pid_t, Errno> {
    let target_task = get_task_or_current(current_task, pid)?;
    if pid != 0 {
        security::check_task_getsid(current_task, &target_task)?;
    }
    let sid = target_task.thread_group().read().session.id;
    Ok(sid)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_getpgrp(current_task: &CurrentTask) -> Result<pid_t, Errno> {
    Ok(current_task.thread_group().pgid().id)
}

pub fn sys_getpgid(current_task: &CurrentTask, pid: pid_t) -> Result<pid_t, Errno> {
    let task = get_task_or_current(current_task, pid)?;

    security::check_getpgid_access(current_task, &task)?;
    Ok(task.thread_group().pgid().id)
}

pub fn sys_setpgid(current_task: &CurrentTask, pid: pid_t, pgid: pid_t) -> Result<(), Errno> {
    if pgid < 0 {
        return error!(EINVAL);
    }
    let task = get_task_or_current(current_task, pid)?;
    let pgid = if pgid == 0 {
        task.pid.clone()
    } else {
        current_task.kernel().pids.get(pgid).map_err(|_| errno!(EPERM))?
    };

    current_task.thread_group().setpgid(current_task, &task, &pgid)
}

// A non-root process is allowed to set any of its three uids to the value of any other. The
// CAP_SETUID capability bypasses these checks and allows setting any uid to any integer. Likewise
// for gids.
fn new_uid_allowed(current_task: &CurrentTask, uid: uid_t) -> bool {
    let current_creds = current_task.current_creds();
    uid == current_creds.uid
        || uid == current_creds.euid
        || uid == current_creds.saved_uid
        || security::is_task_capable_noaudit(current_task, CAP_SETUID)
}

fn new_gid_allowed(current_task: &CurrentTask, gid: gid_t) -> bool {
    let current_creds = current_task.current_creds();
    gid == current_creds.gid
        || gid == current_creds.egid
        || gid == current_creds.saved_gid
        || security::is_task_capable_noaudit(current_task, CAP_SETGID)
}

pub fn sys_getuid(current_task: &CurrentTask) -> Result<uid_t, Errno> {
    Ok(current_task.current_creds().uid)
}

pub fn sys_getgid(current_task: &CurrentTask) -> Result<gid_t, Errno> {
    Ok(current_task.current_creds().gid)
}

pub fn sys_setuid(current_task: &CurrentTask, uid: uid_t) -> Result<(), Errno> {
    if uid == uid_t::MAX {
        return error!(EINVAL);
    }
    if !new_uid_allowed(&current_task, uid) {
        return error!(EPERM);
    }

    let prev = current_task.current_creds();
    let mut creds = Credentials::clone(&prev);
    creds.euid = uid;
    creds.fsuid = uid;
    if security::is_task_capable_noaudit(current_task, CAP_SETUID) {
        creds.uid = uid;
        creds.saved_uid = uid;
    }

    security::task_fix_setuid(current_task, &mut creds, &prev, security::SetuidFlags::Id)?;
    std::mem::drop(prev);
    current_task.set_creds(creds);
    Ok(())
}

pub fn sys_setgid(current_task: &CurrentTask, gid: gid_t) -> Result<(), Errno> {
    if gid == gid_t::MAX {
        return error!(EINVAL);
    }
    if !new_gid_allowed(&current_task, gid) {
        return error!(EPERM);
    }

    let mut creds = Credentials::clone(&current_task.current_creds());
    creds.egid = gid;
    creds.fsgid = gid;
    if security::is_task_capable_noaudit(current_task, CAP_SETGID) {
        creds.gid = gid;
        creds.saved_gid = gid;
    }
    current_task.set_creds(creds);
    Ok(())
}

pub fn sys_geteuid(current_task: &CurrentTask) -> Result<uid_t, Errno> {
    Ok(current_task.current_creds().euid)
}

pub fn sys_getegid(current_task: &CurrentTask) -> Result<gid_t, Errno> {
    Ok(current_task.current_creds().egid)
}

pub fn sys_setfsuid(current_task: &CurrentTask, fsuid: uid_t) -> Result<uid_t, Errno> {
    let prev = current_task.current_creds();
    let prev_fsuid = prev.fsuid;
    if fsuid != u32::MAX && fsuid != prev_fsuid && new_uid_allowed(&current_task, fsuid) {
        let mut creds = Credentials::clone(&prev);
        creds.fsuid = fsuid;
        if security::task_fix_setuid(current_task, &mut creds, &prev, security::SetuidFlags::Fs)
            .is_ok()
        {
            std::mem::drop(prev);
            current_task.set_creds(creds);
        }
    }

    Ok(prev_fsuid)
}

pub fn sys_setfsgid(current_task: &CurrentTask, fsgid: gid_t) -> Result<gid_t, Errno> {
    let prev = current_task.current_creds();
    let prev_fsgid = prev.fsgid;

    if fsgid != u32::MAX && fsgid != prev_fsgid && new_gid_allowed(&current_task, fsgid) {
        let mut creds = Credentials::clone(&prev);
        creds.fsgid = fsgid;
        std::mem::drop(prev);
        current_task.set_creds(creds);
    }

    Ok(prev_fsgid)
}

pub fn sys_getresuid(
    current_task: &CurrentTask,
    ruid_addr: UserRef<uid_t>,
    euid_addr: UserRef<uid_t>,
    suid_addr: UserRef<uid_t>,
) -> Result<(), Errno> {
    let creds = current_task.current_creds();
    current_task.write_object(ruid_addr, &creds.uid)?;
    current_task.write_object(euid_addr, &creds.euid)?;
    current_task.write_object(suid_addr, &creds.saved_uid)?;
    Ok(())
}

pub fn sys_getresgid(
    current_task: &CurrentTask,
    rgid_addr: UserRef<gid_t>,
    egid_addr: UserRef<gid_t>,
    sgid_addr: UserRef<gid_t>,
) -> Result<(), Errno> {
    let creds = current_task.current_creds();
    current_task.write_object(rgid_addr, &creds.gid)?;
    current_task.write_object(egid_addr, &creds.egid)?;
    current_task.write_object(sgid_addr, &creds.saved_gid)?;
    Ok(())
}

pub fn sys_setreuid(current_task: &CurrentTask, ruid: uid_t, euid: uid_t) -> Result<(), Errno> {
    // Linux setreuid() uses asymmetric checks: ruid cannot be set
    // to saved_uid, while euid can. This prevents regaining root via
    // setreuid after a privilege drop when setresuid would be required.
    let validate_ruid = |uid: uid_t| {
        let creds = current_task.current_creds();
        uid == u32::MAX
            || uid == creds.uid
            || uid == creds.euid
            || security::is_task_capable_noaudit(current_task, CAP_SETUID)
    };
    let validate_euid = |uid: uid_t| {
        let creds = current_task.current_creds();
        uid == u32::MAX
            || uid == creds.uid
            || uid == creds.euid
            || uid == creds.saved_uid
            || security::is_task_capable_noaudit(current_task, CAP_SETUID)
    };
    if !validate_ruid(ruid) || !validate_euid(euid) {
        return error!(EPERM);
    }

    let prev = current_task.current_creds();
    let mut creds = Credentials::clone(&prev);
    let is_ruid_set = ruid != u32::MAX;
    if is_ruid_set {
        creds.uid = ruid;
    }
    let is_euid_set = euid != u32::MAX;
    if is_euid_set {
        creds.euid = euid;
    }

    // If the real user ID is set (i.e., ruid is not -1) or the effective
    // user ID is set to a value not equal to the previous real user ID,
    // the saved set-user-ID will be set to the new effective user ID.
    if is_ruid_set || (is_euid_set && euid != prev.uid) {
        creds.saved_uid = creds.euid;
    }
    creds.fsuid = creds.euid;

    security::task_fix_setuid(current_task, &mut creds, &prev, security::SetuidFlags::Re)?;
    std::mem::drop(prev);
    current_task.set_creds(creds);
    Ok(())
}

pub fn sys_setregid(current_task: &CurrentTask, rgid: gid_t, egid: gid_t) -> Result<(), Errno> {
    // Same asymmetric permission model as setreuid - see above.
    let validate_rgid = |gid: gid_t| {
        let creds = current_task.current_creds();
        gid == u32::MAX
            || gid == creds.gid
            || gid == creds.egid
            || security::is_task_capable_noaudit(current_task, CAP_SETGID)
    };
    let validate_egid = |gid: gid_t| {
        let creds = current_task.current_creds();
        gid == u32::MAX
            || gid == creds.gid
            || gid == creds.egid
            || gid == creds.saved_gid
            || security::is_task_capable_noaudit(current_task, CAP_SETGID)
    };
    if !validate_rgid(rgid) || !validate_egid(egid) {
        return error!(EPERM);
    }

    let mut creds = Credentials::clone(&current_task.current_creds());
    let previous_rgid = creds.gid;
    let is_rgid_set = rgid != u32::MAX;
    if is_rgid_set {
        creds.gid = rgid;
    }
    let is_egid_set = egid != u32::MAX;
    if is_egid_set {
        creds.egid = egid;
    }

    // If the real group ID is set (i.e., rgid is not -1) or the effective
    // group ID is set to a value not equal to the previous real group ID,
    // the saved set-group-ID will be set to the new effective group ID.
    if is_rgid_set || (is_egid_set && egid != previous_rgid) {
        creds.saved_gid = creds.egid;
    }
    creds.fsgid = creds.egid;

    current_task.set_creds(creds);
    Ok(())
}

pub fn sys_setresuid(
    current_task: &CurrentTask,
    ruid: uid_t,
    euid: uid_t,
    suid: uid_t,
) -> Result<(), Errno> {
    let allowed = |uid| uid == u32::MAX || new_uid_allowed(&current_task, uid);
    if !allowed(ruid) || !allowed(euid) || !allowed(suid) {
        return error!(EPERM);
    }

    let prev = current_task.current_creds();
    if (ruid == u32::MAX || ruid == prev.uid)
        && (euid == u32::MAX || (euid == prev.euid && euid == prev.fsuid))
        && (suid == u32::MAX || suid == prev.saved_uid)
    {
        return Ok(());
    }

    let mut creds = Credentials::clone(&prev);
    if ruid != u32::MAX {
        creds.uid = ruid;
    }
    if euid != u32::MAX {
        creds.euid = euid;
    }
    if suid != u32::MAX {
        creds.saved_uid = suid;
    }
    creds.fsuid = creds.euid;
    security::task_fix_setuid(current_task, &mut creds, &prev, security::SetuidFlags::Res)?;
    std::mem::drop(prev);
    current_task.set_creds(creds);
    Ok(())
}

pub fn sys_setresgid(
    current_task: &CurrentTask,
    rgid: gid_t,
    egid: gid_t,
    sgid: gid_t,
) -> Result<(), Errno> {
    let allowed = |gid| gid == u32::MAX || new_gid_allowed(&current_task, gid);
    if !allowed(rgid) || !allowed(egid) || !allowed(sgid) {
        return error!(EPERM);
    }

    let prev = current_task.current_creds();
    if (rgid == u32::MAX || rgid == prev.gid)
        && (egid == u32::MAX || (egid == prev.egid && egid == prev.fsgid))
        && (sgid == u32::MAX || sgid == prev.saved_gid)
    {
        return Ok(());
    }

    let mut creds = Credentials::clone(&prev);
    if rgid != u32::MAX {
        creds.gid = rgid;
    }
    if egid != u32::MAX {
        creds.egid = egid;
    }
    if sgid != u32::MAX {
        creds.saved_gid = sgid;
    }
    creds.fsgid = creds.egid;
    std::mem::drop(prev);
    current_task.set_creds(creds);
    Ok(())
}

pub fn sys_exit(current_task: &CurrentTask, code: i32) -> Result<(), Errno> {
    current_task.thread_group().mark_task_exiting(current_task, ExitStatus::Exit(code as u8));
    Ok(())
}

pub fn sys_exit_group(current_task: &mut CurrentTask, code: i32) -> Result<(), Errno> {
    current_task.kill_thread_group(ExitStatus::Exit(code as u8));
    Ok(())
}

pub fn sys_ioprio_set(
    _current_task: &mut CurrentTask,
    _which: i32,
    _who: i32,
    _ioprio: i32,
) -> Result<(), Errno> {
    track_stub!(TODO("https://fxbug.dev/297591758"), "ioprio_set()");
    error!(ENOSYS)
}

#[cfg(target_arch = "x86_64")]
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

pub fn sys_prctl(
    current_task: &mut CurrentTask,
    option: u32,
    arg2: u64,
    arg3: u64,
    arg4: u64,
    arg5: u64,
) -> Result<SyscallResult, Errno> {
    if let Some(result) = security::task_prctl(current_task, option, arg2, arg3, arg4, arg5)? {
        return Ok(result);
    }

    match option {
        PR_SET_VMA => {
            if arg2 != PR_SET_VMA_ANON_NAME as u64 {
                track_stub!(TODO("https://fxbug.dev/322874826"), "prctl PR_SET_VMA", arg2);
                return error!(ENOSYS);
            }
            let addr = UserAddress::from(arg3);
            let length = arg4 as usize;
            let name_addr = UserAddress::from(arg5);
            let name = if name_addr.is_null() {
                None
            } else {
                let name = UserCString::new(UserAddress::from(arg5));
                let name = current_task.read_c_string_to_vec(name, 256).map_err(|e| {
                    // An overly long name produces EINVAL and not ENAMETOOLONG in Linux 5.15.
                    if e.code == ENAMETOOLONG { errno!(EINVAL) } else { e }
                })?;
                // Some characters are forbidden in VMA names.
                if name.iter().any(|b| {
                    matches!(b,
                        0..=0x1f |
                        0x7f..=0xff |
                        b'\\' | b'`' | b'$' | b'[' | b']'
                    )
                }) {
                    return error!(EINVAL);
                }
                Some(name)
            };
            current_task.mm()?.set_mapping_name(addr, length, name)?;
            Ok(().into())
        }
        PR_SET_DUMPABLE => {
            let mm = current_task.mm()?;
            mm.dumpable.store(match arg2 {
                0 => DumpPolicy::Disable,
                1 => DumpPolicy::User,
                _ => return error!(EINVAL),
            });
            Ok(().into())
        }
        PR_GET_DUMPABLE => {
            let mm = current_task.mm()?;
            Ok(match mm.dumpable.load() {
                DumpPolicy::Disable => 0.into(),
                DumpPolicy::User => 1.into(),
            })
        }
        PR_SET_PDEATHSIG => {
            // From <https://man7.org/linux/man-pages/man2/PR_SET_PDEATHSIG.2const.html>:
            //
            //   Set the parent-death signal of the calling process to sig (either a
            //   signal value in the range [1, NSIG - 1], or 0 to clear).  This is the
            //   signal that the calling process will get when its parent dies.
            let signal =
                if arg2 == 0 { None } else { Some(Signal::try_from(UncheckedSignal::new(arg2))?) };
            current_task.thread_group().write().set_parent_death_signal(signal);
            Ok(().into())
        }
        PR_GET_PDEATHSIG => {
            // From <https://man7.org/linux/man-pages/man2/PR_GET_PDEATHSIG.2const.html>:
            //
            //   Return the parent-death signal number of the calling process, in the
            //   location pointed to by sig.
            let signal_ptr = UserRef::<i32>::new(UserAddress::from(arg2));
            let parent_death_signal = current_task.thread_group().read().parent_death_signal();
            let signal_number = parent_death_signal.map_or(0, |signal| signal.number() as i32);
            current_task.write_object(signal_ptr, &signal_number)?;
            Ok(().into())
        }
        PR_SET_NAME => {
            let addr = UserAddress::from(arg2);
            let name =
                current_task.command_from_comm(&current_task.read_memory_to_array::<16>(addr)?);
            current_task.set_command_name(name);
            if current_task.tid == current_task.pid {
                current_task.thread_group.sync_syscall_log_level();
            }
            Ok(0.into())
        }
        PR_GET_NAME => {
            let addr = UserAddress::from(arg2);
            let name = current_task.command().prctl_name();
            current_task.write_memory(addr, &name[..])?;
            Ok(().into())
        }
        PR_SET_PTRACER => {
            let allowed_ptracers = if arg2 == PR_SET_PTRACER_ANY {
                PtraceAllowedPtracers::Any
            } else if arg2 == 0 {
                PtraceAllowedPtracers::None
            } else {
                let task = current_task.get_task(arg2 as i32).map_err(|_| errno!(EINVAL))?;
                PtraceAllowedPtracers::Some(task.pid.clone())
            };
            current_task.thread_group().write().allowed_ptracers = allowed_ptracers;
            Ok(().into())
        }
        PR_SET_NO_NEW_PRIVS => {
            // If any args are set other than arg2 to 1, this should return einval
            if arg2 != 1 || arg3 != 0 || arg4 != 0 || arg5 != 0 {
                return error!(EINVAL);
            }
            current_task.write().enable_no_new_privs();
            Ok(().into())
        }
        PR_GET_NO_NEW_PRIVS => {
            // If any args are set, this should return einval
            if arg2 != 0 || arg3 != 0 || arg4 != 0 {
                return error!(EINVAL);
            }
            Ok(current_task.read().no_new_privs().into())
        }
        PR_GET_SECCOMP => {
            if current_task.seccomp_filter_state.get() == SeccompStateValue::None {
                Ok(0.into())
            } else {
                Ok(2.into())
            }
        }
        PR_SET_SECCOMP => {
            if arg2 == SECCOMP_MODE_STRICT as u64 {
                return sys_seccomp(current_task, SECCOMP_SET_MODE_STRICT, 0, UserAddress::NULL);
            } else if arg2 == SECCOMP_MODE_FILTER as u64 {
                return sys_seccomp(current_task, SECCOMP_SET_MODE_FILTER, 0, arg3.into());
            }
            error!(EINVAL)
        }
        PR_GET_CHILD_SUBREAPER => {
            let addr = UserAddress::from(arg2);
            #[allow(clippy::bool_to_int_with_if)]
            let value: i32 =
                if current_task.thread_group().read().is_child_subreaper { 1 } else { 0 };
            current_task.write_object(addr.into(), &value)?;
            Ok(().into())
        }
        PR_SET_CHILD_SUBREAPER => {
            current_task.thread_group().write().is_child_subreaper = arg2 != 0;
            Ok(().into())
        }
        PR_SET_TIMERSLACK => {
            current_task.write().set_timerslack_ns(arg2);
            Ok(().into())
        }
        PR_GET_TIMERSLACK => Ok(current_task.read().timerslack_ns.into()),
        #[cfg(target_arch = "aarch64")]
        PR_GET_TAGGED_ADDR_CTRL => {
            track_stub!(TODO("https://fxbug.dev/408554469"), "PR_GET_TAGGED_ADDR_CTRL");
            Ok(0.into())
        }
        #[cfg(target_arch = "aarch64")]
        PR_SET_TAGGED_ADDR_CTRL => match u32::try_from(arg2).map_err(|_| errno!(EINVAL))? {
            // Only untagged pointers are allowed, the default.
            0 => Ok(().into()),
            PR_TAGGED_ADDR_ENABLE => {
                track_stub!(TODO("https://fxbug.dev/408554469"), "PR_TAGGED_ADDR_ENABLE");
                error!(EINVAL)
            }
            unknown_mode => {
                track_stub!(
                    TODO("https://fxbug.dev/408554469"),
                    "PR_SET_TAGGED_ADDR_CTRL unknown mode",
                    unknown_mode,
                );
                error!(EINVAL)
            }
        },
        #[cfg(target_arch = "aarch64")]
        starnix_uapi::PR_SVE_GET_VL => {
            // Like Linux, ignore `arg2`..`arg5`: `prctl` is variadic, so callers leave the unused
            // arguments uninitialized.
            if !current_task.thread_state.extended_pstate.has_sve() {
                return error!(EINVAL);
            }
            Ok((sve_prctl_status(current_task) as usize).into())
        }
        #[cfg(target_arch = "aarch64")]
        starnix_uapi::PR_SVE_SET_VL => {
            // Like Linux, ignore `arg3`..`arg5`.
            if !current_task.thread_state.extended_pstate.has_sve() {
                return error!(EINVAL);
            }
            let arg = u32::try_from(arg2).map_err(|_| errno!(EINVAL))?;
            let valid_mask = starnix_uapi::PR_SVE_VL_LEN_MASK
                | starnix_uapi::PR_SVE_VL_INHERIT
                | starnix_uapi::PR_SVE_SET_VL_ONEXEC;
            if (arg & !valid_mask) != 0 {
                return error!(EINVAL);
            }
            let vl = arg & starnix_uapi::PR_SVE_VL_LEN_MASK;
            if vl < starnix_uapi::SVE_VL_MIN
                || vl > starnix_uapi::SVE_VL_MAX
                || vl % starnix_uapi::SVE_VQ_BYTES != 0
            {
                return error!(EINVAL);
            }
            // The only supported vector length is 128 bits (`SVE_VL_MIN`), so every valid request,
            // whether immediate or deferred with `PR_SVE_SET_VL_ONEXEC`, clamps to the thread's
            // current vector length. As on Linux, setting the current vector length leaves the
            // SVE register state untouched, while the `PR_SVE_VL_INHERIT` setting is always
            // updated.
            current_task
                .thread_state
                .extended_pstate
                .set_sve_vl_inherit((arg & starnix_uapi::PR_SVE_VL_INHERIT) != 0);
            Ok((sve_prctl_status(current_task) as usize).into())
        }
        _ => {
            track_stub!(TODO("https://fxbug.dev/322874733"), "prctl fallthrough", option);
            error!(ENOSYS)
        }
    }
}

/// Returns the value reported by `prctl(PR_SVE_GET_VL)` and `prctl(PR_SVE_SET_VL)`: the thread's
/// SVE vector length in bytes, which is always 128 bits (`SVE_VL_MIN`) on Starnix, OR-ed with
/// `PR_SVE_VL_INHERIT` when the vector length is inherited across `execve`.
#[cfg(target_arch = "aarch64")]
fn sve_prctl_status(current_task: &CurrentTask) -> u32 {
    let inherit = if current_task.thread_state.extended_pstate.sve_vl_inherit() {
        starnix_uapi::PR_SVE_VL_INHERIT
    } else {
        0
    };
    starnix_uapi::SVE_VL_MIN | inherit
}

pub fn sys_ptrace(
    current_task: &mut CurrentTask,
    request: u32,
    pid: pid_t,
    addr: UserAddress,
    data: UserAddress,
) -> Result<SyscallResult, Errno> {
    if request == PTRACE_TRACEME {
        return ptrace_traceme(current_task);
    }
    let pid = current_task.kernel().pids.get(pid)?;
    match request {
        PTRACE_ATTACH => ptrace_attach(current_task, &pid, PtraceAttachType::Attach, data),
        PTRACE_SEIZE => ptrace_attach(current_task, &pid, PtraceAttachType::Seize, data),
        _ => {
            // Every other request requires the caller to be the tracee's tracer, including
            // requests such as PTRACE_KILL that do not require the tracee to be stopped.
            let tracee = Tracee::new(current_task, &pid)?;
            ptrace_dispatch(tracee, request, addr, data)
        }
    }
}

pub fn sys_set_tid_address(
    current_task: &CurrentTask,
    user_tid: UserRef<pid_t>,
) -> Result<pid_t, Errno> {
    current_task.write().clear_child_tid = user_tid;
    Ok(current_task.get_tid())
}

pub fn sys_getrusage(
    current_task: &CurrentTask,
    who: i32,
    user_usage: RUsagePtr,
) -> Result<(), Errno> {
    const RUSAGE_SELF: i32 = starnix_uapi::uapi::RUSAGE_SELF as i32;
    const RUSAGE_THREAD: i32 = starnix_uapi::uapi::RUSAGE_THREAD as i32;
    track_stub!(TODO("https://fxbug.dev/297370242"), "real rusage");
    let time_stats = match who {
        RUSAGE_CHILDREN => current_task.task.thread_group().read().children_time_stats,
        RUSAGE_SELF => current_task.task.thread_group().time_stats(),
        RUSAGE_THREAD => current_task.task.time_stats(),
        _ => return error!(EINVAL),
    };

    let usage = rusage {
        ru_utime: timeval_from_duration(time_stats.user_time),
        ru_stime: timeval_from_duration(time_stats.system_time),
        ..rusage::default()
    };
    current_task.write_object(user_usage, &usage)?;

    Ok(())
}

type PrLimitRef = UserRef<uapi::rlimit>;

pub fn sys_getrlimit(
    current_task: &CurrentTask,
    resource: u32,
    user_rlimit: PrLimitRef,
) -> Result<(), Errno> {
    sys_prlimit64(current_task, 0, resource, PrLimitRef::default(), user_rlimit)
}

pub fn sys_setrlimit(
    current_task: &CurrentTask,
    resource: u32,
    user_rlimit: PrLimitRef,
) -> Result<(), Errno> {
    sys_prlimit64(current_task, 0, resource, user_rlimit, PrLimitRef::default())
}

pub fn sys_prlimit64(
    current_task: &CurrentTask,
    pid: pid_t,
    user_resource: u32,
    new_limit_ref: PrLimitRef,
    old_limit_ref: PrLimitRef,
) -> Result<(), Errno> {
    let target_task = get_task_or_current(current_task, pid)?;

    // To get or set the resource of a process other than itself, the caller must have either:
    // * the same `uid`, `euid`, `saved_uid`, `gid`, `egid`, `saved_gid` as the target.
    // * the CAP_SYS_RESOURCE
    if current_task.get_pid() != target_task.get_pid() {
        let self_creds = current_task.current_creds();
        let target_creds = target_task.real_creds();
        if self_creds.uid != target_creds.uid
            || self_creds.euid != target_creds.euid
            || self_creds.saved_uid != target_creds.saved_uid
            || self_creds.gid != target_creds.gid
            || self_creds.egid != target_creds.egid
            || self_creds.saved_gid != target_creds.saved_gid
        {
            security::check_task_capable(current_task, CAP_SYS_RESOURCE)?;
        }
        security::task_prlimit(
            current_task,
            &target_task,
            !old_limit_ref.is_null(),
            !new_limit_ref.is_null(),
        )?;
    }

    let resource = Resource::from_raw(user_resource)?;

    let new_limit = if new_limit_ref.is_null() {
        None
    } else {
        let new_limit = current_task.read_object(new_limit_ref)?;
        if new_limit.rlim_cur > new_limit.rlim_max {
            return error!(EINVAL);
        }
        Some(new_limit)
    };
    let old_limit = ThreadGroup::adjust_rlimits(current_task, &target_task, resource, new_limit)?;
    // Note: Routing `Resource::STACK` through `ThreadGroup::adjust_rlimits` updates the stored
    // limit (visible via `getrlimit`/`prlimit64`, `/proc/[pid]/limits`, and `execve` argument size
    // checks), but Starnix does not yet enforce `RLIMIT_STACK` when creating or growing stack
    // mappings.
    if resource == Resource::STACK && new_limit.is_some() {
        track_stub!(
            TODO("https://fxbug.dev/571982693"),
            "prlimit64 does not enforce RLIMIT_STACK on stack growth"
        );
    }
    if !old_limit_ref.is_null() {
        current_task.write_object(old_limit_ref, &old_limit)?;
    }
    Ok(())
}

pub fn sys_quotactl(
    _current_task: &CurrentTask,
    _cmd: i32,
    _special: UserRef<c_char>,
    _id: i32,
    _addr: UserRef<c_char>,
) -> Result<SyscallResult, Errno> {
    track_stub!(TODO("https://fxbug.dev/297302197"), "quotacl()");
    error!(ENOSYS)
}

pub fn sys_capget(
    current_task: &CurrentTask,
    user_header: UserRef<__user_cap_header_struct>,
    user_data: UserRef<__user_cap_data_struct>,
) -> Result<(), Errno> {
    let mut header = current_task.read_object(user_header)?;
    let is_version_valid =
        [_LINUX_CAPABILITY_VERSION_1, _LINUX_CAPABILITY_VERSION_2, _LINUX_CAPABILITY_VERSION_3]
            .contains(&header.version);
    if !is_version_valid {
        header.version = _LINUX_CAPABILITY_VERSION_3;
        current_task.write_object(user_header, &header)?;
    }
    if user_data.is_null() {
        return Ok(());
    }
    if !is_version_valid || header.pid < 0 {
        return error!(EINVAL);
    }

    let target_task = get_task_or_current(current_task, header.pid)?;

    let (effective, inheritable, permitted) = security::capget(current_task, &target_task)?;

    match header.version {
        _LINUX_CAPABILITY_VERSION_1 => {
            let data: [__user_cap_data_struct; 1] = [__user_cap_data_struct {
                effective: effective.as_abi_v1(),
                inheritable: inheritable.as_abi_v1(),
                permitted: permitted.as_abi_v1(),
            }];
            current_task.write_objects(user_data, &data)?;
        }
        _LINUX_CAPABILITY_VERSION_2 | _LINUX_CAPABILITY_VERSION_3 => {
            // Return 64 bit capabilities as two sets of 32 bit capabilities, little endian
            let (permitted, effective, inheritable) =
                (permitted.as_abi_v3(), effective.as_abi_v3(), inheritable.as_abi_v3());
            let data: [__user_cap_data_struct; 2] = [
                __user_cap_data_struct {
                    effective: effective.0,
                    inheritable: inheritable.0,
                    permitted: permitted.0,
                },
                __user_cap_data_struct {
                    effective: effective.1,
                    inheritable: inheritable.1,
                    permitted: permitted.1,
                },
            ];
            current_task.write_objects(user_data, &data)?;
        }
        _ => {
            unreachable!("already returned if Linux capability version is not valid")
        }
    }
    Ok(())
}

pub fn sys_capset(
    current_task: &CurrentTask,
    user_header: UserRef<__user_cap_header_struct>,
    user_data: UserRef<__user_cap_data_struct>,
) -> Result<(), Errno> {
    let mut header = current_task.read_object(user_header)?;
    let is_version_valid =
        [_LINUX_CAPABILITY_VERSION_1, _LINUX_CAPABILITY_VERSION_2, _LINUX_CAPABILITY_VERSION_3]
            .contains(&header.version);
    if !is_version_valid {
        header.version = _LINUX_CAPABILITY_VERSION_3;
        current_task.write_object(user_header, &header)?;
        return error!(EINVAL);
    }
    if header.pid != 0 && header.pid != current_task.tid.id {
        return error!(EPERM);
    }

    let (new_permitted, new_effective, new_inheritable) = match header.version {
        _LINUX_CAPABILITY_VERSION_1 => {
            let data = current_task.read_object(user_data)?;
            (
                Capabilities::from_abi_v1(data.permitted),
                Capabilities::from_abi_v1(data.effective),
                Capabilities::from_abi_v1(data.inheritable),
            )
        }
        _LINUX_CAPABILITY_VERSION_2 | _LINUX_CAPABILITY_VERSION_3 => {
            let data =
                current_task.read_objects_to_array::<__user_cap_data_struct, 2>(user_data)?;
            (
                Capabilities::from_abi_v3((data[0].permitted, data[1].permitted)),
                Capabilities::from_abi_v3((data[0].effective, data[1].effective)),
                Capabilities::from_abi_v3((data[0].inheritable, data[1].inheritable)),
            )
        }
        _ => {
            unreachable!("already returned if Linux capability version is not valid")
        }
    };

    let mut creds = Credentials::clone(&current_task.current_creds());
    security::capset(current_task, &mut creds, new_effective, new_inheritable, new_permitted)?;
    current_task.set_creds(creds);
    Ok(())
}

pub fn sys_seccomp(
    current_task: &mut CurrentTask,
    operation: u32,
    flags: u32,
    args: UserAddress,
) -> Result<SyscallResult, Errno> {
    match operation {
        SECCOMP_SET_MODE_STRICT => {
            if flags != 0 || args != UserAddress::NULL {
                return error!(EINVAL);
            }
            // Hold the thread group write lock to serialize mode transitions against
            // `SECCOMP_FILTER_FLAG_TSYNC` from sibling threads.
            let tg_state = current_task.thread_group().write();
            current_task.write().set_seccomp_strict(&tg_state)?;
            Ok(().into())
        }
        SECCOMP_SET_MODE_FILTER => {
            if flags
                & (SECCOMP_FILTER_FLAG_LOG
                    | SECCOMP_FILTER_FLAG_NEW_LISTENER
                    | SECCOMP_FILTER_FLAG_SPEC_ALLOW
                    | SECCOMP_FILTER_FLAG_TSYNC
                    | SECCOMP_FILTER_FLAG_TSYNC_ESRCH)
                != flags
            {
                return error!(EINVAL);
            }
            if (flags & SECCOMP_FILTER_FLAG_TSYNC == 0)
                && (flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH != 0)
            {
                return error!(EINVAL);
            }
            if (flags & SECCOMP_FILTER_FLAG_NEW_LISTENER != 0)
                && (flags & SECCOMP_FILTER_FLAG_TSYNC != 0)
                && (flags & SECCOMP_FILTER_FLAG_TSYNC_ESRCH == 0)
            {
                return error!(EINVAL);
            }
            let fprog: SockFProg = current_task
                .read_object(SockFProgPtr::new(args))?
                .try_into()
                .map_err(|_| errno!(EINVAL))?;
            if fprog.len > BPF_MAXINSNS || fprog.len == 0 {
                return error!(EINVAL);
            }
            let code: Vec<sock_filter> =
                current_task.read_objects_to_vec(fprog.filter, fprog.len as usize)?;

            if !current_task.read().no_new_privs() {
                security::check_task_capable(current_task, CAP_SYS_ADMIN)
                    .map_err(|_| errno!(EACCES))?;
            }
            current_task.add_seccomp_filter(code, flags)
        }
        SECCOMP_GET_ACTION_AVAIL => {
            if flags != 0 || args.is_null() {
                return error!(EINVAL);
            }
            let action: u32 = current_task.read_object(UserRef::new(args))?;
            SeccompAction::is_action_available(action)
        }
        SECCOMP_GET_NOTIF_SIZES => {
            if flags != 0 {
                return error!(EINVAL);
            }
            track_stub!(TODO("https://fxbug.dev/322874791"), "SECCOMP_GET_NOTIF_SIZES");
            error!(ENOSYS)
        }
        _ => {
            track_stub!(TODO("https://fxbug.dev/322874916"), "seccomp fallthrough", operation);
            error!(EINVAL)
        }
    }
}

pub fn sys_setgroups(
    current_task: &CurrentTask,
    size: usize,
    groups_addr: UserAddress,
) -> Result<(), Errno> {
    if size > NGROUPS_MAX as usize {
        return error!(EINVAL);
    }
    let groups = current_task.read_objects_to_vec::<gid_t>(groups_addr.into(), size)?;
    security::check_task_capable(current_task, CAP_SETGID)?;
    let mut creds = Credentials::clone(&current_task.current_creds());
    creds.groups = groups;
    current_task.set_creds(creds);
    Ok(())
}

pub fn sys_getgroups(
    current_task: &CurrentTask,
    size: usize,
    groups_addr: UserAddress,
) -> Result<usize, Errno> {
    if size > NGROUPS_MAX as usize {
        return error!(EINVAL);
    }
    let creds = current_task.current_creds();
    if size != 0 {
        if size < creds.groups.len() {
            return error!(EINVAL);
        }
        current_task.write_memory(groups_addr, creds.groups.as_slice().as_bytes())?;
    }
    Ok(creds.groups.len())
}

pub fn sys_setsid(current_task: &CurrentTask) -> Result<pid_t, Errno> {
    current_task.thread_group().setsid()?;
    Ok(current_task.get_pid())
}

pub fn sys_setns(current_task: &CurrentTask, ns_fd: FdNumber, ns_type: c_int) -> Result<(), Errno> {
    let file_handle = current_task.files().get(ns_fd)?;

    // From man pages this is not quite right because some namespace types require more capabilities
    // or require this capability in multiple namespaces, but it should cover our current test
    // cases and we can make this more nuanced once more namespace types are supported.
    security::check_task_capable(current_task, CAP_SYS_ADMIN)?;

    if let Some(mount_ns) = file_handle.downcast_file::<MountNamespaceFile>() {
        if !(ns_type == 0 || ns_type == CLONE_NEWNS as i32) {
            log_trace!("invalid type");
            return error!(EINVAL);
        }

        track_stub!(TODO("https://fxbug.dev/297312091"), "setns CLONE_FS limitations");
        current_task.fs().set_namespace(mount_ns.0.clone())?;
        return Ok(());
    }

    if let Some(_pidfd) = file_handle.downcast_file::<PidFdFileObject>() {
        track_stub!(TODO("https://fxbug.dev/297312844"), "setns w/ pidfd");
        return error!(ENOSYS);
    }

    track_stub!(TODO("https://fxbug.dev/322893829"), "unknown ns file for setns, see logs");
    log_info!("ns_fd was not a supported namespace file: {}", file_handle.ops_type_name());
    error!(EINVAL)
}

pub fn sys_unshare(current_task: &CurrentTask, flags: u32) -> Result<(), Errno> {
    const IMPLEMENTED_FLAGS: u32 = CLONE_FILES | CLONE_FS | CLONE_NEWNS | CLONE_NEWUTS;
    if flags & !IMPLEMENTED_FLAGS != 0 {
        track_stub!(TODO("https://fxbug.dev/322893372"), "unshare", flags & !IMPLEMENTED_FLAGS);
        return error!(EINVAL);
    }

    // Implied flags (matching Linux behavior):
    // CLONE_NEWNS implies CLONE_FS so that unsharing the mount namespace also unshares the
    // filesystem context (cwd, root, umask).
    let flags = if (flags & CLONE_NEWNS) != 0 { flags | CLONE_FS } else { flags };

    // Validate capabilities before mutating any task state so that a permission error fails
    // atomically without partially unsharing files or fs. This remains atomic only because none of
    // the unshare steps below can fail; if a fallible step is added later, restructure this to
    // stage new state before committing it.
    if (flags & (CLONE_NEWNS | CLONE_NEWUTS)) != 0 {
        security::check_task_capable(current_task, CAP_SYS_ADMIN)?;
    }

    if (flags & CLONE_FILES) != 0 {
        current_task.running_state().unshare_files(current_task);
    }

    if (flags & CLONE_FS) != 0 {
        current_task.unshare_fs();
    }

    if (flags & CLONE_NEWNS) != 0 {
        current_task.fs().unshare_namespace();
    }

    if (flags & CLONE_NEWUTS) != 0 {
        // Fork the UTS namespace.
        let mut task_state = current_task.write();
        let new_uts_ns = task_state.uts_ns.read().clone();
        task_state.uts_ns = Arc::new(new_uts_ns.into());
    }

    Ok(())
}

pub fn sys_swapon(
    current_task: &CurrentTask,
    user_path: UserCString,
    flags: u32,
) -> Result<(), Errno> {
    const MAX_SWAPFILES: usize = 32; // See https://man7.org/linux/man-pages/man2/swapon.2.html
    // Mask of valid swapon(2) priority/flags bits.
    const SWAP_FLAGS_VALID: u32 = 0x7ffff;

    if (flags & !SWAP_FLAGS_VALID) != 0 {
        return error!(EINVAL);
    }

    security::check_task_capable(current_task, CAP_SYS_ADMIN)?;

    if flags != 0 {
        track_stub!(TODO("https://fxbug.dev/322893905"), "swapon flags", flags);
    }

    let path = current_task.read_path(user_path)?;
    let file = current_task.open_file(path.as_ref(), OpenFlags::RDWR)?;

    let node = file.node();
    let mode = node.info().mode;
    if !mode.is_reg() && !mode.is_blk() {
        return error!(EINVAL);
    }

    // We determined this magic number by using the mkswap tool and the file tool. The mkswap tool
    // populates a few bytes in the file, including a UUID, which can be replaced with zeros while
    // still being recognized by the file tool. This string appears at a fixed offset
    // (MAGIC_OFFSET) in the file, which looks quite like a magic number.
    const MAGIC_OFFSET: usize = 0xff6;
    let swap_magic = b"SWAPSPACE2";
    let mut buffer = VecOutputBuffer::new(swap_magic.len());
    if file.read_at(current_task, MAGIC_OFFSET, &mut buffer)? != swap_magic.len()
        || buffer.data() != swap_magic
    {
        return error!(EINVAL);
    }

    let mut swap_files = current_task.kernel().swap_files.lock();
    for swap_node in swap_files.iter() {
        if Arc::ptr_eq(swap_node, node) {
            return error!(EBUSY);
        }
    }
    if swap_files.len() >= MAX_SWAPFILES {
        return error!(EPERM);
    }
    swap_files.push(node.clone());
    Ok(())
}

pub fn sys_swapoff(current_task: &CurrentTask, user_path: UserCString) -> Result<(), Errno> {
    security::check_task_capable(current_task, CAP_SYS_ADMIN)?;

    let path = current_task.read_path(user_path)?;
    let file = current_task.open_file(path.as_ref(), OpenFlags::RDWR)?;
    let node = file.node();

    let mut swap_files = current_task.kernel().swap_files.lock();
    let original_length = swap_files.len();
    swap_files.retain(|swap_node| !Arc::ptr_eq(swap_node, node));
    if swap_files.len() == original_length {
        return error!(EINVAL);
    }
    Ok(())
}

#[derive(Default, Debug, IntoBytes, KnownLayout, FromBytes, Immutable)]
#[repr(C)]
struct KcmpParams {
    mask: usize,
    shuffle: usize,
}

static KCMP_PARAMS: LazyLock<KcmpParams> = LazyLock::new(|| {
    let mut params = KcmpParams::default();
    starnix_crypto::cprng_draw(params.as_mut_bytes());
    // Ensure the shuffle is odd so that multiplying a usize by this value is a permutation.
    params.shuffle |= 1;
    params
});

fn obfuscate_value(value: usize) -> usize {
    let KcmpParams { mask, shuffle } = *KCMP_PARAMS;
    (value ^ mask).wrapping_mul(shuffle)
}

fn obfuscate_ptr<T>(ptr: *const T) -> usize {
    obfuscate_value(ptr as usize)
}

fn obfuscate_arc<T>(arc: &Arc<T>) -> usize {
    obfuscate_ptr(Arc::as_ptr(arc))
}

pub fn sys_kcmp(
    current_task: &CurrentTask,
    pid1: pid_t,
    pid2: pid_t,
    resource_type: u32,
    index1: u64,
    index2: u64,
) -> Result<u32, Errno> {
    let task1 = current_task.get_task(pid1)?;
    let task2 = current_task.get_task(pid2)?;

    // Validated after the access checks, so that access errors take precedence.
    let resource_type = KcmpResource::from_raw(resource_type);

    // Returns an obfuscated identifier for the resource of the scoped task (identified by
    // `index` if applicable) to compare, together with an owning reference to the resource. The
    // reference keeps the resource alive until the comparison is done, so that its identifier
    // cannot be reused by another resource in the meantime, and ensures that the resource is not
    // released while holding the exec update lock.
    let get_resource = |scope: &mut TaskExecReadScope<'_>,
                        index: u64|
     -> Result<(usize, Arc<dyn Send + Sync>), Errno> {
        match resource_type.clone()? {
            KcmpResource::FILE => {
                // TODO: Test whether O_PATH is allowed here. Conceptually, seems like
                //       O_PATH should be allowed, but we haven't tested it yet.
                let fd = FdNumber::from_raw(index.try_into().map_err(|_| errno!(EBADF))?);
                let file = scope.files()?.get_allowing_opath(fd)?;
                Ok((obfuscate_arc(&file), file as Arc<dyn Send + Sync>))
            }
            KcmpResource::FILES => {
                let files = scope.files()?;
                Ok((obfuscate_value(files.id().raw()), files.clone() as Arc<dyn Send + Sync>))
            }
            KcmpResource::FS => {
                let fs = scope.fs()?;
                Ok((obfuscate_arc(fs), fs.clone() as Arc<dyn Send + Sync>))
            }
            KcmpResource::SIGHAND => {
                let signal_actions = scope.task().thread_group().clone_signal_actions();
                Ok((obfuscate_arc(&signal_actions), signal_actions as Arc<dyn Send + Sync>))
            }
            KcmpResource::VM => {
                let mm = scope.mm()?;
                Ok((obfuscate_arc(mm), mm.clone() as Arc<dyn Send + Sync>))
            }
            KcmpResource::SYSVSEM => error!(EOPNOTSUPP),
            _ => error!(EINVAL),
        }
    };

    // `execve(2)` replaces the memory manager, modifies the file descriptor table, and resets
    // signal handlers, so capture each task's resource consistently with the credentials that are
    // checked. The two captures are taken one at a time, rather than holding both tasks' exec
    // update locks, which would require ordering them. As a result, if one of the tasks execs
    // between the two captures, a resource that was shared may compare as different. This never
    // reveals more than either capture alone.
    let resource1 =
        current_task.check_ptrace_access_with(PTRACE_MODE_READ_REALCREDS, &task1, |scope| {
            get_resource(scope, index1)
        })?;
    let (id1, _resource1) = match resource1 {
        Ok(resource1) => resource1,
        Err(err) => {
            // Preserve ptrace `EPERM` precedence for `task2` before returning a resource error
            // from `task1`, without performing a discarded resource lookup.
            current_task.check_ptrace_access_mode(PTRACE_MODE_READ_REALCREDS, &task2)?;
            return Err(err);
        }
    };
    let (id2, _resource2) =
        current_task.check_ptrace_access_with(PTRACE_MODE_READ_REALCREDS, &task2, |scope| {
            get_resource(scope, index2)
        })??;

    // Output encoding (see <https://man7.org/linux/man-pages/man2/kcmp.2.html>):
    //
    //   0  v1 is equal to v2; in other words, the two processes share the resource.
    //   1  v1 is less than v2.
    //   2  v1 is greater than v2.
    //   3  v1 is not equal to v2, but ordering information is unavailable.
    //
    fn encode_ordering(value: cmp::Ordering) -> u32 {
        match value {
            cmp::Ordering::Equal => 0,
            cmp::Ordering::Less => 1,
            cmp::Ordering::Greater => 2,
        }
    }

    Ok(encode_ordering(id1.cmp(&id2)))
}

pub fn sys_vhangup(current_task: &CurrentTask) -> Result<(), Errno> {
    security::check_task_capable(current_task, CAP_SYS_TTY_CONFIG)?;
    track_stub!(TODO("https://fxbug.dev/324079257"), "vhangup");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::task::{SeccompFilter, SeccompFilterContainer};
    use starnix_core::testing::{
        AutoReleasableTask, create_task, map_memory, spawn_kernel_and_run,
    };
    use starnix_syscalls::SUCCESS;
    use starnix_task_command::TaskCommand;
    use starnix_uapi::auth::{CAP_DAC_OVERRIDE, CAP_SYS_PTRACE, Credentials, SecureBits};
    use starnix_uapi::signals::SIGCHLD;
    use starnix_uapi::uapi::{kcmp_type_KCMP_SYSVSEM, kcmp_type_KCMP_TYPES, kcmp_type_KCMP_VM};
    use starnix_uapi::{BPF_K, BPF_RET, CLONE_SIGHAND, CLONE_THREAD, CLONE_VM, SECCOMP_RET_ALLOW};
    use std::ffi::CString;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[::fuchsia::test]
    async fn test_prctl_set_vma_anon_name() {
        spawn_kernel_and_run(async |current_task| {
            let mapped_address = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let name_addr = (mapped_address + 128u64).unwrap();
            let name = "test-name\0";
            current_task.write_memory(name_addr, name.as_bytes()).expect("failed to write name");
            sys_prctl(
                current_task,
                PR_SET_VMA,
                PR_SET_VMA_ANON_NAME as u64,
                mapped_address.ptr() as u64,
                32,
                name_addr.ptr() as u64,
            )
            .expect("failed to set name");
            assert_eq!(
                "test-name",
                current_task
                    .mm()
                    .unwrap()
                    .get_mapping_name((mapped_address + 24u64).unwrap())
                    .expect("failed to get address")
                    .unwrap()
                    .to_string(),
            );

            current_task
                .mm()
                .unwrap()
                .unmap(mapped_address, *PAGE_SIZE as usize)
                .expect("failed to unmap memory");
            assert_eq!(
                error!(EFAULT),
                current_task.mm().unwrap().get_mapping_name((mapped_address + 24u64).unwrap())
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_vma_name_special_chars() {
        spawn_kernel_and_run(async |current_task| {
            let name_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            let mapping_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            for c in 1..255 {
                let vma_name = CString::new([c]).unwrap();
                current_task.write_memory(name_addr, vma_name.as_bytes_with_nul()).unwrap();

                let result = sys_prctl(
                    current_task,
                    PR_SET_VMA,
                    PR_SET_VMA_ANON_NAME as u64,
                    mapping_addr.ptr() as u64,
                    *PAGE_SIZE,
                    name_addr.ptr() as u64,
                );

                if c > 0x1f
                    && c < 0x7f
                    && c != b'\\'
                    && c != b'`'
                    && c != b'$'
                    && c != b'['
                    && c != b']'
                {
                    assert_eq!(result, Ok(SUCCESS));
                } else {
                    assert_eq!(result, error!(EINVAL));
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_vma_name_long() {
        spawn_kernel_and_run(async |current_task| {
            let name_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            let mapping_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            let name_too_long = CString::new(vec![b'a'; 256]).unwrap();

            current_task.write_memory(name_addr, name_too_long.as_bytes_with_nul()).unwrap();

            assert_eq!(
                sys_prctl(
                    current_task,
                    PR_SET_VMA,
                    PR_SET_VMA_ANON_NAME as u64,
                    mapping_addr.ptr() as u64,
                    *PAGE_SIZE,
                    name_addr.ptr() as u64,
                ),
                error!(EINVAL)
            );

            let name_just_long_enough = CString::new(vec![b'a'; 255]).unwrap();

            current_task
                .write_memory(name_addr, name_just_long_enough.as_bytes_with_nul())
                .unwrap();

            assert_eq!(
                sys_prctl(
                    current_task,
                    PR_SET_VMA,
                    PR_SET_VMA_ANON_NAME as u64,
                    mapping_addr.ptr() as u64,
                    *PAGE_SIZE,
                    name_addr.ptr() as u64,
                ),
                Ok(SUCCESS)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_vma_name_misaligned() {
        spawn_kernel_and_run(async |current_task| {
            let name_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            let mapping_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            let name = CString::new("name").unwrap();
            current_task.write_memory(name_addr, name.as_bytes_with_nul()).unwrap();

            // Passing a misaligned pointer to the start of the named region fails.
            assert_eq!(
                sys_prctl(
                    current_task,
                    PR_SET_VMA,
                    PR_SET_VMA_ANON_NAME as u64,
                    1 + mapping_addr.ptr() as u64,
                    *PAGE_SIZE - 1,
                    name_addr.ptr() as u64,
                ),
                error!(EINVAL)
            );

            // Passing an unaligned length does work, however.
            assert_eq!(
                sys_prctl(
                    current_task,
                    PR_SET_VMA,
                    PR_SET_VMA_ANON_NAME as u64,
                    mapping_addr.ptr() as u64,
                    *PAGE_SIZE - 1,
                    name_addr.ptr() as u64,
                ),
                Ok(SUCCESS)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_prctl_get_set_dumpable() {
        spawn_kernel_and_run(async |current_task| {
            assert_eq!(sys_prctl(current_task, PR_GET_DUMPABLE, 0, 0, 0, 0), Ok(1.into()));

            sys_prctl(current_task, PR_SET_DUMPABLE, 0, 0, 0, 0).expect("failed to set dumpable");
            assert_eq!(sys_prctl(current_task, PR_GET_DUMPABLE, 0, 0, 0, 0), Ok(0.into()));

            sys_prctl(current_task, PR_SET_DUMPABLE, 1, 0, 0, 0).expect("failed to set dumpable");
            assert_eq!(sys_prctl(current_task, PR_GET_DUMPABLE, 0, 0, 0, 0), Ok(1.into()));

            // SUID_DUMP_ROOT not supported.
            assert_eq!(sys_prctl(current_task, PR_SET_DUMPABLE, 2, 0, 0, 0), error!(EINVAL));
            assert_eq!(sys_prctl(current_task, PR_GET_DUMPABLE, 0, 0, 0, 0), Ok(1.into()));
        })
        .await;
    }

    #[cfg(target_arch = "aarch64")]
    #[::fuchsia::test]
    async fn test_prctl_sve_vl() {
        use extended_pstate::ExtendedPstateState;
        use starnix_core::task::ArchExtendedPstateStorage;
        use starnix_uapi::{
            PR_SVE_GET_VL, PR_SVE_SET_VL, PR_SVE_SET_VL_ONEXEC, PR_SVE_VL_INHERIT, SVE_VL_MAX,
            SVE_VL_MIN,
        };

        fn vl_result(value: u32) -> Result<SyscallResult, Errno> {
            Ok((value as usize).into())
        }

        fn assert_sve_regs(current_task: &CurrentTask, p_regs: &[u16; 16], ffr: u16) {
            let ArchExtendedPstateStorage(state) = &current_task.thread_state.extended_pstate;
            assert_eq!(state.get_arm64_p_regs(), p_regs);
            assert_eq!(state.get_arm64_ffr(), ffr);
        }

        spawn_kernel_and_run(async |current_task| {
            // When SVE is not supported (`with_sve(false)`), both PR_SVE_GET_VL and PR_SVE_SET_VL
            // must fail with EINVAL.
            current_task.thread_state.extended_pstate =
                ArchExtendedPstateStorage(Box::new(ExtendedPstateState::with_sve(false)));
            assert_eq!(sys_prctl(current_task, PR_SVE_GET_VL, 0, 0, 0, 0), error!(EINVAL));
            assert_eq!(
                sys_prctl(current_task, PR_SVE_SET_VL, SVE_VL_MIN as u64, 0, 0, 0),
                error!(EINVAL)
            );

            // Enable SVE with initial predicate and FFR values.
            let pregs = [0x5a5au16; 16];
            let mut pstate = ExtendedPstateState::with_sve(true);
            pstate.set_arm64_sve_state(&pregs, 0x00ff);
            current_task.thread_state.extended_pstate = ArchExtendedPstateStorage(Box::new(pstate));

            // PR_SVE_GET_VL returns 16 (SVE_VL_MIN) without PR_SVE_VL_INHERIT. Like Linux, the
            // unused trailing arguments are ignored: `prctl` is variadic and callers leave them
            // uninitialized.
            assert_eq!(sys_prctl(current_task, PR_SVE_GET_VL, 0, 0, 0, 0), vl_result(SVE_VL_MIN));
            assert_eq!(sys_prctl(current_task, PR_SVE_GET_VL, 1, 2, 3, 4), vl_result(SVE_VL_MIN));

            // PR_SVE_SET_VL rejects unknown flags and out-of-range/unaligned VLs.
            assert_eq!(
                sys_prctl(current_task, PR_SVE_SET_VL, (SVE_VL_MIN | (1 << 20)) as u64, 0, 0, 0),
                error!(EINVAL)
            );
            assert_eq!(
                sys_prctl(current_task, PR_SVE_SET_VL, (SVE_VL_MIN as u64) | (1 << 32), 0, 0, 0),
                error!(EINVAL)
            );
            for bad_vl in [0u32, 8, 24, SVE_VL_MAX + 16] {
                assert_eq!(
                    sys_prctl(current_task, PR_SVE_SET_VL, bad_vl as u64, 0, 0, 0),
                    error!(EINVAL),
                    "bad_vl={} should fail",
                    bad_vl
                );
            }
            // Rejected requests leave the SVE registers and PR_SVE_VL_INHERIT untouched.
            assert_sve_regs(current_task, &pregs, 0x00ff);
            assert_eq!(sys_prctl(current_task, PR_SVE_GET_VL, 0, 0, 0, 0), vl_result(SVE_VL_MIN));

            // An immediate PR_SVE_SET_VL clamps the VL to 16, which is already the thread's
            // current vector length, so, as on Linux, P0-P15 and FFR are preserved. The unused
            // trailing arguments are ignored.
            assert_eq!(sys_prctl(current_task, PR_SVE_SET_VL, 64, 1, 2, 3), vl_result(SVE_VL_MIN));
            assert_sve_regs(current_task, &pregs, 0x00ff);

            // PR_SVE_VL_INHERIT is recorded, echoed back by PR_SVE_SET_VL, reported by
            // PR_SVE_GET_VL, and preserved across `reset` (execve).
            assert_eq!(
                sys_prctl(
                    current_task,
                    PR_SVE_SET_VL,
                    (SVE_VL_MAX | PR_SVE_VL_INHERIT) as u64,
                    0,
                    0,
                    0
                ),
                vl_result(SVE_VL_MIN | PR_SVE_VL_INHERIT)
            );
            assert_sve_regs(current_task, &pregs, 0x00ff);
            assert_eq!(
                sys_prctl(current_task, PR_SVE_GET_VL, 0, 0, 0, 0),
                vl_result(SVE_VL_MIN | PR_SVE_VL_INHERIT)
            );
            current_task.thread_state.extended_pstate.reset();
            assert_sve_regs(current_task, &[0u16; 16], 0);
            assert_eq!(
                sys_prctl(current_task, PR_SVE_GET_VL, 0, 0, 0, 0),
                vl_result(SVE_VL_MIN | PR_SVE_VL_INHERIT)
            );

            // PR_SVE_SET_VL_ONEXEC defers the (unchanged) vector length to the next execve, but
            // still updates PR_SVE_VL_INHERIT immediately, as on Linux.
            assert_eq!(
                sys_prctl(current_task, PR_SVE_SET_VL, (32 | PR_SVE_SET_VL_ONEXEC) as u64, 0, 0, 0),
                vl_result(SVE_VL_MIN)
            );
            assert_eq!(sys_prctl(current_task, PR_SVE_GET_VL, 0, 0, 0, 0), vl_result(SVE_VL_MIN));
            assert_eq!(
                sys_prctl(
                    current_task,
                    PR_SVE_SET_VL,
                    (32 | PR_SVE_SET_VL_ONEXEC | PR_SVE_VL_INHERIT) as u64,
                    0,
                    0,
                    0
                ),
                vl_result(SVE_VL_MIN | PR_SVE_VL_INHERIT)
            );
            assert_eq!(
                sys_prctl(current_task, PR_SVE_GET_VL, 0, 0, 0, 0),
                vl_result(SVE_VL_MIN | PR_SVE_VL_INHERIT)
            );

            // A PR_SVE_SET_VL without PR_SVE_VL_INHERIT clears the setting again.
            assert_eq!(
                sys_prctl(current_task, PR_SVE_SET_VL, SVE_VL_MIN as u64, 0, 0, 0),
                vl_result(SVE_VL_MIN)
            );
            assert_eq!(sys_prctl(current_task, PR_SVE_GET_VL, 0, 0, 0, 0), vl_result(SVE_VL_MIN));
        })
        .await;
    }

    /// The live register state used by the `PR_SVE_*` tests below.
    #[cfg(target_arch = "aarch64")]
    struct SveTestRegs {
        qregs: [u128; 32],
        fpsr: u32,
        fpcr: u32,
        pregs: [u16; 16],
        ffr: u16,
    }

    #[cfg(target_arch = "aarch64")]
    impl SveTestRegs {
        fn sample() -> Self {
            let mut qregs = [0u128; 32];
            for (i, q) in qregs.iter_mut().enumerate() {
                *q = (i as u128 + 1) * 0x0102030405060708_u128;
            }
            let mut pregs = [0u16; 16];
            for (i, p) in pregs.iter_mut().enumerate() {
                *p = 0x5a00 | (i as u16 + 1);
            }
            Self { qregs, fpsr: 0x10, fpcr: 0x20, pregs, ffr: 0x00ff }
        }

        fn install(&self, current_task: &mut CurrentTask, has_sve: bool) {
            use extended_pstate::ExtendedPstateState;
            use starnix_core::task::ArchExtendedPstateStorage;
            let mut pstate = ExtendedPstateState::with_sve(has_sve);
            pstate.set_arm64_state(&self.qregs, self.fpsr, self.fpcr);
            pstate.set_arm64_sve_state(&self.pregs, self.ffr);
            current_task.thread_state.extended_pstate = ArchExtendedPstateStorage(Box::new(pstate));
        }

        fn assert_live(&self, current_task: &CurrentTask, context: &str) {
            use starnix_core::task::ArchExtendedPstateStorage;
            let ArchExtendedPstateStorage(state) = &current_task.thread_state.extended_pstate;
            assert_eq!(state.get_arm64_qregs(), &self.qregs, "{context}");
            assert_eq!(state.get_arm64_fpsr(), self.fpsr, "{context}");
            assert_eq!(state.get_arm64_fpcr(), self.fpcr, "{context}");
            assert_eq!(state.get_arm64_p_regs(), &self.pregs, "{context}");
            assert_eq!(state.get_arm64_ffr(), self.ffr, "{context}");
        }
    }

    #[cfg(target_arch = "aarch64")]
    fn sve_vl_result(value: u32) -> Result<SyscallResult, Errno> {
        Ok((value as usize).into())
    }

    #[cfg(target_arch = "aarch64")]
    #[::fuchsia::test]
    async fn test_prctl_sve_vl_ignores_trailing_args_and_preserves_registers() {
        use starnix_uapi::{
            PR_SVE_GET_VL, PR_SVE_SET_VL, PR_SVE_SET_VL_ONEXEC, PR_SVE_VL_INHERIT, SVE_VL_MAX,
            SVE_VL_MIN,
        };
        const INHERIT: u32 = PR_SVE_VL_INHERIT;
        const ONEXEC: u32 = PR_SVE_SET_VL_ONEXEC;

        spawn_kernel_and_run(async |current_task| {
            let regs = SveTestRegs::sample();
            regs.install(current_task, true);

            // `prctl` is variadic, so Linux's `PR_SVE_GET_VL` ignores `arg2`..`arg5` (and
            // `PR_SVE_SET_VL` ignores `arg3`..`arg5`) entirely: any garbage left in the unused
            // argument registers by the caller must not make the call fail.
            let junk_args: [[u64; 4]; 5] = [
                [0, 0, 0, 0],
                [u64::MAX, u64::MAX, u64::MAX, u64::MAX],
                [1 << 63, 0, 0, 0],
                [0, 0, 0, u64::MAX],
                [0xdead_beef, 0xcafe_babe, 0xfeed_face, 0xbaad_f00d],
            ];
            for [arg2, arg3, arg4, arg5] in junk_args {
                assert_eq!(
                    sys_prctl(current_task, PR_SVE_GET_VL, arg2, arg3, arg4, arg5),
                    sve_vl_result(SVE_VL_MIN),
                    "PR_SVE_GET_VL({arg2:#x}, {arg3:#x}, {arg4:#x}, {arg5:#x})"
                );
            }
            regs.assert_live(current_task, "after PR_SVE_GET_VL");

            // Every valid `PR_SVE_SET_VL` request clamps to the thread's current (and only)
            // 128-bit vector length. As on Linux, setting the current vector length, whether
            // immediately or deferred with `PR_SVE_SET_VL_ONEXEC`, never touches the live
            // Q0-Q31/FPSR/FPCR/P0-P15/FFR state, while `PR_SVE_VL_INHERIT` is always updated
            // immediately and reported by both the call itself and `PR_SVE_GET_VL`.
            let set_vl_cases: [(u32, [u64; 3], u32); 9] = [
                (SVE_VL_MIN, [0, 0, 0], SVE_VL_MIN),
                (SVE_VL_MIN, [u64::MAX, u64::MAX, u64::MAX], SVE_VL_MIN),
                (SVE_VL_MAX | INHERIT, [u64::MAX, 1, 0], SVE_VL_MIN | INHERIT),
                (32 | ONEXEC, [u64::MAX, u64::MAX, u64::MAX], SVE_VL_MIN),
                (
                    SVE_VL_MIN | ONEXEC | INHERIT,
                    [u64::MAX, u64::MAX, u64::MAX],
                    SVE_VL_MIN | INHERIT,
                ),
                (4096 | ONEXEC | INHERIT, [7, 8, 9], SVE_VL_MIN | INHERIT),
                (SVE_VL_MIN | ONEXEC, [0, 0, 0], SVE_VL_MIN),
                (256 | INHERIT, [0, 0, 1 << 63], SVE_VL_MIN | INHERIT),
                (SVE_VL_MIN, [1, 2, 3], SVE_VL_MIN),
            ];
            for (arg2, [arg3, arg4, arg5], expected) in set_vl_cases {
                let context = format!("PR_SVE_SET_VL({arg2:#x}, {arg3:#x}, {arg4:#x}, {arg5:#x})");
                assert_eq!(
                    sys_prctl(current_task, PR_SVE_SET_VL, arg2 as u64, arg3, arg4, arg5),
                    sve_vl_result(expected),
                    "{context}"
                );
                regs.assert_live(current_task, &context);
                assert_eq!(
                    current_task.thread_state.extended_pstate.sve_vl_inherit(),
                    (arg2 & INHERIT) != 0,
                    "{context}"
                );
                for [garg2, garg3, garg4, garg5] in junk_args {
                    assert_eq!(
                        sys_prctl(current_task, PR_SVE_GET_VL, garg2, garg3, garg4, garg5),
                        sve_vl_result(expected),
                        "{context}"
                    );
                }
            }

            // Invalid `arg2` values fail with EINVAL regardless of the trailing arguments, and
            // leave both the registers and the `PR_SVE_VL_INHERIT` setting untouched.
            assert_eq!(
                sys_prctl(current_task, PR_SVE_SET_VL, (SVE_VL_MIN | INHERIT) as u64, 0, 0, 0),
                sve_vl_result(SVE_VL_MIN | INHERIT)
            );
            let invalid_arg2: [u64; 7] = [
                u64::MAX,
                (SVE_VL_MIN as u64) | (1 << 32),
                0,
                8,
                (SVE_VL_MAX + 16) as u64,
                (SVE_VL_MIN | ONEXEC | INHERIT | (1 << 16)) as u64,
                (SVE_VL_MIN | (1 << 31)) as u64,
            ];
            for arg2 in invalid_arg2 {
                for [_, arg3, arg4, arg5] in junk_args {
                    let context =
                        format!("PR_SVE_SET_VL({arg2:#x}, {arg3:#x}, {arg4:#x}, {arg5:#x})");
                    assert_eq!(
                        sys_prctl(current_task, PR_SVE_SET_VL, arg2, arg3, arg4, arg5),
                        error!(EINVAL),
                        "{context}"
                    );
                    regs.assert_live(current_task, &context);
                    assert!(
                        current_task.thread_state.extended_pstate.sve_vl_inherit(),
                        "{context}"
                    );
                }
            }
            assert_eq!(
                sys_prctl(current_task, PR_SVE_GET_VL, u64::MAX, u64::MAX, u64::MAX, u64::MAX),
                sve_vl_result(SVE_VL_MIN | INHERIT)
            );
        })
        .await;
    }

    #[cfg(target_arch = "aarch64")]
    #[::fuchsia::test]
    async fn test_prctl_sve_vl_inherited_by_clone() {
        use extended_pstate::ExtendedPstateState;
        use starnix_core::task::ArchExtendedPstateStorage;
        use starnix_uapi::{PR_SVE_GET_VL, PR_SVE_SET_VL, PR_SVE_VL_INHERIT, SVE_VL_MIN};

        spawn_kernel_and_run(async |current_task| {
            let regs = SveTestRegs::sample();
            regs.install(current_task, true);
            assert_eq!(
                sys_prctl(
                    current_task,
                    PR_SVE_SET_VL,
                    (SVE_VL_MIN | PR_SVE_VL_INHERIT) as u64,
                    0,
                    0,
                    0
                ),
                sve_vl_result(SVE_VL_MIN | PR_SVE_VL_INHERIT)
            );

            // fork/clone copies the parent's thread state (`ThreadState::snapshot`): the child
            // inherits `has_sve`, the `PR_SVE_VL_INHERIT` setting, and the live Q0-Q31/FPSR/FPCR
            // and P0-P15/FFR registers, as on Linux.
            let mut child = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert!(child.thread_state.extended_pstate.has_sve());
            assert!(child.thread_state.extended_pstate.sve_vl_inherit());
            regs.assert_live(&child, "child after clone");
            assert_eq!(
                sys_prctl(&mut child, PR_SVE_GET_VL, 0, 0, 0, 0),
                sve_vl_result(SVE_VL_MIN | PR_SVE_VL_INHERIT)
            );
            let (ArchExtendedPstateStorage(parent_state), ArchExtendedPstateStorage(child_state)) =
                (&current_task.thread_state.extended_pstate, &child.thread_state.extended_pstate);
            assert!(!std::ptr::eq(parent_state.as_ref(), child_state.as_ref()));

            // The child's `PR_SVE_SET_VL` does not affect the parent, and the parent's `execve`
            // (`reset`) does not affect the child.
            assert_eq!(
                sys_prctl(&mut child, PR_SVE_SET_VL, SVE_VL_MIN as u64, 0, 0, 0),
                sve_vl_result(SVE_VL_MIN)
            );
            assert_eq!(sys_prctl(&mut child, PR_SVE_GET_VL, 0, 0, 0, 0), sve_vl_result(SVE_VL_MIN));
            assert_eq!(
                sys_prctl(current_task, PR_SVE_GET_VL, 0, 0, 0, 0),
                sve_vl_result(SVE_VL_MIN | PR_SVE_VL_INHERIT)
            );
            regs.assert_live(current_task, "parent after child's PR_SVE_SET_VL");
            current_task.thread_state.extended_pstate.reset();
            regs.assert_live(&child, "child after parent's reset");
            assert_eq!(
                sys_prctl(current_task, PR_SVE_GET_VL, 0, 0, 0, 0),
                sve_vl_result(SVE_VL_MIN | PR_SVE_VL_INHERIT)
            );

            // A child cloned after `PR_SVE_SET_VL` without `PR_SVE_VL_INHERIT` does not inherit
            // the setting either.
            assert_eq!(
                sys_prctl(current_task, PR_SVE_SET_VL, SVE_VL_MIN as u64, 0, 0, 0),
                sve_vl_result(SVE_VL_MIN)
            );
            let mut child2 = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert!(child2.thread_state.extended_pstate.has_sve());
            assert!(!child2.thread_state.extended_pstate.sve_vl_inherit());
            assert_eq!(
                sys_prctl(&mut child2, PR_SVE_GET_VL, 0, 0, 0, 0),
                sve_vl_result(SVE_VL_MIN)
            );

            // A parent without SVE support forks a child without SVE support.
            current_task.thread_state.extended_pstate =
                ArchExtendedPstateStorage(Box::new(ExtendedPstateState::with_sve(false)));
            let mut child3 = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert!(!child3.thread_state.extended_pstate.has_sve());
            assert_eq!(sys_prctl(&mut child3, PR_SVE_GET_VL, 0, 0, 0, 0), error!(EINVAL));
            assert_eq!(
                sys_prctl(&mut child3, PR_SVE_SET_VL, SVE_VL_MIN as u64, 0, 0, 0),
                error!(EINVAL)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sys_getsid() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            assert_eq!(
                current_task.get_tid(),
                sys_getsid(&current_task, 0).expect("failed to get sid")
            );

            let second_task = starnix_core::execution::create_init_child_process(
                &kernel.weak_self.upgrade().unwrap(),
                TaskCommand::new(b"second task"),
                Credentials::with_ids(0, 0),
                None,
            )
            .expect("failed to create second task");
            let second_current = AutoReleasableTask::from(second_task);

            assert_eq!(
                second_current.get_tid(),
                sys_getsid(&current_task, second_current.get_tid()).expect("failed to get sid")
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sys_setpgid() {
        spawn_kernel_and_run(async |current_task| {
            let child_task = current_task.clone_task_for_test(0, Some(SIGCHLD));
            assert_eq!(sys_setpgid(&current_task, child_task.pid.id, -1), error!(EINVAL));
            assert_eq!(sys_setpgid(&current_task, child_task.pid.id, 255), error!(EPERM));
            assert_eq!(sys_setpgid(&current_task, child_task.pid.id, 0), Ok(()));
            assert_eq!(child_task.thread_group().pgid(), child_task.tid);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_task_name() {
        spawn_kernel_and_run(async |current_task| {
            let mapped_address = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let name = "my-task-name\0";
            current_task
                .write_memory(mapped_address, name.as_bytes())
                .expect("failed to write name");

            let result =
                sys_prctl(current_task, PR_SET_NAME, mapped_address.ptr() as u64, 0, 0, 0).unwrap();
            assert_eq!(SUCCESS, result);

            let mapped_address = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let result =
                sys_prctl(current_task, PR_GET_NAME, mapped_address.ptr() as u64, 0, 0, 0).unwrap();
            assert_eq!(SUCCESS, result);

            let name_length = name.len();

            let out_name = current_task.read_memory_to_vec(mapped_address, name_length).unwrap();
            assert_eq!(name.as_bytes(), &out_name);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_ptracer() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel().clone();
            let mut tracee = create_task(&kernel, "tracee");
            let mut tracer = create_task(&kernel, "tracer");

            let mut creds = tracer.real_creds().clone();
            creds.cap_effective &= !CAP_SYS_PTRACE;
            tracer.set_creds(creds);

            kernel.ptrace_scope.store(security::yama::SCOPE_RESTRICTED, Ordering::Relaxed);
            assert_eq!(sys_prctl(&mut tracee, PR_SET_PTRACER, 0xFFF, 0, 0, 0), error!(EINVAL));

            assert_eq!(
                ptrace_attach(
                    &mut tracer,
                    &tracee.as_ref().task.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                error!(EPERM)
            );

            assert!(
                sys_prctl(
                    &mut tracee,
                    PR_SET_PTRACER,
                    tracer.thread_group().leader.id as u64,
                    0,
                    0,
                    0
                )
                .is_ok()
            );

            let mut not_tracer = create_task(&kernel, "not-tracer");
            not_tracer.set_creds(tracer.real_creds().clone());
            assert_eq!(
                ptrace_attach(
                    &mut not_tracer,
                    &tracee.as_ref().task.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                error!(EPERM)
            );

            assert!(
                ptrace_attach(
                    &mut tracer,
                    &tracee.as_ref().task.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                )
                .is_ok()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_ptracer_any() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel().clone();
            let mut tracee = create_task(&kernel, "tracee");
            let mut tracer = create_task(&kernel, "tracer");

            let mut creds = tracer.real_creds().clone();
            creds.cap_effective &= !CAP_SYS_PTRACE;
            tracer.set_creds(creds);

            kernel.ptrace_scope.store(security::yama::SCOPE_RESTRICTED, Ordering::Relaxed);
            assert_eq!(sys_prctl(&mut tracee, PR_SET_PTRACER, 0xFFF, 0, 0, 0), error!(EINVAL));

            assert_eq!(
                ptrace_attach(
                    &mut tracer,
                    &tracee.as_ref().task.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                ),
                error!(EPERM)
            );

            assert!(sys_prctl(&mut tracee, PR_SET_PTRACER, PR_SET_PTRACER_ANY, 0, 0, 0).is_ok());

            assert!(
                ptrace_attach(
                    &mut tracer,
                    &tracee.as_ref().task.tid,
                    PtraceAttachType::Attach,
                    UserAddress::NULL,
                )
                .is_ok()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_setuid() {
        spawn_kernel_and_run(async |current_task| {
            // Test for root.
            current_task.set_creds(Credentials::with_ids(0, 0));
            sys_setuid(&current_task, 42).expect("setuid");
            let mut creds = Credentials::clone(&current_task.current_creds());
            assert_eq!(creds.euid, 42);
            assert_eq!(creds.uid, 42);
            assert_eq!(creds.saved_uid, 42);

            // Remove the CAP_SETUID capability to avoid overwriting permission checks.
            creds.cap_effective.remove(CAP_SETUID);
            current_task.set_creds(creds);

            // Test for non root, which task now is.
            assert_eq!(sys_setuid(&current_task, 0), error!(EPERM));
            assert_eq!(sys_setuid(&current_task, 43), error!(EPERM));

            sys_setuid(&current_task, 42).expect("setuid");
            assert_eq!(current_task.current_creds().euid, 42);
            assert_eq!(current_task.current_creds().uid, 42);
            assert_eq!(current_task.current_creds().saved_uid, 42);

            // Change uid and saved_uid, and check that one can set the euid to these.
            let mut creds = Credentials::clone(&current_task.current_creds());
            creds.uid = 41;
            creds.euid = 42;
            creds.saved_uid = 43;
            current_task.set_creds(creds);

            sys_setuid(&current_task, 41).expect("setuid");
            assert_eq!(current_task.current_creds().euid, 41);
            assert_eq!(current_task.current_creds().uid, 41);
            assert_eq!(current_task.current_creds().saved_uid, 43);

            let mut creds = Credentials::clone(&current_task.current_creds());
            creds.uid = 41;
            creds.euid = 42;
            creds.saved_uid = 43;
            current_task.set_creds(creds);

            sys_setuid(&current_task, 43).expect("setuid");
            assert_eq!(current_task.current_creds().euid, 43);
            assert_eq!(current_task.current_creds().uid, 41);
            assert_eq!(current_task.current_creds().saved_uid, 43);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_setxid_resets_fsuid_and_fsgid() {
        spawn_kernel_and_run(async |current_task| {
            // 1. setresuid(-1, -1, 1000) after setfsuid(0) resets fsuid and drops capabilities.
            current_task.set_creds(Credentials::with_ids(0, 0));
            sys_setresuid(&current_task, 1000, 1000, 0).expect("setresuid");
            assert_eq!(current_task.current_creds().fsuid, 1000);
            assert!(!current_task.current_creds().cap_effective.contains(CAP_DAC_OVERRIDE));

            assert_eq!(sys_setfsuid(&current_task, 0).expect("setfsuid"), 1000);
            assert_eq!(current_task.current_creds().fsuid, 0);
            assert!(current_task.current_creds().cap_effective.contains(CAP_DAC_OVERRIDE));

            sys_setresuid(&current_task, u32::MAX, u32::MAX, 1000).expect("setresuid");
            assert_eq!(current_task.current_creds().uid, 1000);
            assert_eq!(current_task.current_creds().euid, 1000);
            assert_eq!(current_task.current_creds().saved_uid, 1000);
            assert_eq!(current_task.current_creds().fsuid, 1000);
            assert!(!current_task.current_creds().cap_effective.contains(CAP_DAC_OVERRIDE));
            assert!(!current_task.current_creds().cap_permitted.contains(CAP_DAC_OVERRIDE));

            // 2. With KEEP_CAPS and euid already nonzero, dropping saved_uid resets fsuid while
            // capability emulation across UID transitions preserves both permitted and effective
            // capabilities.
            let mut root_creds = Credentials::with_ids(0, 0);
            root_creds.securebits.insert(SecureBits::KEEP_CAPS);
            current_task.set_creds(root_creds);
            sys_setresuid(&current_task, 1000, 1000, 0).expect("setresuid");
            assert_eq!(sys_setfsuid(&current_task, 0).expect("setfsuid"), 1000);
            assert!(current_task.current_creds().cap_effective.contains(CAP_DAC_OVERRIDE));

            sys_setresuid(&current_task, u32::MAX, u32::MAX, 1000).expect("setresuid");
            assert_eq!(current_task.current_creds().fsuid, 1000);
            assert!(current_task.current_creds().cap_permitted.contains(CAP_DAC_OVERRIDE));
            assert!(current_task.current_creds().cap_effective.contains(CAP_DAC_OVERRIDE));

            // 3. setreuid(1000, -1) and setreuid(-1, -1) unconditionally sync fsuid to euid,
            // without re-raising filesystem-ID capabilities when euid stays 0.
            current_task.set_creds(Credentials::with_ids(0, 0));
            sys_setresuid(&current_task, 1000, 1000, 0).expect("setresuid");
            assert_eq!(sys_setfsuid(&current_task, 0).expect("setfsuid"), 1000);
            sys_setreuid(&current_task, 1000, u32::MAX).expect("setreuid");
            assert_eq!(current_task.current_creds().saved_uid, 1000);
            assert_eq!(current_task.current_creds().fsuid, 1000);
            assert!(!current_task.current_creds().cap_effective.contains(CAP_DAC_OVERRIDE));

            current_task.set_creds(Credentials::with_ids(0, 0));
            assert_eq!(sys_setfsuid(&current_task, 1000).expect("setfsuid"), 0);
            assert_eq!(current_task.current_creds().fsuid, 1000);
            assert!(!current_task.current_creds().cap_effective.contains(CAP_DAC_OVERRIDE));
            sys_setreuid(&current_task, u32::MAX, u32::MAX).expect("setreuid");
            assert_eq!(current_task.current_creds().fsuid, 0);
            assert!(!current_task.current_creds().cap_effective.contains(CAP_DAC_OVERRIDE));

            // 4. setresuid no-op keeps fsuid, while explicit euid != fsuid (and setuid(0))
            // resets fsuid without re-raising filesystem capabilities when euid stays 0.
            current_task.set_creds(Credentials::with_ids(0, 0));
            assert_eq!(sys_setfsuid(&current_task, 1000).expect("setfsuid"), 0);
            sys_setresuid(&current_task, u32::MAX, u32::MAX, u32::MAX).expect("setresuid");
            assert_eq!(current_task.current_creds().fsuid, 1000);
            sys_setresuid(&current_task, u32::MAX, 0, u32::MAX).expect("setresuid");
            assert_eq!(current_task.current_creds().fsuid, 0);
            assert!(!current_task.current_creds().cap_effective.contains(CAP_DAC_OVERRIDE));

            current_task.set_creds(Credentials::with_ids(0, 0));
            assert_eq!(sys_setfsuid(&current_task, 1000).expect("setfsuid"), 0);
            sys_setuid(&current_task, 0).expect("setuid");
            assert_eq!(current_task.current_creds().fsuid, 0);
            assert!(!current_task.current_creds().cap_effective.contains(CAP_DAC_OVERRIDE));

            // 5. setresgid and setregid reset fsgid (and setresgid no-op preserves fsgid).
            current_task.set_creds(Credentials::with_ids(0, 0));
            sys_setresgid(&current_task, 1000, 1000, 0).expect("setresgid");
            sys_setresuid(&current_task, 1000, 1000, 1000).expect("setresuid");
            assert_eq!(sys_setfsgid(&current_task, 0).expect("setfsgid"), 1000);
            assert_eq!(current_task.current_creds().fsgid, 0);
            sys_setresgid(&current_task, u32::MAX, u32::MAX, 1000).expect("setresgid");
            assert_eq!(current_task.current_creds().saved_gid, 1000);
            assert_eq!(current_task.current_creds().fsgid, 1000);

            current_task.set_creds(Credentials::with_ids(0, 0));
            sys_setresgid(&current_task, 1000, 1000, 0).expect("setresgid");
            sys_setresuid(&current_task, 1000, 1000, 1000).expect("setresuid");
            assert_eq!(sys_setfsgid(&current_task, 0).expect("setfsgid"), 1000);
            sys_setregid(&current_task, 1000, u32::MAX).expect("setregid");
            assert_eq!(current_task.current_creds().saved_gid, 1000);
            assert_eq!(current_task.current_creds().fsgid, 1000);

            current_task.set_creds(Credentials::with_ids(0, 0));
            assert_eq!(sys_setfsgid(&current_task, 1000).expect("setfsgid"), 0);
            sys_setresgid(&current_task, u32::MAX, u32::MAX, u32::MAX).expect("setresgid");
            assert_eq!(current_task.current_creds().fsgid, 1000);
            sys_setresgid(&current_task, u32::MAX, 0, u32::MAX).expect("setresgid");
            assert_eq!(current_task.current_creds().fsgid, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_prlimit64_stack() {
        spawn_kernel_and_run(async |current_task| {
            let mapped_address = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let old_limit_ref = UserRef::<uapi::rlimit>::new(mapped_address);
            let new_limit_ref = UserRef::<uapi::rlimit>::new(
                (mapped_address + std::mem::size_of::<uapi::rlimit>()).unwrap(),
            );

            sys_prlimit64(current_task, 0, uapi::RLIMIT_STACK, UserRef::default(), old_limit_ref)
                .expect("prlimit64 get RLIMIT_STACK");
            let initial_limit: uapi::rlimit =
                current_task.read_object(old_limit_ref).expect("read initial limit");
            assert_eq!(
                (initial_limit.rlim_cur, initial_limit.rlim_max),
                (uapi::_STK_LIM as u64, uapi::RLIM_INFINITY as u64)
            );

            let updated_limit =
                uapi::rlimit { rlim_cur: 4 * 1024 * 1024, rlim_max: 16 * 1024 * 1024 };
            current_task.write_object(new_limit_ref, &updated_limit).expect("write new limit");
            sys_prlimit64(current_task, 0, uapi::RLIMIT_STACK, new_limit_ref, old_limit_ref)
                .expect("prlimit64 set RLIMIT_STACK");
            let prev_limit: uapi::rlimit =
                current_task.read_object(old_limit_ref).expect("read previous limit");
            assert_eq!(
                (prev_limit.rlim_cur, prev_limit.rlim_max),
                (initial_limit.rlim_cur, initial_limit.rlim_max)
            );
            let current_limit = current_task.thread_group().limits.lock().get(Resource::STACK);
            assert_eq!(
                (current_limit.rlim_cur, current_limit.rlim_max),
                (updated_limit.rlim_cur, updated_limit.rlim_max)
            );

            // Setting rlim_cur > rlim_max must fail with EINVAL without changing the limit.
            let invalid_limit =
                uapi::rlimit { rlim_cur: 32 * 1024 * 1024, rlim_max: 16 * 1024 * 1024 };
            current_task.write_object(new_limit_ref, &invalid_limit).expect("write invalid limit");
            assert_eq!(
                sys_prlimit64(
                    current_task,
                    0,
                    uapi::RLIMIT_STACK,
                    new_limit_ref,
                    UserRef::default()
                ),
                error!(EINVAL)
            );
            let current_limit = current_task.thread_group().limits.lock().get(Resource::STACK);
            assert_eq!(
                (current_limit.rlim_cur, current_limit.rlim_max),
                (updated_limit.rlim_cur, updated_limit.rlim_max)
            );

            // Setting rlim_cur = 0 and invoking execve with a non-empty argv must not fail with
            // E2BIG, because sys_execveat floors argv_env_limit at 32 * PAGE_SIZE.
            let zero_soft_limit = uapi::rlimit { rlim_cur: 0, rlim_max: 16 * 1024 * 1024 };
            current_task
                .write_object(new_limit_ref, &zero_soft_limit)
                .expect("write zero soft limit");
            sys_prlimit64(current_task, 0, uapi::RLIMIT_STACK, new_limit_ref, UserRef::default())
                .expect("prlimit64 set zero RLIMIT_STACK");
            assert_eq!(current_task.thread_group().get_rlimit(Resource::STACK), 0);

            let arg_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(arg_addr, b"test-arg\0").expect("write test arg");
            let empty_path_addr = (arg_addr + 16usize).unwrap();
            current_task.write_memory(empty_path_addr, b"\0").expect("write empty path");
            let argv_addr =
                UserCStringPtr::new(map_memory(&current_task, UserAddress::default(), *PAGE_SIZE));
            current_task
                .write_object(argv_addr, &UserCString::new(arg_addr))
                .expect("write argv[0]");
            current_task
                .write_object(argv_addr.next().unwrap(), &UserCString::default())
                .expect("write argv[1]");
            assert_eq!(
                sys_execve(
                    current_task,
                    UserCString::new(empty_path_addr),
                    argv_addr,
                    UserCStringPtr::default(),
                ),
                error!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_c_string_vector() {
        spawn_kernel_and_run(async |current_task| {
            let arg_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let arg = b"test-arg\0";
            current_task.write_memory(arg_addr, arg).expect("failed to write test arg");
            let arg_usercstr = UserCString::new(arg_addr);
            let null_usercstr = UserCString::default();

            let argv_addr =
                UserCStringPtr::new(map_memory(&current_task, UserAddress::default(), *PAGE_SIZE));
            current_task
                .write_object(argv_addr, &arg_usercstr)
                .expect("failed to write UserCString");
            current_task
                .write_object(argv_addr.next().unwrap(), &null_usercstr)
                .expect("failed to write UserCString");

            // The arguments size limit should include the null terminator as well as the pointers.
            let ptr_size = std::mem::size_of::<*const u8>();
            let expected_ptr_cost = 2 * ptr_size;
            let mut limit = arg.len() + expected_ptr_cost;
            assert!(read_c_string_vector(&current_task, argv_addr, 100, &mut limit).is_ok());
            assert_eq!(limit, 0);

            // 1 byte short of the first string's null terminator (before the trailing null pointer).
            let mut limit = ptr_size + arg.len() - 1;
            assert_eq!(
                read_c_string_vector(&current_task, argv_addr, 100, &mut limit),
                error!(E2BIG)
            );

            // 1 byte short of the trailing null pointer.
            let mut limit = expected_ptr_cost + arg.len() - 1;
            assert_eq!(
                read_c_string_vector(&current_task, argv_addr, 100, &mut limit),
                error!(E2BIG)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_read_exec_argv_empty_injection() {
        spawn_kernel_and_run(async |current_task| {
            let ptr_size = std::mem::size_of::<*const u8>();
            let injected_budget = 2 * ptr_size + 1;

            let empty_str_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_memory(empty_str_addr, b"\0").expect("write empty string");
            let non_empty_str_addr = (empty_str_addr + 16usize).unwrap();
            current_task.write_memory(non_empty_str_addr, b"arg0\0").expect("write arg0");

            let empty_argv_addr =
                UserCStringPtr::new(map_memory(&current_task, UserAddress::default(), *PAGE_SIZE));
            current_task
                .write_object(empty_argv_addr, &UserCString::default())
                .expect("write {NULL}");

            let empty_str_argv_addr =
                UserCStringPtr::new(map_memory(&current_task, UserAddress::default(), *PAGE_SIZE));
            current_task
                .write_object(empty_str_argv_addr, &UserCString::new(empty_str_addr))
                .expect("write {\"\", NULL}[0]");
            current_task
                .write_object(empty_str_argv_addr.next().unwrap(), &UserCString::default())
                .expect("write {\"\", NULL}[1]");

            let non_empty_argv_addr =
                UserCStringPtr::new(map_memory(&current_task, UserAddress::default(), *PAGE_SIZE));
            current_task
                .write_object(non_empty_argv_addr, &UserCString::new(non_empty_str_addr))
                .expect("write {\"arg0\", NULL}[0]");
            current_task
                .write_object(non_empty_argv_addr.next().unwrap(), &UserCString::default())
                .expect("write {\"arg0\", NULL}[1]");

            // `NULL`, `{NULL}`, and `{"", NULL}` all yield `[""]` and consume `2 * ptr_size + 1`.
            for user_argv in [UserCStringPtr::default(), empty_argv_addr, empty_str_argv_addr] {
                let mut limit = injected_budget;
                assert_eq!(
                    read_exec_argv(&current_task, user_argv, 100, &mut limit),
                    Ok(vec![CString::default()])
                );
                assert_eq!(limit, 0);

                let mut short_limit = injected_budget - 1;
                assert_eq!(
                    read_exec_argv(&current_task, user_argv, 100, &mut short_limit),
                    error!(E2BIG)
                );

                let mut tiny_limit = ptr_size - 1;
                assert_eq!(
                    read_exec_argv(&current_task, user_argv, 100, &mut tiny_limit),
                    error!(E2BIG)
                );
            }

            // Non-empty `argv` is preserved without injecting an extra string.
            let mut limit = 2 * ptr_size + b"arg0\0".len();
            assert_eq!(
                read_exec_argv(&current_task, non_empty_argv_addr, 100, &mut limit),
                Ok(vec![CString::new("arg0").unwrap()])
            );
            assert_eq!(limit, 0);

            // An unmapped non-null `user_argv` still fails with EFAULT.
            let mut limit = 1024;
            assert_eq!(
                read_exec_argv(
                    &current_task,
                    UserCStringPtr::new(UserAddress::from(*PAGE_SIZE)),
                    100,
                    &mut limit,
                ),
                error!(EFAULT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_execve_empty_argv_limit_accounting() {
        spawn_kernel_and_run(async |current_task| {
            // Set `RLIMIT_STACK` to 0 so `sys_execveat` uses the exact 32-page floor as
            // `argv_env_limit`.
            let limit_ref =
                UserRef::new(map_memory(&current_task, UserAddress::default(), *PAGE_SIZE));
            let zero_soft_limit = uapi::rlimit { rlim_cur: 0, rlim_max: 16 * 1024 * 1024 };
            current_task.write_object(limit_ref, &zero_soft_limit).expect("write rlimit");
            sys_prlimit64(current_task, 0, uapi::RLIMIT_STACK, limit_ref, UserRef::default())
                .expect("prlimit64 RLIMIT_STACK");

            let page_size = *PAGE_SIZE as usize;
            let total_budget = 32 * page_size;
            let ptr_size = std::mem::size_of::<*const u8>();
            let empty_argv_cost = 2 * ptr_size + 1;

            // Construct two environment strings (each well under the 32-page per-element limit)
            // whose total pointer + string cost fills the exact remaining budget after an empty
            // `argv` (`NULL`, `{NULL}`, or `{"", NULL}`), plus a 1-byte-longer variant.
            let env_strings_budget = total_budget - empty_argv_cost - 3 * ptr_size;
            let env0_len = env_strings_budget / 2;
            let env1_len = env_strings_budget - env0_len;
            assert!(env0_len < total_budget && env1_len + 1 < total_budget);

            let mut env0 = vec![b'a'; env0_len];
            *env0.last_mut().unwrap() = 0;
            let mut env1_exact = vec![b'b'; env1_len];
            *env1_exact.last_mut().unwrap() = 0;
            let mut env1_over = vec![b'c'; env1_len + 1];
            *env1_over.last_mut().unwrap() = 0;

            let env_mem_len = ((env0.len() + env1_exact.len() + env1_over.len() + page_size - 1)
                / page_size)
                * page_size;
            let env_mem = map_memory(&current_task, UserAddress::default(), env_mem_len as u64);
            let env0_addr = env_mem;
            let env1_exact_addr = (env0_addr + env0.len()).unwrap();
            let env1_over_addr = (env1_exact_addr + env1_exact.len()).unwrap();
            current_task.write_memory(env0_addr, &env0).expect("write env0");
            current_task.write_memory(env1_exact_addr, &env1_exact).expect("write env1_exact");
            current_task.write_memory(env1_over_addr, &env1_over).expect("write env1_over");

            let scratch = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let empty_path_addr = scratch;
            current_task.write_memory(empty_path_addr, b"\0").expect("write empty path");
            let empty_str_addr = (scratch + 16usize).unwrap();
            current_task.write_memory(empty_str_addr, b"\0").expect("write empty string");

            let argv_empty_array = UserCStringPtr::new((scratch + 32usize).unwrap());
            current_task
                .write_object(argv_empty_array, &UserCString::default())
                .expect("write {NULL}");

            let argv_empty_str_array = UserCStringPtr::new((scratch + 64usize).unwrap());
            current_task
                .write_object(argv_empty_str_array, &UserCString::new(empty_str_addr))
                .expect("write {\"\", NULL}[0]");
            current_task
                .write_object(argv_empty_str_array.next().unwrap(), &UserCString::default())
                .expect("write {\"\", NULL}[1]");

            let env_exact_ptr = UserCStringPtr::new((scratch + 128usize).unwrap());
            current_task
                .write_object(env_exact_ptr, &UserCString::new(env0_addr))
                .expect("write env_exact[0]");
            current_task
                .write_object(env_exact_ptr.next().unwrap(), &UserCString::new(env1_exact_addr))
                .expect("write env_exact[1]");
            current_task
                .write_object(
                    env_exact_ptr.next().unwrap().next().unwrap(),
                    &UserCString::default(),
                )
                .expect("write env_exact[2]");

            let env_over_ptr = UserCStringPtr::new((scratch + 192usize).unwrap());
            current_task
                .write_object(env_over_ptr, &UserCString::new(env0_addr))
                .expect("write env_over[0]");
            current_task
                .write_object(env_over_ptr.next().unwrap(), &UserCString::new(env1_over_addr))
                .expect("write env_over[1]");
            current_task
                .write_object(env_over_ptr.next().unwrap().next().unwrap(), &UserCString::default())
                .expect("write env_over[2]");

            let empty_path = UserCString::new(empty_path_addr);
            for user_argv in [UserCStringPtr::default(), argv_empty_array, argv_empty_str_array] {
                // Exact fit passes argv/environ limit validation and reaches empty-path ENOENT.
                assert_eq!(
                    sys_execve(current_task, empty_path, user_argv, env_exact_ptr),
                    error!(ENOENT)
                );
                assert_eq!(
                    sys_execveat(
                        current_task,
                        FdNumber::AT_FDCWD,
                        empty_path,
                        user_argv,
                        env_exact_ptr,
                        0,
                    ),
                    error!(ENOENT)
                );

                // 1 byte over the remaining budget fails with E2BIG before path lookup.
                assert_eq!(
                    sys_execve(current_task, empty_path, user_argv, env_over_ptr),
                    error!(E2BIG)
                );
                assert_eq!(
                    sys_execveat(
                        current_task,
                        FdNumber::AT_FDCWD,
                        empty_path,
                        user_argv,
                        env_over_ptr,
                        0,
                    ),
                    error!(E2BIG)
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_kcmp() {
        spawn_kernel_and_run(async |current_task| {
            let pid = current_task.get_pid();
            assert_eq!(sys_kcmp(&current_task, pid, pid, kcmp_type_KCMP_VM, 0, 0), Ok(0));
            assert_eq!(
                sys_kcmp(&current_task, pid, pid, kcmp_type_KCMP_SYSVSEM, 0, 0),
                error!(EOPNOTSUPP)
            );
            assert_eq!(
                sys_kcmp(&current_task, pid, pid, kcmp_type_KCMP_SYSVSEM, 1, 2),
                error!(EOPNOTSUPP)
            );
            assert_eq!(
                sys_kcmp(&current_task, pid, pid, kcmp_type_KCMP_SYSVSEM, u64::MAX, u64::MAX),
                error!(EOPNOTSUPP)
            );
            assert_eq!(
                sys_kcmp(&current_task, pid, pid, kcmp_type_KCMP_TYPES, 0, 0),
                error!(EINVAL)
            );
            assert_eq!(sys_kcmp(&current_task, pid, pid, u32::MAX, 0, 0), error!(EINVAL));
            assert_eq!(
                sys_kcmp(&current_task, 0, pid, kcmp_type_KCMP_SYSVSEM, 0, 0),
                error!(ESRCH)
            );
            assert_eq!(
                sys_kcmp(&current_task, pid, 0, kcmp_type_KCMP_SYSVSEM, 0, 0),
                error!(ESRCH)
            );
            assert_eq!(
                sys_kcmp(&current_task, -1, pid, kcmp_type_KCMP_SYSVSEM, 0, 0),
                error!(ESRCH)
            );
            assert_eq!(
                sys_kcmp(&current_task, pid, -1, kcmp_type_KCMP_SYSVSEM, 0, 0),
                error!(ESRCH)
            );

            // Verify ptrace access checks take precedence over resource type errors for both tasks.
            let target_task = current_task.clone_task_for_test(0, Some(SIGCHLD));
            let target_pid = target_task.get_pid();
            current_task.set_creds(Credentials::with_ids(1, 1));
            assert_eq!(
                sys_kcmp(&current_task, target_pid, target_pid, kcmp_type_KCMP_SYSVSEM, 0, 0),
                error!(EPERM)
            );
            assert_eq!(
                sys_kcmp(&current_task, pid, target_pid, kcmp_type_KCMP_SYSVSEM, 0, 0),
                error!(EPERM)
            );
            assert_eq!(
                sys_kcmp(&current_task, target_pid, pid, kcmp_type_KCMP_SYSVSEM, 0, 0),
                error!(EPERM)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unshare_newns_implies_fs() {
        use starnix_uapi::file_mode::FileMode;

        spawn_kernel_and_run(async |current_task| {
            let child_task = current_task.clone_task_for_test(CLONE_FS as u64, Some(SIGCHLD));
            assert!(Arc::ptr_eq(&current_task.fs(), &child_task.fs()));
            assert!(current_task.has_shared_fs());
            assert!(child_task.has_shared_fs());

            sys_unshare(&child_task, CLONE_NEWNS).expect("sys_unshare(CLONE_NEWNS)");
            assert!(!Arc::ptr_eq(&current_task.fs(), &child_task.fs()));
            assert!(!current_task.has_shared_fs());
            assert!(!child_task.has_shared_fs());
            assert_ne!(current_task.fs().namespace().id, child_task.fs().namespace().id);

            current_task.fs().set_umask(FileMode::from_bits(0o022));
            child_task.fs().set_umask(FileMode::from_bits(0o077));
            assert_eq!(
                current_task.fs().set_umask(FileMode::from_bits(0o022)),
                FileMode::from_bits(0o022)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unshare_fails_atomically() {
        spawn_kernel_and_run(async |current_task| {
            let unpriv_child =
                current_task.clone_task_for_test((CLONE_FS | CLONE_FILES) as u64, Some(SIGCHLD));
            assert!(Arc::ptr_eq(&current_task.fs(), &unpriv_child.fs()));
            assert_eq!(current_task.files().id(), unpriv_child.files().id());

            assert_eq!(sys_unshare(&unpriv_child, u32::MAX), error!(EINVAL));
            assert!(Arc::ptr_eq(&current_task.fs(), &unpriv_child.fs()));
            assert_eq!(current_task.files().id(), unpriv_child.files().id());

            unpriv_child.set_creds(Credentials::with_ids(1, 1));
            assert_eq!(
                sys_unshare(&unpriv_child, CLONE_NEWNS | CLONE_FS | CLONE_FILES),
                error!(EPERM)
            );
            assert!(Arc::ptr_eq(&current_task.fs(), &unpriv_child.fs()));
            assert_eq!(current_task.files().id(), unpriv_child.files().id());

            assert_eq!(
                sys_unshare(&unpriv_child, CLONE_NEWUTS | CLONE_FS | CLONE_FILES),
                error!(EPERM)
            );
            assert!(Arc::ptr_eq(&current_task.fs(), &unpriv_child.fs()));
            assert_eq!(current_task.files().id(), unpriv_child.files().id());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_seccomp_strict_serializes_with_tsync() {
        spawn_kernel_and_run(async |current_task| {
            current_task.write().enable_no_new_privs();
            let mut sibling = current_task
                .clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            let tg = current_task.thread_group();
            let sibling_task = Arc::clone(&sibling.task);

            let allow_all = vec![sock_filter {
                code: (BPF_RET | BPF_K) as u16,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ALLOW,
            }];
            let filter =
                Arc::new(SeccompFilter::from_cbpf(&allow_all, 1, false, None).expect("from_cbpf"));

            // Hold `thread_group().write()` on another thread to simulate an in-flight TSYNC
            // updating `sibling` to `UserDefined` before releasing the lock.
            let main_thread = fuchsia_runtime::with_thread_self(|thread| {
                thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            });
            let entering_strict = AtomicBool::new(false);
            let strict_done = AtomicBool::new(false);
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let (strict_res, blocked_on_lock, tsync_res) = std::thread::scope(|s| {
                let holder = s.spawn(|| {
                    let tg_guard = tg.write();
                    locked_tx.send(()).unwrap();

                    // Wait until the main thread has returned from `locked_rx.recv()` and is
                    // entering `sys_seccomp`, then wait until it blocks on `tg.write()` (or
                    // completes without blocking, if a regression drops the lock).
                    while !entering_strict.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    while !strict_done.load(Ordering::Acquire)
                        && main_thread.info().unwrap().state
                            != zx::ThreadState::Blocked(zx::ThreadBlockType::Futex)
                    {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    let blocked_on_lock = !strict_done.load(Ordering::Acquire);

                    let mut filters = SeccompFilterContainer::default();
                    filters.add_filter(filter, 1).expect("add_filter");
                    let mut sibling_guard = sibling_task.write();
                    sibling_guard.enable_no_new_privs();
                    sibling_guard.seccomp_filters = filters;
                    let tsync_res = sibling_guard.set_seccomp_user_defined(&tg_guard);
                    drop(sibling_guard);
                    drop(tg_guard);
                    (blocked_on_lock, tsync_res)
                });

                locked_rx.recv().unwrap();
                entering_strict.store(true, Ordering::Release);
                let strict_res =
                    sys_seccomp(&mut sibling, SECCOMP_SET_MODE_STRICT, 0, UserAddress::NULL);
                strict_done.store(true, Ordering::Release);

                let (blocked_on_lock, tsync_res) = holder.join().unwrap();
                (strict_res, blocked_on_lock, tsync_res)
            });

            assert!(
                blocked_on_lock,
                "sys_seccomp(SECCOMP_SET_MODE_STRICT) must block on thread_group().write()"
            );
            tsync_res.expect("simulated TSYNC must succeed while holding thread_group write lock");
            assert_eq!(strict_res, error!(EINVAL));
            assert_eq!(sibling.seccomp_filter_state.get(), SeccompStateValue::UserDefined);
            assert!(sibling.seccomp_filter_state.is_syscall_always_allowed(0));

            // Remove the filtered sibling from the thread group before testing strict-mode
            // rejection so its filter cannot mask `strict_sibling`.
            drop(sibling);

            let mut strict_sibling = current_task
                .clone_task_for_test((CLONE_THREAD | CLONE_VM | CLONE_SIGHAND) as u64, None);
            assert_eq!(
                sys_seccomp(&mut strict_sibling, SECCOMP_SET_MODE_STRICT, 0, UserAddress::NULL),
                Ok(SUCCESS),
            );
            assert_eq!(
                current_task.add_seccomp_filter(
                    allow_all.clone(),
                    SECCOMP_FILTER_FLAG_TSYNC | SECCOMP_FILTER_FLAG_TSYNC_ESRCH,
                ),
                error!(ESRCH),
            );
            assert_eq!(
                current_task.add_seccomp_filter(allow_all, SECCOMP_FILTER_FLAG_TSYNC),
                Ok(strict_sibling.tid.id.into()),
            );
            assert_eq!(strict_sibling.seccomp_filter_state.get(), SeccompStateValue::Strict);
            assert!(!strict_sibling.seccomp_filter_state.is_syscall_always_allowed(0));
        })
        .await;
    }
}
