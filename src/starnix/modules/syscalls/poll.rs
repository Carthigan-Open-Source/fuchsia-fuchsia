// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_core::mm::MemoryAccessorExt;
use starnix_core::task::{CurrentTask, ReadyItem, ReadyItemKey};
use starnix_core::time::TimeSpecPtr;
#[cfg(target_arch = "x86_64")]
use starnix_core::time::TimeValPtr;
use starnix_core::vfs::FdNumber;
use starnix_core::vfs::syscalls::{
    FileWaiter, deadline_after_timespec, deadline_has_passed, finish_wait_without_waiter, poll,
};
use starnix_types::time::{
    duration_from_poll_timeout, duration_from_timespec, timespec_from_duration,
};
use starnix_uapi::errors::{EINTR, Errno};
use starnix_uapi::personality::PersonalityFlags;
use starnix_uapi::signals::SigSet;
use starnix_uapi::user_address::UserRef;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    __kernel_fd_set, POLLERR, POLLHUP, POLLIN, POLLOUT, POLLPRI, POLLRDBAND, POLLRDNORM,
    POLLWRBAND, POLLWRNORM, error, pollfd, pselect6_sigmask, sigset_t,
};

const SELECT_BITS_PER_BYTE: usize = 8;

fn select_sizeof<T>(_: &T) -> usize {
    SELECT_BITS_PER_BYTE * std::mem::size_of::<T>()
}

fn is_fd_set(set: &__kernel_fd_set, fd: usize) -> bool {
    let index = fd / select_sizeof(&set.fds_bits[0]);
    let remainder = fd % select_sizeof(&set.fds_bits[0]);
    set.fds_bits[index] & (1 << remainder) > 0
}

fn add_fd_to_set(set: &mut __kernel_fd_set, fd: usize) {
    let index = fd / select_sizeof(&set.fds_bits[0]);
    let remainder = fd % select_sizeof(&set.fds_bits[0]);
    set.fds_bits[index] |= 1 << remainder;
}

fn requested_select_events(
    sets: &[(FdEvents, &__kernel_fd_set, &mut __kernel_fd_set)],
    fd: usize,
) -> FdEvents {
    let mut aggregated_events = FdEvents::empty();
    for (events, fds, _) in sets.iter() {
        if is_fd_set(fds, fd) {
            aggregated_events |= *events;
        }
    }
    aggregated_events
}

fn add_ready_fd_to_select_sets(
    sets: &mut [(FdEvents, &__kernel_fd_set, &mut __kernel_fd_set)],
    fd: usize,
    ready_events: FdEvents,
) -> i32 {
    let mut num_fds = 0;
    for (events, fds, fds_out) in sets.iter_mut() {
        if events.intersects(ready_events) && is_fd_set(fds, fd) {
            add_fd_to_set(fds_out, fd);
            num_fds += 1;
        }
    }
    num_fds
}

fn select(
    current_task: &mut CurrentTask,
    nfds: u32,
    readfds_addr: UserRef<__kernel_fd_set>,
    writefds_addr: UserRef<__kernel_fd_set>,
    exceptfds_addr: UserRef<__kernel_fd_set>,
    deadline: zx::MonotonicInstant,
    sigmask_addr: UserRef<pselect6_sigmask>,
) -> Result<i32, Errno> {
    let read_fd_set = |addr: UserRef<__kernel_fd_set>| {
        if addr.is_null() { Ok(Default::default()) } else { current_task.read_object(addr) }
    };

    if nfds as usize > SELECT_BITS_PER_BYTE * std::mem::size_of::<__kernel_fd_set>() {
        return error!(EINVAL);
    }

    let read_events =
        FdEvents::from_bits_truncate(POLLRDNORM | POLLRDBAND | POLLIN | POLLHUP | POLLERR);
    let write_events = FdEvents::from_bits_truncate(POLLWRBAND | POLLWRNORM | POLLOUT | POLLERR);
    let except_events = FdEvents::from_bits_truncate(POLLPRI);

    let readfds = read_fd_set(readfds_addr)?;
    let writefds = read_fd_set(writefds_addr)?;
    let exceptfds = read_fd_set(exceptfds_addr)?;

    let mut readfds_out: __kernel_fd_set = Default::default();
    let mut writefds_out: __kernel_fd_set = Default::default();
    let mut exceptfds_out: __kernel_fd_set = Default::default();
    let mut sets = [
        (read_events, &readfds, &mut readfds_out),
        (write_events, &writefds, &mut writefds_out),
        (except_events, &exceptfds, &mut exceptfds_out),
    ];
    let read_signal_mask = |current_task: &CurrentTask| -> Result<Option<SigSet>, Errno> {
        if sigmask_addr.is_null() {
            return Ok(None);
        }
        let sigmask = current_task.read_object(sigmask_addr)?;
        let mask = if sigmask.ss.is_null() {
            current_task.read().signal_mask()
        } else {
            if sigmask.ss_len < std::mem::size_of::<sigset_t>() {
                return error!(EINVAL);
            }
            current_task.read_object(sigmask.ss.into())?
        };
        Ok(Some(mask))
    };

    // Like Linux, only register for notifications if the call may block.
    let num_fds = match select_without_waiting(current_task, nfds, &mut sets)? {
        Some(num_fds) if num_fds > 0 || deadline_has_passed(deadline) => {
            let mask = read_signal_mask(current_task)?;
            if num_fds == 0 {
                finish_wait_without_waiter(current_task, mask)?;
            }
            num_fds
        }
        _ => {
            let waiter = FileWaiter::<FdNumber>::default();
            for fd in 0..nfds {
                let aggregated_events = requested_select_events(&sets, fd as usize);
                if !aggregated_events.is_empty() {
                    let fd = FdNumber::from_raw(fd as i32);
                    let file = current_task.get_file(fd)?;
                    waiter.add(current_task, fd, Some(&file), aggregated_events)?;
                }
            }
            let mask = read_signal_mask(current_task)?;
            waiter.wait(current_task, mask, deadline)?;
            let mut ready_items = waiter.ready_items.lock();
            let mut num_fds = 0;
            for ReadyItem { key: ready_key, events: ready_events } in ready_items.drain(..) {
                let ReadyItemKey::FdNumber(ready_key) = ready_key else {
                    panic!("unexpected ReadyItemKey: {ready_key:?}");
                };
                num_fds +=
                    add_ready_fd_to_select_sets(&mut sets, ready_key.raw() as usize, ready_events);
            }
            num_fds
        }
    };

    let write_fd_set =
        |addr: UserRef<__kernel_fd_set>, value: __kernel_fd_set| -> Result<(), Errno> {
            if !addr.is_null() {
                current_task.write_object(addr, &value)?;
            }
            Ok(())
        };
    write_fd_set(readfds_addr, readfds_out)?;
    write_fd_set(writefds_addr, writefds_out)?;
    write_fd_set(exceptfds_addr, exceptfds_out)?;
    Ok(num_fds)
}

/// Queries the files monitored by select(2), without creating a waiter.
///
/// Populates the output `fd_set`s in `sets` and returns the number of ready descriptors, or `None`
/// (with the output `fd_set`s cleared) if a file must be waited on before `query_events` reports
/// its readiness.
fn select_without_waiting(
    current_task: &CurrentTask,
    nfds: u32,
    sets: &mut [(FdEvents, &__kernel_fd_set, &mut __kernel_fd_set)],
) -> Result<Option<i32>, Errno> {
    let mut num_fds = 0;
    for fd in 0..nfds {
        let fd_index = fd as usize;
        let aggregated_events = requested_select_events(sets, fd_index);
        if aggregated_events.is_empty() {
            continue;
        }
        let file = current_task.get_file(FdNumber::from_raw(fd as i32))?;
        if !file.can_query_events_without_wait() {
            for (_, _, fds_out) in sets.iter_mut() {
                **fds_out = Default::default();
            }
            return Ok(None);
        }
        let ready_events = file.query_events(current_task)? & aggregated_events;
        if !ready_events.is_empty() {
            num_fds += add_ready_fd_to_select_sets(sets, fd_index, ready_events);
        }
    }
    Ok(Some(num_fds))
}

pub fn sys_pselect6(
    current_task: &mut CurrentTask,
    nfds: u32,
    readfds_addr: UserRef<__kernel_fd_set>,
    writefds_addr: UserRef<__kernel_fd_set>,
    exceptfds_addr: UserRef<__kernel_fd_set>,
    timeout_addr: TimeSpecPtr,
    sigmask_addr: UserRef<pselect6_sigmask>,
) -> Result<i32, Errno> {
    let deadline = deadline_after_timespec(current_task, timeout_addr)?;

    let num_fds = select(
        current_task,
        nfds,
        readfds_addr,
        writefds_addr,
        exceptfds_addr,
        deadline,
        sigmask_addr,
    )?;

    if !timeout_addr.is_null()
        && !current_task.read().personality.contains(PersonalityFlags::STICKY_TIMEOUTS)
    {
        let now = zx::MonotonicInstant::get();
        let remaining = std::cmp::max(deadline - now, zx::MonotonicDuration::from_seconds(0));
        current_task.write_object(timeout_addr, &timespec_from_duration(remaining))?;
    }

    Ok(num_fds)
}

#[cfg(target_arch = "x86_64")]
pub fn sys_select(
    current_task: &mut CurrentTask,
    nfds: u32,
    readfds_addr: UserRef<__kernel_fd_set>,
    writefds_addr: UserRef<__kernel_fd_set>,
    exceptfds_addr: UserRef<__kernel_fd_set>,
    timeout_addr: TimeValPtr,
) -> Result<i32, Errno> {
    let start_time = zx::MonotonicInstant::get();

    let deadline = if timeout_addr.is_null() {
        zx::MonotonicInstant::INFINITE
    } else {
        let timeval = current_task.read_object(timeout_addr)?;
        start_time + starnix_types::time::duration_from_timeval(timeval)?
    };

    let num_fds = select(
        current_task,
        nfds,
        readfds_addr,
        writefds_addr,
        exceptfds_addr,
        deadline,
        UserRef::<pselect6_sigmask>::default(),
    )?;

    if !timeout_addr.is_null()
        && !current_task.read().personality.contains(PersonalityFlags::STICKY_TIMEOUTS)
    {
        let now = zx::MonotonicInstant::get();
        let remaining = std::cmp::max(deadline - now, zx::MonotonicDuration::from_seconds(0));
        current_task
            .write_object(timeout_addr, &starnix_types::time::timeval_from_duration(remaining))?;
    }

    Ok(num_fds)
}

/// Calls `poll` and arranges for an interrupted call to be restarted unless a signal handler runs.
///
/// Reporting EINTR directly would surface interruptions that userspace never asked about, as `poll`
/// cannot tell whether the signal that interrupted it was delivered at all.
#[cfg(target_arch = "x86_64")]
fn poll_with_restart(
    current_task: &mut CurrentTask,
    user_fds: UserRef<pollfd>,
    num_fds: i32,
    deadline: zx::MonotonicInstant,
) -> Result<usize, Errno> {
    match poll(current_task, user_fds, num_fds, None, deadline) {
        Err(err) if err == EINTR => {
            // Restart through `restart_syscall` rather than through the original syscall, so that
            // the wait resumes with the absolute deadline instead of restarting its relative
            // timeout from scratch.
            current_task.set_syscall_restart_func(move |current_task| {
                poll_with_restart(current_task, user_fds, num_fds, deadline)
            });
            error!(ERESTART_RESTARTBLOCK)
        }
        result => result,
    }
}

#[cfg(target_arch = "x86_64")]
pub fn sys_poll(
    current_task: &mut CurrentTask,
    user_fds: UserRef<pollfd>,
    num_fds: i32,
    timeout: i32,
) -> Result<usize, Errno> {
    let deadline = zx::MonotonicInstant::after(duration_from_poll_timeout(timeout)?);
    poll_with_restart(current_task, user_fds, num_fds, deadline)
}

pub fn sys_ppoll(
    current_task: &mut CurrentTask,
    user_fds: UserRef<pollfd>,
    num_fds: i32,
    user_timespec: TimeSpecPtr,
    user_mask: UserRef<SigSet>,
    sigset_size: usize,
) -> Result<usize, Errno> {
    let start_time = zx::MonotonicInstant::get();

    let timeout = if user_timespec.is_null() {
        // Passing -1 to poll is equivalent to an infinite timeout.
        -1
    } else {
        let ts = current_task.read_object(user_timespec)?;
        duration_from_timespec::<zx::MonotonicTimeline>(ts)?.into_millis() as i32
    };

    let deadline = start_time + duration_from_poll_timeout(timeout)?;

    let mask = if !user_mask.is_null() {
        if sigset_size != std::mem::size_of::<SigSet>() {
            return error!(EINVAL);
        }
        let mask = current_task.read_object(user_mask)?;
        Some(mask)
    } else {
        None
    };

    let poll_result = poll(current_task, user_fds, num_fds, mask, deadline);

    if !user_timespec.is_null() {
        let now = zx::MonotonicInstant::get();
        let remaining = std::cmp::max(deadline - now, zx::MonotonicDuration::from_seconds(0));
        let remaining_timespec = timespec_from_duration(remaining);

        if current_task.write_object(user_timespec, &remaining_timespec).is_err() {
            // From gVisor: "ppoll is normally restartable if interrupted by something other
            // than a signal handled by the application (i.e. returns ERESTARTNOHAND).
            // However, if [copy out] failed, then the restarted ppoll would use the wrong
            // timeout, so the error should be left as EINTR."

            // Here the [copy out] failed, return the poll result unchanged.
            return poll_result;
        }
    }

    // Restart ppoll if interrupted.
    match poll_result {
        Err(e) if e == EINTR => {
            error!(ERESTARTNOHAND)
        }
        poll_result => poll_result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starnix_core::mm::PAGE_SIZE;
    use starnix_core::task::{EventHandler, WaitCanceler, Waiter};
    use starnix_core::testing::{map_memory, spawn_kernel_and_run};
    use starnix_core::vfs::{
        Anon, FdFlags, FileHandle, FileObject, FileOps, fileops_impl_dataless,
        fileops_impl_nonseekable, fileops_impl_noop_sync,
    };
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::user_address::UserAddress;

    struct TestPollFile {
        can_query_without_wait: bool,
        events_before_wait: FdEvents,
        events_after_wait: FdEvents,
        enqueued_wait_events: Vec<FdEvents>,
        waited: std::sync::atomic::AtomicBool,
    }

    impl TestPollFile {
        fn new_file(
            current_task: &CurrentTask,
            can_query_without_wait: bool,
            events_before_wait: FdEvents,
            events_after_wait: FdEvents,
        ) -> FileHandle {
            Anon::new_private_file(
                current_task,
                Box::new(Self {
                    can_query_without_wait,
                    events_before_wait,
                    events_after_wait,
                    enqueued_wait_events: Vec::new(),
                    waited: std::sync::atomic::AtomicBool::new(false),
                }),
                OpenFlags::RDWR,
                "[test_poll]",
            )
        }

        fn new_file_with_wait_events(
            current_task: &CurrentTask,
            enqueued_wait_events: Vec<FdEvents>,
            events_after_wait: FdEvents,
        ) -> FileHandle {
            Anon::new_private_file(
                current_task,
                Box::new(Self {
                    can_query_without_wait: false,
                    events_before_wait: FdEvents::empty(),
                    events_after_wait,
                    enqueued_wait_events,
                    waited: std::sync::atomic::AtomicBool::new(false),
                }),
                OpenFlags::RDWR,
                "[test_poll]",
            )
        }
    }

    impl FileOps for TestPollFile {
        fileops_impl_nonseekable!();
        fileops_impl_dataless!();
        fileops_impl_noop_sync!();

        fn wait_async(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
            _waiter: &Waiter,
            _events: FdEvents,
            handler: EventHandler,
        ) -> Option<WaitCanceler> {
            self.waited.store(true, std::sync::atomic::Ordering::Relaxed);
            for events in &self.enqueued_wait_events {
                handler.clone().handle(*events);
            }
            None
        }

        fn query_events(
            &self,
            _file: &FileObject,
            _current_task: &CurrentTask,
        ) -> Result<FdEvents, Errno> {
            if self.waited.load(std::sync::atomic::Ordering::Relaxed) {
                Ok(self.events_after_wait)
            } else {
                Ok(self.events_before_wait)
            }
        }

        fn can_query_events_without_wait(&self) -> bool {
            self.can_query_without_wait
        }
    }

    #[::fuchsia::test]
    async fn test_poll_and_select_mixed_can_query_events_without_wait() {
        spawn_kernel_and_run(async |current_task| {
            let addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            // In `poll`: an earlier fd that is only ready during `poll_without_waiting`, an
            // invalid fd that sets `POLLNVAL`, a persistently ready fd, and a later fd with
            // `can_query_events_without_wait() == false` that only becomes ready after
            // `wait_async`. `poll_without_waiting` must roll back the earlier `revents` before
            // falling back to `FileWaiter`.
            let transient_fd = current_task
                .add_file(
                    TestPollFile::new_file(current_task, true, FdEvents::POLLIN, FdEvents::empty()),
                    FdFlags::empty(),
                )
                .unwrap();
            let persistent_fd = current_task
                .add_file(
                    TestPollFile::new_file(
                        current_task,
                        true,
                        FdEvents::POLLOUT,
                        FdEvents::POLLOUT,
                    ),
                    FdFlags::empty(),
                )
                .unwrap();
            let wait_required_fd = current_task
                .add_file(
                    TestPollFile::new_file(
                        current_task,
                        false,
                        FdEvents::empty(),
                        FdEvents::POLLIN,
                    ),
                    FdFlags::empty(),
                )
                .unwrap();

            let user_pollfds = UserRef::<pollfd>::new(addr);
            let pollfds_in = [
                pollfd { fd: transient_fd.raw(), events: POLLIN as i16, revents: 0 },
                pollfd { fd: 99, events: POLLIN as i16, revents: 0 },
                pollfd { fd: persistent_fd.raw(), events: POLLOUT as i16, revents: 0 },
                pollfd { fd: wait_required_fd.raw(), events: POLLIN as i16, revents: 0 },
            ];
            current_task.write_objects(user_pollfds, &pollfds_in).unwrap();

            let num_ready = poll(
                current_task,
                user_pollfds,
                pollfds_in.len() as i32,
                None,
                zx::MonotonicInstant::INFINITE,
            )
            .unwrap();
            assert_eq!(num_ready, 3);
            let pollfds_out: [pollfd; 4] = current_task.read_object(UserRef::new(addr)).unwrap();
            assert_eq!(pollfds_out[0].revents, 0);
            assert_eq!(pollfds_out[1].revents, starnix_uapi::POLLNVAL as i16);
            assert_eq!(pollfds_out[2].revents, POLLOUT as i16);
            assert_eq!(pollfds_out[3].revents, POLLIN as i16);

            // In `select`: the same mix must clear the output `fd_set` bits populated before
            // encountering the descriptor with `can_query_events_without_wait() == false`, and
            // then fall back to `FileWaiter`.
            let transient_select_fd = current_task
                .add_file(
                    TestPollFile::new_file(current_task, true, FdEvents::POLLIN, FdEvents::empty()),
                    FdFlags::empty(),
                )
                .unwrap();
            let persistent_select_fd = current_task
                .add_file(
                    TestPollFile::new_file(
                        current_task,
                        true,
                        FdEvents::POLLOUT,
                        FdEvents::POLLOUT,
                    ),
                    FdFlags::empty(),
                )
                .unwrap();
            let wait_required_select_fd = current_task
                .add_file(
                    TestPollFile::new_file(
                        current_task,
                        false,
                        FdEvents::empty(),
                        FdEvents::POLLIN,
                    ),
                    FdFlags::empty(),
                )
                .unwrap();

            let mut readfds: __kernel_fd_set = Default::default();
            add_fd_to_set(&mut readfds, transient_select_fd.raw() as usize);
            add_fd_to_set(&mut readfds, wait_required_select_fd.raw() as usize);
            let mut writefds: __kernel_fd_set = Default::default();
            add_fd_to_set(&mut writefds, persistent_select_fd.raw() as usize);

            let readfds_addr = UserRef::<__kernel_fd_set>::new(addr);
            let writefds_addr = readfds_addr.next().unwrap();
            current_task.write_object(readfds_addr, &readfds).unwrap();
            current_task.write_object(writefds_addr, &writefds).unwrap();

            let nfds = (wait_required_select_fd.raw() + 1) as u32;
            let num_fds = select(
                current_task,
                nfds,
                readfds_addr,
                writefds_addr,
                UserRef::default(),
                zx::MonotonicInstant::INFINITE,
                UserRef::default(),
            )
            .unwrap();
            assert_eq!(num_fds, 2);
            let readfds_out = current_task.read_object(readfds_addr).unwrap();
            let writefds_out = current_task.read_object(writefds_addr).unwrap();
            assert!(!is_fd_set(&readfds_out, transient_select_fd.raw() as usize));
            assert!(is_fd_set(&readfds_out, wait_required_select_fd.raw() as usize));
            assert!(is_fd_set(&writefds_out, persistent_select_fd.raw() as usize));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_poll_duplicate_ready_events() {
        spawn_kernel_and_run(async |current_task| {
            let addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

            // Enqueues POLLOUT from `wait_async` and POLLIN from `query_events` for the same key.
            let union_fd = current_task
                .add_file(
                    TestPollFile::new_file_with_wait_events(
                        current_task,
                        vec![FdEvents::POLLOUT],
                        FdEvents::POLLIN,
                    ),
                    FdFlags::empty(),
                )
                .unwrap();

            // Enqueues POLLIN followed by an unsought POLLOUT where `return_events == 0`, which
            // must not clear the earlier POLLIN bit.
            let trailing_empty_fd = current_task
                .add_file(
                    TestPollFile::new_file_with_wait_events(
                        current_task,
                        vec![FdEvents::POLLIN, FdEvents::POLLOUT],
                        FdEvents::empty(),
                    ),
                    FdFlags::empty(),
                )
                .unwrap();

            // Enqueues only an unsought POLLOUT where `return_events == 0`, which must leave
            // `revents` at 0 and not increment `num_ready`.
            let empty_only_fd = current_task
                .add_file(
                    TestPollFile::new_file_with_wait_events(
                        current_task,
                        vec![FdEvents::POLLOUT],
                        FdEvents::empty(),
                    ),
                    FdFlags::empty(),
                )
                .unwrap();

            // Enqueues three identical POLLIN items for the same descriptor, which must count once.
            let repeated_fd = current_task
                .add_file(
                    TestPollFile::new_file_with_wait_events(
                        current_task,
                        vec![FdEvents::POLLIN, FdEvents::POLLIN],
                        FdEvents::POLLIN,
                    ),
                    FdFlags::empty(),
                )
                .unwrap();

            let user_pollfds = UserRef::<pollfd>::new(addr);
            let pollfds_in = [
                pollfd { fd: union_fd.raw(), events: (POLLIN | POLLOUT) as i16, revents: 0 },
                pollfd { fd: trailing_empty_fd.raw(), events: POLLIN as i16, revents: 0 },
                pollfd { fd: empty_only_fd.raw(), events: POLLIN as i16, revents: 0 },
                pollfd { fd: repeated_fd.raw(), events: POLLIN as i16, revents: 0 },
            ];
            current_task.write_objects(user_pollfds, &pollfds_in).unwrap();

            let num_ready = poll(
                current_task,
                user_pollfds,
                pollfds_in.len() as i32,
                None,
                zx::MonotonicInstant::INFINITE,
            )
            .unwrap();
            assert_eq!(num_ready, 3);

            let pollfds_out: [pollfd; 4] = current_task.read_object(UserRef::new(addr)).unwrap();
            assert_eq!(pollfds_out[0].revents, (POLLIN | POLLOUT) as i16);
            assert_eq!(pollfds_out[1].revents, POLLIN as i16);
            assert_eq!(pollfds_out[2].revents, 0);
            assert_eq!(pollfds_out[3].revents, POLLIN as i16);
        })
        .await;
    }
}
