// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::mm::MemoryAccessorExt;
use starnix_core::security;
use starnix_core::task::CurrentTask;
use starnix_core::time::TimeSpecPtr;
use starnix_core::vfs::syscalls::check_wait_not_interrupted;
use starnix_core::vfs::{EpollFileObject, FdFlags, FdNumber};
use starnix_types::time::{duration_from_poll_timeout, duration_from_timespec};
use starnix_uapi::auth::CAP_BLOCK_SUSPEND;
use starnix_uapi::errors::Errno;
use starnix_uapi::signals::SigSet;
use starnix_uapi::user_address::UserRef;
use starnix_uapi::vfs::{EpollEvent, FdEvents};
use starnix_uapi::{EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, errno, error};
use std::sync::Arc;

#[cfg(target_arch = "x86_64")]
pub fn sys_epoll_create(current_task: &CurrentTask, size: i32) -> Result<FdNumber, Errno> {
    if size < 1 {
        // The man page for epoll_create says the size was used in a previous implementation as
        // a hint but no longer does anything. But it's still required to be >= 1 to ensure
        // programs are backwards-compatible.
        return error!(EINVAL);
    }
    sys_epoll_create1(current_task, 0)
}

pub fn sys_epoll_create1(current_task: &CurrentTask, flags: u32) -> Result<FdNumber, Errno> {
    if flags & !EPOLL_CLOEXEC != 0 {
        return error!(EINVAL);
    }
    let ep_file = EpollFileObject::new_file(current_task);
    let fd_flags = if flags & EPOLL_CLOEXEC != 0 { FdFlags::CLOEXEC } else { FdFlags::empty() };
    let fd = current_task.add_file(ep_file, fd_flags)?;
    Ok(fd)
}

pub fn sys_epoll_ctl(
    current_task: &CurrentTask,
    epfd: FdNumber,
    op: u32,
    fd: FdNumber,
    event: UserRef<EpollEvent>,
) -> Result<(), Errno> {
    // Every op except EPOLL_CTL_DEL reads the event from user memory before validating either fd,
    // so EFAULT takes precedence over EBADF and EPERM.
    let mut epoll_event =
        if op != EPOLL_CTL_DEL { Some(current_task.read_object(event)?) } else { None };

    let file = current_task.get_file(epfd)?;
    let operand_file = current_task.get_file(fd)?;

    // Validate target pollability before checking `epfd` type or dispatching `op`, so EPERM takes
    // precedence over EINVAL and ENOENT.
    if !operand_file.supports_epoll() {
        return error!(EPERM);
    }

    if Arc::ptr_eq(&file, &operand_file) {
        return error!(EINVAL);
    }
    let epoll_file = file.downcast_file::<EpollFileObject>().ok_or_else(|| errno!(EINVAL))?;

    if let Some(epoll_event) = epoll_event.as_mut() {
        // If EPOLLWAKEUP is specified in flags, but the caller does not have the CAP_BLOCK_SUSPEND
        // capability, then the EPOLLWAKEUP flag is silently ignored.
        // See https://man7.org/linux/man-pages/man2/epoll_ctl.2.html
        if epoll_event.events().contains(FdEvents::EPOLLWAKEUP)
            && !security::is_task_capable_noaudit(current_task, CAP_BLOCK_SUSPEND)
        {
            epoll_event.ignore(FdEvents::EPOLLWAKEUP);
        }
    }

    match (op, epoll_event) {
        (EPOLL_CTL_ADD, Some(epoll_event)) => {
            epoll_file.add(current_task, &operand_file, &file, epoll_event)?;
            operand_file.register_epfd(&file);
        }
        (EPOLL_CTL_MOD, Some(epoll_event)) => {
            epoll_file.modify(current_task, &operand_file, epoll_event)?;
        }
        (EPOLL_CTL_DEL, None) => {
            epoll_file.delete(current_task, &operand_file)?;
            operand_file.unregister_epfd(&file);
        }
        _ => return error!(EINVAL),
    }
    Ok(())
}

// Backend for sys_epoll_pwait and sys_epoll_pwait2 that takes an already-decoded timeout.
fn do_epoll_pwait(
    current_task: &mut CurrentTask,
    epfd: FdNumber,
    events: UserRef<EpollEvent>,
    unvalidated_max_events: i32,
    timeout: zx::MonotonicDuration,
    user_sigmask: UserRef<SigSet>,
) -> Result<usize, Errno> {
    let file = current_task.get_file(epfd)?;
    let epoll_file = file.downcast_file::<EpollFileObject>().ok_or_else(|| errno!(EINVAL))?;

    // Max_events must be greater than 0.
    let max_events: usize = unvalidated_max_events.try_into().map_err(|_| errno!(EINVAL))?;
    if max_events == 0 {
        return error!(EINVAL);
    }

    // Return early if the user passes an obviously invalid pointer. This avoids dropping events
    // for common pointer errors. When we catch bad pointers after the wait is complete when the
    // memory is actually written, the events will be lost. This check is not a guarantee.
    current_task
        .mm()?
        .check_plausible(events.addr(), max_events * std::mem::size_of::<EpollEvent>())?;

    let wait = |current_task: &CurrentTask| -> Result<_, Errno> {
        // Only compute the deadline if the wait blocks: waits that find events ready, the common
        // case for busy event loops, do not read the clock.
        let active_events = epoll_file
            .wait_with_lazy_deadline(current_task, max_events, || epoll_deadline(timeout))?;
        if active_events.is_empty() && timeout == zx::MonotonicDuration::ZERO {
            // A zero timeout never blocks, so nothing checked for pending signals.
            check_wait_not_interrupted(current_task)?;
        }
        Ok(active_events)
    };
    let active_events = if !user_sigmask.is_null() {
        let signal_mask = current_task.read_object(user_sigmask)?;
        current_task.wait_with_temporary_mask(signal_mask, wait)?
    } else {
        wait(current_task)?
    };

    current_task.write_objects(events, &active_events)?;
    Ok(active_events.len())
}

/// Returns the deadline of an epoll wait for `timeout`, starting now.
///
/// A zero timeout yields `zx::MonotonicInstant::ZERO`, a deadline that has already passed, so that
/// non-blocking waits neither read the clock nor take the blocking path of `Waiter::wait_until`.
/// An infinite timeout yields `zx::MonotonicInstant::INFINITE` without reading the clock either.
fn epoll_deadline(timeout: zx::MonotonicDuration) -> zx::MonotonicInstant {
    if timeout == zx::MonotonicDuration::ZERO {
        zx::MonotonicInstant::ZERO
    } else if timeout == zx::MonotonicDuration::INFINITE {
        zx::MonotonicInstant::INFINITE
    } else {
        zx::MonotonicInstant::after(timeout)
    }
}

#[cfg(target_arch = "x86_64")]
pub fn sys_epoll_wait(
    current_task: &mut CurrentTask,
    epfd: FdNumber,
    events: UserRef<EpollEvent>,
    max_events: i32,
    timeout: i32,
) -> Result<usize, Errno> {
    sys_epoll_pwait(current_task, epfd, events, max_events, timeout, UserRef::<SigSet>::default())
}

pub fn sys_epoll_pwait(
    current_task: &mut CurrentTask,
    epfd: FdNumber,
    events: UserRef<EpollEvent>,
    max_events: i32,
    timeout: i32,
    user_sigmask: UserRef<SigSet>,
) -> Result<usize, Errno> {
    let timeout = duration_from_poll_timeout(timeout)?;
    do_epoll_pwait(current_task, epfd, events, max_events, timeout, user_sigmask)
}

pub fn sys_epoll_pwait2(
    current_task: &mut CurrentTask,
    epfd: FdNumber,
    events: UserRef<EpollEvent>,
    max_events: i32,
    user_timespec: TimeSpecPtr,
    user_sigmask: UserRef<SigSet>,
) -> Result<usize, Errno> {
    let timeout = if user_timespec.is_null() {
        zx::MonotonicDuration::INFINITE
    } else {
        let timespec = current_task.read_object(user_timespec)?;
        duration_from_timespec(timespec)?
    };
    do_epoll_pwait(current_task, epfd, events, max_events, timeout, user_sigmask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fd::sys_close;
    use starnix_core::mm::PAGE_SIZE;
    use starnix_core::task::{EventHandler, WaitCanceler, Waiter};
    use starnix_core::testing::{anon_test_file, map_memory, spawn_kernel_and_run};
    use starnix_core::vfs::{
        CloseFreeSafe, FileHandle, FileObject, FileOps, ProxyFileOps, fileops_impl_dataless,
        fileops_impl_nonseekable, fileops_impl_noop_sync,
    };
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::user_address::UserAddress;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[::fuchsia::test]
    async fn test_sys_epoll() -> Result<(), Errno> {
        spawn_kernel_and_run(async |current_task| {
            let epoll_fd = sys_epoll_create1(current_task, 0).expect("sys_epoll_create1 failed");
            sys_close(current_task, epoll_fd).expect("sys_close failed");

            Ok(())
        })
        .await
    }

    struct ProbeEpollFile {
        supports_epoll: bool,
        wait_async_calls: AtomicUsize,
    }

    impl ProbeEpollFile {
        fn new_file(current_task: &CurrentTask, supports_epoll: bool) -> FileHandle {
            anon_test_file(
                current_task,
                Box::new(Self { supports_epoll, wait_async_calls: AtomicUsize::new(0) }),
                OpenFlags::RDWR,
            )
        }
    }

    impl FileOps for ProbeEpollFile {
        fileops_impl_nonseekable!();
        fileops_impl_dataless!();
        fileops_impl_noop_sync!();

        fn supports_epoll(&self) -> bool {
            self.supports_epoll
        }

        fn wait_async(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _waiter: &Waiter,
            _events: FdEvents,
            _handler: EventHandler,
        ) -> Option<WaitCanceler> {
            self.wait_async_calls.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    impl CloseFreeSafe for ProbeEpollFile {}

    #[::fuchsia::test]
    async fn test_supports_epoll_default_and_override() {
        spawn_kernel_and_run(async |current_task| {
            struct DefaultFile;
            impl FileOps for DefaultFile {
                fileops_impl_nonseekable!();
                fileops_impl_dataless!();
                fileops_impl_noop_sync!();
            }
            let default_file = anon_test_file(current_task, Box::new(DefaultFile), OpenFlags::RDWR);
            assert!(!default_file.supports_epoll());

            for expected in [true, false] {
                let file = ProbeEpollFile::new_file(current_task, expected);
                let probe = file.downcast_file::<ProbeEpollFile>().unwrap();
                assert_eq!(file.supports_epoll(), expected);
                assert_eq!(probe.wait_async_calls.load(Ordering::Relaxed), 0);

                // `ProxyFileOps` forwards `supports_epoll` without probing `wait_async`.
                let proxy = anon_test_file(
                    current_task,
                    Box::new(ProxyFileOps(file.clone())),
                    OpenFlags::RDWR,
                );
                assert_eq!(proxy.supports_epoll(), expected);
                assert_eq!(probe.wait_async_calls.load(Ordering::Relaxed), 0);

                // `Deref` (`Arc<T: CloseFreeSafe>`) forwards `supports_epoll` without probing.
                let arc_probe = Arc::new(ProbeEpollFile {
                    supports_epoll: expected,
                    wait_async_calls: AtomicUsize::new(0),
                });
                let arc_file =
                    anon_test_file(current_task, Box::new(Arc::clone(&arc_probe)), OpenFlags::RDWR);
                assert_eq!(arc_file.supports_epoll(), expected);
                assert_eq!(arc_probe.wait_async_calls.load(Ordering::Relaxed), 0);
            }

            // `EPOLL_CTL_DEL` on an unregistered pollable file with declared `supports_epoll`
            // returns `ENOENT` without invoking `wait_async`.
            let epfd = sys_epoll_create1(current_task, 0).unwrap();
            let pollable_file = ProbeEpollFile::new_file(current_task, true);
            let pollable_fd =
                current_task.add_file(Arc::clone(&pollable_file), FdFlags::empty()).unwrap();
            assert_eq!(
                sys_epoll_ctl(
                    current_task,
                    epfd,
                    EPOLL_CTL_DEL,
                    pollable_fd,
                    UserRef::<EpollEvent>::default(),
                ),
                error!(ENOENT)
            );
            let pollable_probe = pollable_file.downcast_file::<ProbeEpollFile>().unwrap();
            assert_eq!(pollable_probe.wait_async_calls.load(Ordering::Relaxed), 0);

            // Non-pollable files reject `ADD`/`MOD`/`DEL` with `EPERM` without invoking
            // `wait_async`.
            let non_pollable_file = ProbeEpollFile::new_file(current_task, false);
            let non_pollable_fd =
                current_task.add_file(Arc::clone(&non_pollable_file), FdFlags::empty()).unwrap();
            let addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let event_ref = UserRef::<EpollEvent>::new(addr);
            current_task.write_object(event_ref, &EpollEvent::new(FdEvents::POLLIN, 1)).unwrap();
            for op in [EPOLL_CTL_ADD, EPOLL_CTL_MOD, EPOLL_CTL_DEL] {
                assert_eq!(
                    sys_epoll_ctl(current_task, epfd, op, non_pollable_fd, event_ref),
                    error!(EPERM)
                );
            }
            let non_pollable_probe = non_pollable_file.downcast_file::<ProbeEpollFile>().unwrap();
            assert_eq!(non_pollable_probe.wait_async_calls.load(Ordering::Relaxed), 0);
        })
        .await;
    }
}
