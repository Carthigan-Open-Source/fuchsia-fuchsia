// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use paste::paste;
use starnix_core::task::CurrentTask;

use starnix_syscalls::SyscallResult;
use starnix_syscalls::decls::Syscall;
use starnix_uapi::errors::Errno;

macro_rules! syscall_match_generic {
    {
        $path:path; $fn_prefix:ident; $into_fn:ident; $current_task:ident; $syscall_number:expr; $args:ident;
        $($(#[$match:meta])? $call:ident [$num_args:tt],)*
    } => {
        paste! {
            match $syscall_number as u32 {
                $(
                    $(#[$match])?
                    $path :: [<__NR_ $call>] => {
                        match syscall_match_generic!(@call $into_fn; $current_task; $args; [<$fn_prefix $call>][$num_args]) {
                            Ok(x) => Ok(SyscallResult::from(x)),
                            Err(err) => Err(err),
                        }
                    },
                )*
                _ => sys_unknown($current_task, $syscall_number),
            }
        }
    };

    (@call $into_fn:ident; $current_task:ident; $args:ident; $func:ident [0]) => ($func($current_task));
    (@call $into_fn:ident; $current_task:ident; $args:ident; $func:ident [1]) => ($func($current_task, $args.0.$into_fn()));
    (@call $into_fn:ident; $current_task:ident; $args:ident; $func:ident [2]) => ($func($current_task, $args.0.$into_fn(), $args.1.$into_fn()));
    (@call $into_fn:ident; $current_task:ident; $args:ident; $func:ident [3]) => ($func($current_task, $args.0.$into_fn(), $args.1.$into_fn(), $args.2.$into_fn()));
    (@call $into_fn:ident; $current_task:ident; $args:ident; $func:ident [4]) => ($func($current_task, $args.0.$into_fn(), $args.1.$into_fn(), $args.2.$into_fn(), $args.3.$into_fn()));
    (@call $into_fn:ident; $current_task:ident; $args:ident; $func:ident [5]) => ($func($current_task, $args.0.$into_fn(), $args.1.$into_fn(), $args.2.$into_fn(), $args.3.$into_fn(), $args.4.$into_fn()));
    (@call $into_fn:ident; $current_task:ident; $args:ident; $func:ident [6]) => ($func($current_task, $args.0.$into_fn(), $args.1.$into_fn(), $args.2.$into_fn(), $args.3.$into_fn(), $args.4.$into_fn(), $args.5.$into_fn()));
}

macro_rules! syscall_match {
    {
        $($token:tt)*
    } => {
        syscall_match_generic! {
            starnix_uapi; sys_; into; $($token)*
        }
    }
}

pub fn dispatch_syscall(
    current_task: &mut CurrentTask,
    syscall: &Syscall,
) -> Result<SyscallResult, Errno> {
    use starnix_core::bpf::syscalls::sys_bpf;
    use starnix_core::signals::signal_handling::sys_restart_syscall;
    use starnix_core::task::syscalls::sys_syslog;
    use starnix_modules_inotify::syscalls::{
        sys_inotify_add_watch, sys_inotify_init1, sys_inotify_rm_watch,
    };
    use starnix_modules_iouring::syscalls::{
        sys_io_uring_enter, sys_io_uring_register, sys_io_uring_setup,
    };
    use starnix_modules_perf::sys_perf_event_open;
    use starnix_modules_signalfd::syscalls::sys_signalfd4;
    use starnix_modules_socket_syscalls::{
        sys_accept, sys_accept4, sys_bind, sys_connect, sys_getpeername, sys_getsockname,
        sys_getsockopt, sys_listen, sys_recvfrom, sys_recvmmsg, sys_recvmsg, sys_sendmmsg,
        sys_sendmsg, sys_sendto, sys_setsockopt, sys_shutdown, sys_socket, sys_socketpair,
    };
    use starnix_modules_syscalls::access::{
        sys_faccessat, sys_faccessat2, sys_fchmod, sys_fchmodat, sys_fchown, sys_fchownat,
        sys_umask,
    };
    use starnix_modules_syscalls::aio::{
        sys_io_cancel, sys_io_destroy, sys_io_getevents, sys_io_setup, sys_io_submit,
    };
    use starnix_modules_syscalls::dir::{
        sys_chdir, sys_chroot, sys_fchdir, sys_getcwd, sys_getdents64, sys_linkat, sys_mkdirat,
        sys_mknodat, sys_readlinkat, sys_renameat2, sys_symlinkat, sys_unlinkat,
    };
    use starnix_modules_syscalls::epoll::{
        sys_epoll_create1, sys_epoll_ctl, sys_epoll_pwait, sys_epoll_pwait2,
    };
    use starnix_modules_syscalls::eventfd::sys_eventfd2;
    use starnix_modules_syscalls::fd::{
        sys_close, sys_close_range, sys_dup, sys_dup3, sys_fcntl, sys_flock, sys_ioctl,
        sys_memfd_create, sys_pipe2,
    };
    use starnix_modules_syscalls::file::{
        sys_fadvise64, sys_fallocate, sys_ftruncate, sys_readahead, sys_truncate, sys_utimensat,
    };
    use starnix_modules_syscalls::io::{
        sys_lseek, sys_pread64, sys_preadv, sys_preadv2, sys_pwrite64, sys_pwritev, sys_pwritev2,
        sys_read, sys_readv, sys_write, sys_writev,
    };
    use starnix_modules_syscalls::misc::{
        sys_delete_module, sys_getrandom, sys_personality, sys_sched_yield, sys_setdomainname,
        sys_sethostname, sys_sysinfo, sys_uname, sys_unknown,
    };
    use starnix_modules_syscalls::mm::{
        sys_brk, sys_futex, sys_get_robust_list, sys_madvise, sys_membarrier, sys_mincore,
        sys_mlock, sys_mlock2, sys_mlockall, sys_mmap, sys_mprotect, sys_mremap, sys_msync,
        sys_munlock, sys_munlockall, sys_munmap, sys_process_madvise, sys_process_mrelease,
        sys_process_vm_readv, sys_process_vm_writev, sys_set_robust_list,
    };
    use starnix_modules_syscalls::mount::{sys_mount, sys_pivot_root, sys_umount2};
    use starnix_modules_syscalls::open::{sys_openat, sys_openat2};
    use starnix_modules_syscalls::pidfd::{sys_pidfd_getfd, sys_pidfd_open};
    use starnix_modules_syscalls::poll::{sys_ppoll, sys_pselect6};
    use starnix_modules_syscalls::reboot::sys_reboot;
    use starnix_modules_syscalls::sched::{
        sys_getpriority, sys_sched_get_priority_max, sys_sched_get_priority_min,
        sys_sched_getaffinity, sys_sched_getattr, sys_sched_getparam, sys_sched_getscheduler,
        sys_sched_setaffinity, sys_sched_setattr, sys_sched_setparam, sys_sched_setscheduler,
        sys_setpriority,
    };
    use starnix_modules_syscalls::signals::{
        sys_kill, sys_pidfd_send_signal, sys_rt_sigaction, sys_rt_sigpending, sys_rt_sigprocmask,
        sys_rt_sigqueueinfo, sys_rt_sigreturn, sys_rt_sigsuspend, sys_rt_sigtimedwait,
        sys_rt_tgsigqueueinfo, sys_sigaltstack, sys_tgkill, sys_tkill, sys_wait4, sys_waitid,
    };
    use starnix_modules_syscalls::splice::{
        sys_copy_file_range, sys_sendfile, sys_splice, sys_tee, sys_vmsplice,
    };
    use starnix_modules_syscalls::stat::{
        sys_fstat, sys_fstatfs, sys_newfstatat, sys_statfs, sys_statx,
    };
    use starnix_modules_syscalls::sync::{
        sys_fdatasync, sys_fsync, sys_sync, sys_sync_file_range, sys_syncfs,
    };
    use starnix_modules_syscalls::task::{
        sys_capget, sys_capset, sys_clone, sys_clone3, sys_execve, sys_execveat, sys_exit,
        sys_exit_group, sys_getcpu, sys_getegid, sys_geteuid, sys_getgid, sys_getgroups,
        sys_getpgid, sys_getpid, sys_getppid, sys_getresgid, sys_getresuid, sys_getrlimit,
        sys_getrusage, sys_getsid, sys_gettid, sys_getuid, sys_ioprio_set, sys_kcmp, sys_prctl,
        sys_prlimit64, sys_ptrace, sys_quotactl, sys_seccomp, sys_set_tid_address, sys_setfsgid,
        sys_setfsuid, sys_setgid, sys_setgroups, sys_setns, sys_setpgid, sys_setregid,
        sys_setresgid, sys_setresuid, sys_setreuid, sys_setrlimit, sys_setsid, sys_setuid,
        sys_swapoff, sys_swapon, sys_unshare, sys_vhangup,
    };
    use starnix_modules_syscalls::time::{
        sys_clock_getres, sys_clock_gettime, sys_clock_nanosleep, sys_getitimer, sys_gettimeofday,
        sys_nanosleep, sys_setitimer, sys_settimeofday, sys_timer_create, sys_timer_delete,
        sys_timer_getoverrun, sys_timer_gettime, sys_timer_settime, sys_times,
    };
    use starnix_modules_syscalls::xattr::{
        sys_fgetxattr, sys_flistxattr, sys_fremovexattr, sys_fsetxattr, sys_getxattr,
        sys_lgetxattr, sys_listxattr, sys_llistxattr, sys_lremovexattr, sys_lsetxattr,
        sys_removexattr, sys_setxattr,
    };
    use starnix_modules_timerfd::syscalls::{
        sys_timerfd_create, sys_timerfd_gettime, sys_timerfd_settime,
    };
    use starnix_modules_userfaultfd::syscalls::sys_userfaultfd;

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    use starnix_modules_syscalls::dir::sys_renameat;

    #[cfg(target_arch = "x86_64")]
    mod x86_64 {
        pub use starnix_modules_inotify::syscalls::sys_inotify_init;
        pub use starnix_modules_signalfd::syscalls::sys_signalfd;
        pub use starnix_modules_syscalls::access::{sys_access, sys_chmod, sys_chown, sys_lchown};
        pub use starnix_modules_syscalls::dir::{
            sys_getdents, sys_link, sys_mkdir, sys_mknod, sys_readlink, sys_rename, sys_rmdir,
            sys_symlink, sys_unlink,
        };
        pub use starnix_modules_syscalls::epoll::{sys_epoll_create, sys_epoll_wait};
        pub use starnix_modules_syscalls::eventfd::sys_eventfd;
        pub use starnix_modules_syscalls::fd::{sys_dup2, sys_pipe};
        pub use starnix_modules_syscalls::open::{sys_creat, sys_open};
        pub use starnix_modules_syscalls::poll::{sys_poll, sys_select};
        pub use starnix_modules_syscalls::signals::sys_pause;
        pub use starnix_modules_syscalls::stat::{sys_lstat, sys_stat};
        pub use starnix_modules_syscalls::task::{
            sys_arch_prctl, sys_fork, sys_getpgrp, sys_vfork,
        };
        pub use starnix_modules_syscalls::time::{sys_alarm, sys_time};
    }
    #[cfg(target_arch = "x86_64")]
    #[allow(clippy::wildcard_imports)]
    use x86_64::*;

    let args = (syscall.arg0, syscall.arg1, syscall.arg2, syscall.arg3, syscall.arg4, syscall.arg5);

    syscall_match! {
        current_task; syscall.decl.number; args;

        // go/keep-sorted start

        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))] renameat[4],
        #[cfg(target_arch = "x86_64")] access[2],
        #[cfg(target_arch = "x86_64")] alarm[1],
        #[cfg(target_arch = "x86_64")] arch_prctl[2],
        #[cfg(target_arch = "x86_64")] chmod[2],
        #[cfg(target_arch = "x86_64")] chown[3],
        #[cfg(target_arch = "x86_64")] creat[2],
        #[cfg(target_arch = "x86_64")] dup2[2],
        #[cfg(target_arch = "x86_64")] epoll_create[1],
        #[cfg(target_arch = "x86_64")] epoll_wait[4],
        #[cfg(target_arch = "x86_64")] eventfd[1],
        #[cfg(target_arch = "x86_64")] fork[0],
        #[cfg(target_arch = "x86_64")] getdents[3],
        #[cfg(target_arch = "x86_64")] getpgrp[0],
        #[cfg(target_arch = "x86_64")] inotify_init[0],
        #[cfg(target_arch = "x86_64")] lchown[3],
        #[cfg(target_arch = "x86_64")] link[2],
        #[cfg(target_arch = "x86_64")] lstat[2],
        #[cfg(target_arch = "x86_64")] mkdir[2],
        #[cfg(target_arch = "x86_64")] mknod[3],
        #[cfg(target_arch = "x86_64")] open[3],
        #[cfg(target_arch = "x86_64")] pause[0],
        #[cfg(target_arch = "x86_64")] pipe[1],
        #[cfg(target_arch = "x86_64")] poll[3],
        #[cfg(target_arch = "x86_64")] readlink[3],
        #[cfg(target_arch = "x86_64")] rename[2],
        #[cfg(target_arch = "x86_64")] rmdir[1],
        #[cfg(target_arch = "x86_64")] select[5],
        #[cfg(target_arch = "x86_64")] signalfd[3],
        #[cfg(target_arch = "x86_64")] stat[2],
        #[cfg(target_arch = "x86_64")] symlink[2],
        #[cfg(target_arch = "x86_64")] time[1],
        #[cfg(target_arch = "x86_64")] unlink[1],
        #[cfg(target_arch = "x86_64")] vfork[0],
        accept4[4],
        accept[3],
        bind[3],
        bpf[3],
        brk[1],
        capget[2],
        capset[2],
        chdir[1],
        chroot[1],
        clock_getres[2],
        clock_gettime[2],
        clock_nanosleep[4],
        clone3[2],
        clone[5],
        close[1],
        close_range[3],
        connect[3],
        copy_file_range[6],
        delete_module[2],
        dup3[3],
        dup[1],
        epoll_create1[1],
        epoll_ctl[4],
        epoll_pwait2[5],
        epoll_pwait[5],
        eventfd2[2],
        execve[3],
        execveat[5],
        exit[1],
        exit_group[1],
        faccessat2[4],
        faccessat[3],
        fadvise64[4],
        fallocate[4],
        fchdir[1],
        fchmod[2],
        fchmodat[3],
        fchown[3],
        fchownat[5],
        fcntl[3],
        fdatasync[1],
        fgetxattr[4],
        flistxattr[3],
        flock[2],
        fremovexattr[2],
        fsetxattr[5],
        fstat[2],
        fstatfs[2],
        fsync[1],
        ftruncate[2],
        futex[6],
        get_robust_list[3],
        getcpu[2],
        getcwd[2],
        getdents64[3],
        getegid[0],
        geteuid[0],
        getgid[0],
        getgroups[2],
        getitimer[2],
        getpeername[3],
        getpgid[1],
        getpid[0],
        getppid[0],
        getpriority[2],
        getrandom[3],
        getresgid[3],
        getresuid[3],
        getrlimit[2],
        getrusage[2],
        getsid[1],
        getsockname[3],
        getsockopt[5],
        gettid[0],
        gettimeofday[2],
        getuid[0],
        getxattr[4],
        inotify_add_watch[3],
        inotify_init1[1],
        inotify_rm_watch[2],
        io_cancel[3],
        io_destroy[1],
        io_getevents[5],
        io_setup[2],
        io_submit[3],
        io_uring_enter[6],
        io_uring_register[4],
        io_uring_setup[2],
        ioctl[3],
        ioprio_set[3],
        kcmp[5],
        kill[2],
        lgetxattr[4],
        linkat[5],
        listen[2],
        listxattr[3],
        llistxattr[3],
        lremovexattr[2],
        lseek[3],
        lsetxattr[5],
        madvise[3],
        membarrier[3],
        memfd_create[2],
        mincore[3],
        mkdirat[3],
        mknodat[4],
        mlock2[3],
        mlock[2],
        mlockall[1],
        mmap[6],
        mount[5],
        mprotect[3],
        mremap[5],
        msync[3],
        munlock[2],
        munlockall[0],
        munmap[2],
        nanosleep[2],
        newfstatat[4],
        openat2[4],
        openat[4],
        perf_event_open[5],
        personality[1],
        pidfd_getfd[3],
        pidfd_open[2],
        pidfd_send_signal[4],
        pipe2[2],
        pivot_root[2],
        ppoll[5],
        prctl[5],
        pread64[4],
        preadv2[6],
        preadv[4],
        prlimit64[4],
        process_madvise[5],
        process_mrelease[2],
        process_vm_readv[6],
        process_vm_writev[6],
        pselect6[6],
        ptrace[4],
        pwrite64[4],
        pwritev2[6],
        pwritev[4],
        quotactl[4],
        read[3],
        readahead[3],
        readlinkat[4],
        readv[3],
        reboot[4],
        recvfrom[6],
        recvmmsg[5],
        recvmsg[3],
        removexattr[2],
        renameat2[5],
        restart_syscall[0],
        rt_sigaction[4],
        rt_sigpending[2],
        rt_sigprocmask[4],
        rt_sigqueueinfo[3],
        rt_sigreturn[0],
        rt_sigsuspend[2],
        rt_sigtimedwait[4],
        rt_tgsigqueueinfo[4],
        sched_get_priority_max[1],
        sched_get_priority_min[1],
        sched_getaffinity[3],
        sched_getattr[4],
        sched_getparam[2],
        sched_getscheduler[1],
        sched_setaffinity[3],
        sched_setattr[3],
        sched_setparam[2],
        sched_setscheduler[3],
        sched_yield[0],
        seccomp[3],
        sendfile[4],
        sendmmsg[4],
        sendmsg[3],
        sendto[6],
        set_robust_list[2],
        set_tid_address[1],
        setdomainname[2],
        setfsgid[1],
        setfsuid[1],
        setgid[1],
        setgroups[2],
        sethostname[2],
        setitimer[3],
        setns[2],
        setpgid[2],
        setpriority[3],
        setregid[2],
        setresgid[3],
        setresuid[3],
        setreuid[2],
        setrlimit[2],
        setsid[0],
        setsockopt[5],
        settimeofday[2],
        setuid[1],
        setxattr[5],
        shutdown[2],
        sigaltstack[2],
        signalfd4[4],
        socket[3],
        socketpair[4],
        splice[6],
        statfs[2],
        statx[5],
        swapoff[1],
        swapon[2],
        symlinkat[3],
        sync[0],
        sync_file_range[4],
        syncfs[1],
        sysinfo[1],
        syslog[3],
        tee[4],
        tgkill[3],
        timer_create[3],
        timer_delete[1],
        timer_getoverrun[1],
        timer_gettime[2],
        timer_settime[4],
        timerfd_create[2],
        timerfd_gettime[2],
        timerfd_settime[4],
        times[1],
        tkill[2],
        truncate[2],
        umask[1],
        umount2[2],
        uname[1],
        unlinkat[3],
        unshare[1],
        userfaultfd[1],
        utimensat[4],
        vhangup[0],
        vmsplice[4],
        wait4[4],
        waitid[5],
        write[3],
        writev[3],

        // go/keep-sorted end
    }
}
