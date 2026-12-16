// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::power::SuspendResumeManager;
use crate::task::{
    CurrentTask, EventHandler, SignalHandler, SignalHandlerInner, WaitCanceler, Waiter,
};
use crate::vfs::buffers::{InputBuffer, OutputBuffer};
use crate::vfs::pseudo::simple_file::{SimpleFileNode, parse_unsigned_file, serialize_for_file};
use crate::vfs::{FileObject, FileOps, FsNodeOps, fileops_impl_noop_sync, fileops_impl_seekless};
use starnix_uapi::error;
use starnix_uapi::errors::Errno;
use starnix_uapi::vfs::FdEvents;
use std::sync::Arc;

/// This file allows user space to put the system into a sleep state while taking into account the
/// concurrent arrival of wakeup events.
/// * Reading from it returns the current number of registered wakeup events and it blocks if some
/// wakeup events are being processed when the file is read from.
/// * Writing to it will only succeed if the current number of wakeup events is equal to the written
/// value and, if successful, will make the kernel abort a subsequent transition to a sleep state
// if any wakeup events are reported after the write has returned.
pub struct PowerWakeupCountFile {
    suspend_resume_manager: Arc<SuspendResumeManager>,
    blocking_event: zx::EventPair,
}

impl PowerWakeupCountFile {
    pub fn new_node(suspend_resume_manager: Arc<SuspendResumeManager>) -> impl FsNodeOps {
        SimpleFileNode::new(move |_| Ok(Self::new(suspend_resume_manager.clone())))
    }

    fn new(suspend_resume_manager: Arc<SuspendResumeManager>) -> Self {
        let blocking_event = suspend_resume_manager.duplicate_lock_event();
        Self { suspend_resume_manager, blocking_event }
    }
}

impl FileOps for PowerWakeupCountFile {
    fileops_impl_seekless!();
    fileops_impl_noop_sync!();

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let data = data.read_all()?;
        let expected_count: u64 = parse_unsigned_file(&data)?;
        if self.suspend_resume_manager.lock().total_wakeup_events() != Some(expected_count) {
            return error!(EINVAL);
        }
        Ok(data.len())
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        file.blocking_op(current_task, FdEvents::POLLIN | FdEvents::POLLHUP, None, || {
            let Some(wakeup_count) = self.suspend_resume_manager.lock().total_wakeup_events()
            else {
                return error!(EAGAIN);
            };
            let content = serialize_for_file(wakeup_count);
            data.write_tail(&content, offset)
        })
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
        if events.contains(FdEvents::POLLIN) {
            self.suspend_resume_manager.lock().sync_watched_external_wake_sources();
            let signal_handler = SignalHandler {
                inner: SignalHandlerInner::ZxHandle(|_signals| FdEvents::POLLIN),
                event_handler: handler,
                err_code: None,
            };
            return Some(WaitCanceler::new_port(
                waiter
                    .wake_on_zircon_signals(
                        &self.blocking_event,
                        zx::Signals::USER_0,
                        signal_handler,
                    )
                    .expect("Failed to wait on zircon signals"),
            ));
        }
        Some(WaitCanceler::new_noop())
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        let mut events = FdEvents::POLLOUT;
        if self.suspend_resume_manager.lock().can_suspend() {
            events |= FdEvents::POLLIN;
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{spawn_kernel_and_run, spawn_kernel_and_run_sync};
    use crate::vfs::Anon;
    use crate::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
    use starnix_uapi::errno;
    use starnix_uapi::open_flags::OpenFlags;

    fn read_wakeup_count(file: &FileObject, current_task: &CurrentTask) -> Result<String, Errno> {
        let mut buf = VecOutputBuffer::new(64);
        file.read_at(current_task, 0, &mut buf)?;
        Ok(String::from_utf8(Vec::from(buf)).expect("valid utf8"))
    }

    fn write_wakeup_count(
        file: &FileObject,
        current_task: &CurrentTask,
        value: &str,
    ) -> Result<usize, Errno> {
        let mut buf = VecInputBuffer::new(value.as_bytes());
        file.write_at(current_task, 0, &mut buf)
    }

    #[::fuchsia::test]
    async fn test_wakeup_count_with_watched_external_wake_source() {
        const ACTIVE: zx::Signals = zx::Signals::USER_0;
        const INACTIVE: zx::Signals = zx::Signals::USER_1;

        spawn_kernel_and_run_sync(|current_task| {
            let manager = current_task.kernel().suspend_resume_manager.clone();
            let event = zx::Event::create();
            event.signal(zx::Signals::empty(), INACTIVE).unwrap();

            let watcher = manager
                .register_watched_external_wake_source(
                    event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into_handle(),
                    ACTIVE,
                    INACTIVE,
                    "test-external".to_string(),
                )
                .expect("register watched external wake source");
            let blocking_event = manager.duplicate_lock_event();

            let file = Anon::new_private_file(
                current_task,
                Box::new(PowerWakeupCountFile::new(manager.clone())),
                OpenFlags::RDWR | OpenFlags::NONBLOCK,
                "[wakeup_count]",
            );

            // Initially idle: readable and writable with count 0.
            assert!(
                file.query_events(current_task).expect("query_events").contains(FdEvents::POLLIN)
            );
            assert_eq!(read_wakeup_count(&file, current_task).as_deref(), Ok("0\n"));
            assert!(write_wakeup_count(&file, current_task, "0\n").is_ok());

            // Signal active while the watcher is still unspawned and call `wait_async` before any
            // `can_suspend()` caller so `wait_async`'s own sync path is exercised directly.
            event.signal(INACTIVE, ACTIVE).unwrap();
            let waiter = Waiter::new();
            let canceler = file
                .wait_async(current_task, &waiter, FdEvents::POLLIN, EventHandler::None)
                .expect("wait_async");
            assert!(
                blocking_event
                    .wait_one(zx::Signals::EVENT_SIGNALED, zx::MonotonicInstant::INFINITE_PAST)
                    .is_ok()
            );
            assert_eq!(
                waiter.wait_until(current_task, zx::MonotonicInstant::INFINITE_PAST),
                Err(errno!(ETIMEDOUT))
            );

            assert!(
                !file.query_events(current_task).expect("query_events").contains(FdEvents::POLLIN)
            );
            assert_eq!(read_wakeup_count(&file, current_task), Err(errno!(EAGAIN)));
            assert_eq!(write_wakeup_count(&file, current_task, "0\n"), Err(errno!(EINVAL)));

            // Transition back to inactive, then spawn the watcher: waiter wakes and count bumps.
            event.signal(ACTIVE, INACTIVE).unwrap();
            current_task.kernel().kthreads.spawn_future(
                move || async move {
                    watcher.await;
                },
                "test_external_wake_source_watcher",
            );
            waiter.wait_until(current_task, zx::MonotonicInstant::INFINITE).expect("wait_until");
            canceler.cancel();

            assert!(
                file.query_events(current_task).expect("query_events").contains(FdEvents::POLLIN)
            );
            assert_eq!(read_wakeup_count(&file, current_task).as_deref(), Ok("1\n"));
            assert_eq!(write_wakeup_count(&file, current_task, "0\n"), Err(errno!(EINVAL)));
            assert!(write_wakeup_count(&file, current_task, "1\n").is_ok());

            manager.unregister_external_wake_source_local(event.koid().unwrap());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_wakeup_count_supports_epoll_without_pollin() {
        spawn_kernel_and_run(async |current_task| {
            let manager = current_task.kernel().suspend_resume_manager.clone();
            let blocking_event = manager.duplicate_lock_event();
            let file = Anon::new_private_file(
                current_task,
                Box::new(PowerWakeupCountFile { suspend_resume_manager: manager, blocking_event }),
                OpenFlags::RDWR,
                "[wakeup_count]",
            );
            assert!(file.supports_epoll());
            let waiter = Waiter::new();
            let canceler =
                file.wait_async(current_task, &waiter, FdEvents::POLLOUT, EventHandler::None);
            assert!(canceler.is_some());
            if let Some(canceler) = canceler {
                canceler.cancel();
            }
        })
        .await;
    }
}
