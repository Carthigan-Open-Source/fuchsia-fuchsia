// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::task::{
    CurrentTask, EventHandler, Pid, ProcessEntryRef, SignalHandler, SignalHandlerInner,
    ThreadGroup, WaitCanceler, Waiter,
};
use crate::vfs::{
    Anon, FileHandle, FileObject, FileOps, fileops_impl_dataless, fileops_impl_nonseekable,
    fileops_impl_noop_sync,
};
use fuchsia_async as fasync;
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{error, from_status_like_fdio};

pub struct PidFdFileObject {
    /// The process represented by this file.
    pid: Pid,

    /// Receives a notification when the tracked process terminates.
    ///
    /// The peer is held by the task monitoring the process, which drops it once the process has
    /// been fully released. Dropping this endpoint in turn tells that task to stop monitoring.
    ///
    /// `None` if the process was already terminated when the pidfd was created.
    terminated_event: Option<zx::EventPair>,
}

impl PidFdFileObject {
    /// Process identifier ([`Pid`]) tracked by this [`PidFdFileObject`].
    pub fn pid(&self) -> &Pid {
        &self.pid
    }

    fn get_signals_from_events(events: FdEvents) -> zx::Signals {
        if events.contains(FdEvents::POLLIN) {
            zx::Signals::EVENTPAIR_PEER_CLOSED
        } else {
            zx::Signals::NONE
        }
    }

    fn get_events_from_signals(signals: zx::Signals) -> FdEvents {
        let mut events = FdEvents::empty();

        if signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED) {
            events |= FdEvents::POLLIN;
        }

        events
    }
}

/// Returns an event that is signalled with `EVENTPAIR_PEER_CLOSED` when the current memory manager
/// of the process identified by `pid` is dropped.
///
/// Returns `None` if the process no longer has a reachable memory manager.
fn get_memory_manager_drop_event(pid: &Pid) -> Option<zx::EventPair> {
    let Some(ProcessEntryRef::Process(proc)) = pid.get_process() else {
        return None;
    };
    let task = pid.get_task().or_else(|_| proc.read().get_running_task());
    task.ok().and_then(|task| task.mm().ok()).map(|mm| mm.drop_notifier.event())
}

/// Waits until the process identified by `pid` has terminated and all of its resources have been
/// released.
///
/// The memory manager is monitored first.  Once no memory manager remains, the Zircon process is
/// monitored for termination.
async fn wait_for_process_release(
    pid: Pid,
    initial_mm_event: Option<zx::EventPair>,
    zx_process: zx::Process,
) {
    let mut mm_event = initial_mm_event;
    while let Some(event) = mm_event {
        if fasync::OnSignals::new(&event, zx::Signals::EVENTPAIR_PEER_CLOSED).await.is_err() {
            break;
        }

        // The memory manager has been dropped. If the process has a new one, it was replaced by
        // an `execve` and monitoring must continue with the new memory manager.
        mm_event = get_memory_manager_drop_event(&pid);
    }

    let _ = fasync::OnSignals::new(&zx_process, zx::Signals::PROCESS_TERMINATED).await;
}

/// Signals the pidfd holding the peer of `local_event` once the process identified by `pid` has
/// been fully released.
///
/// Stops early if the pidfd is closed first, which drops the peer and asserts
/// `EVENTPAIR_PEER_CLOSED` on `local_event`.
async fn monitor_pidfd(
    pid: Pid,
    initial_mm_event: Option<zx::EventPair>,
    zx_process: zx::Process,
    local_event: zx::EventPair,
) {
    let pidfd_closed =
        std::pin::pin!(fasync::OnSignals::new(&local_event, zx::Signals::EVENTPAIR_PEER_CLOSED));
    let released = std::pin::pin!(wait_for_process_release(pid, initial_mm_event, zx_process));
    let _ = futures::future::select(pidfd_closed, released).await;

    // Returning drops `local_event`, which signals `EVENTPAIR_PEER_CLOSED` on the peer, waking any
    // poller still waiting on the pidfd.
}

/// A duplicated Zircon process handle paired with its leader [`Pid`], ready to create a pidfd once
/// the process is published.
#[derive(Debug)]
pub struct PreparedPidfd {
    pid: Pid,
    zx_process: zx::Process,
}

impl PreparedPidfd {
    /// Duplicates the underlying Zircon process handle for `thread_group` before the process is
    /// published.
    pub fn prepare(thread_group: &ThreadGroup) -> Result<Self, Errno> {
        let zx_process = thread_group
            .process
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .map_err(|status| from_status_like_fdio!(status))?;
        Ok(Self { pid: thread_group.leader.clone(), zx_process })
    }

    /// Creates a pidfd backed by this prepared process handle and starts monitoring it.
    ///
    /// The caller must invoke this only after the process is published in the `PidTable` and its
    /// `MemoryManager` is attached; otherwise memory-manager release monitoring is skipped.
    pub fn create(self, current_task: &CurrentTask, flags: OpenFlags) -> FileHandle {
        // Look up the memory manager here rather than in the monitoring task: the process is known
        // to be alive at this point, whereas it may already have been zombified, and hence have an
        // unreachable memory manager, by the time the task first runs.
        let initial_mm_event = get_memory_manager_drop_event(&self.pid);
        let (local_event, terminated_event) = zx::EventPair::create();
        let monitored_pid = self.pid.clone();

        current_task.kernel().kthreads.spawn_future(
            move || monitor_pidfd(monitored_pid, initial_mm_event, self.zx_process, local_event),
            "pidfd-monitor",
        );

        Anon::new_private_file(
            current_task,
            Box::new(PidFdFileObject { pid: self.pid, terminated_event: Some(terminated_event) }),
            flags,
            "[pidfd]",
        )
    }
}

pub fn new_pidfd(
    current_task: &CurrentTask,
    pid: Pid,
    flags: OpenFlags,
) -> Result<FileHandle, Errno> {
    match pid.get_process() {
        Some(ProcessEntryRef::Process(proc)) => {
            Ok(PreparedPidfd::prepare(&proc)?.create(current_task, flags))
        }
        Some(ProcessEntryRef::Zombie) => Ok(Anon::new_private_file(
            current_task,
            Box::new(PidFdFileObject { pid, terminated_event: None }),
            flags,
            "[pidfd]",
        )),
        None => {
            if pid.get_task().is_ok_and(|task| !task.is_leader()) {
                return error!(EINVAL);
            }
            error!(ESRCH)
        }
    }
}

impl FileOps for PidFdFileObject {
    fileops_impl_nonseekable!();
    fileops_impl_dataless!();
    fileops_impl_noop_sync!();

    fn as_pid(&self, _file: &FileObject) -> Result<Pid, Errno> {
        Ok(self.pid.clone())
    }

    fn supports_epoll(&self) -> bool {
        true
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        let Some(terminated_event) = self.terminated_event.as_ref() else {
            // Already-exited zombie pidfds are immediately readable (`POLLIN`) via `query_events`.
            return Some(WaitCanceler::new_noop());
        };
        let signal_handler = SignalHandler {
            inner: SignalHandlerInner::ZxHandle(PidFdFileObject::get_events_from_signals),
            event_handler: handler,
            err_code: None,
        };
        let canceler = waiter
            .wake_on_zircon_signals(
                terminated_event,
                PidFdFileObject::get_signals_from_events(events),
                signal_handler,
            )
            .unwrap(); // errors cannot happen unless the kernel is out of memory
        Some(WaitCanceler::new_port(canceler))
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        let Some(terminated_event) = &self.terminated_event else {
            return Ok(FdEvents::POLLIN);
        };
        match terminated_event
            .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::ZERO)
            .to_result()
        {
            Err(zx::Status::TIMED_OUT) => Ok(FdEvents::empty()),
            Ok(zx::Signals::EVENTPAIR_PEER_CLOSED) => Ok(FdEvents::POLLIN),
            result => unreachable!("unexpected result: {result:?}"),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::testing::spawn_kernel_and_run;

    #[::fuchsia::test]
    async fn test_prepared_pidfd_drop_without_create() {
        spawn_kernel_and_run(async |current_task| {
            let thread_group = current_task.thread_group();
            let prepared = PreparedPidfd::prepare(thread_group).unwrap();
            assert_eq!(prepared.pid, thread_group.leader);
            drop(prepared);

            // Dropping only releases our duplicate handle; the thread group's handle stays valid.
            assert!(PreparedPidfd::prepare(thread_group).is_ok());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_prepared_pidfd_create() {
        spawn_kernel_and_run(async |current_task| {
            let thread_group = current_task.thread_group();
            let prepared = PreparedPidfd::prepare(thread_group).unwrap();
            let file = prepared.create(current_task, OpenFlags::NONBLOCK);

            let pidfd = file.downcast_file::<PidFdFileObject>().expect("expected PidFdFileObject");
            assert_eq!(pidfd.pid(), &thread_group.leader);
            assert_eq!(file.as_pid().unwrap(), thread_group.leader);
            assert!(file.flags().contains(OpenFlags::NONBLOCK));
            assert_eq!(file.query_events(current_task).unwrap(), FdEvents::empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_zombie_pidfd_supports_epoll() {
        spawn_kernel_and_run(async |current_task| {
            let file = Anon::new_private_file(
                current_task,
                Box::new(PidFdFileObject {
                    pid: current_task.thread_group().leader.clone(),
                    terminated_event: None,
                }),
                OpenFlags::RDONLY,
                "[pidfd]",
            );
            assert!(file.supports_epoll());
            let waiter = Waiter::new();
            let canceler =
                file.wait_async(current_task, &waiter, FdEvents::POLLIN, EventHandler::None);
            assert!(canceler.is_some());
            if let Some(canceler) = canceler {
                canceler.cancel();
            }
            assert_eq!(
                file.query_events(current_task).unwrap(),
                FdEvents::POLLIN | FdEvents::POLLRDNORM
            );
        })
        .await;
    }
}
