// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::task::{CurrentTask, EventHandler, WaitCanceler, WaitQueue, Waiter};
use crate::vfs::buffers::{InputBuffer, InputBufferExt as _, OutputBuffer};
use crate::vfs::{
    Anon, FileHandle, FileObject, FileOps, fileops_impl_nonseekable, fileops_impl_noop_sync,
};
use starnix_sync::{EventFdInnerLock, LockDepMutex};
use starnix_uapi::error;
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::vfs::FdEvents;

const DATA_SIZE: usize = 8;

pub enum EventFdType {
    Counter,
    Semaphore,
}

/// The eventfd file object has two modes of operation:
/// 1) Counter: Write adds to the value and read returns the value while setting it to zero.
/// 2) Semaphore: Write adds one to the counter and read decrements it and returns 1.
/// In both cases, if the value is 0, the read blocks or returns EAGAIN.
/// See https://man7.org/linux/man-pages/man2/eventfd.2.html

pub struct EventFdFileObject {
    inner: LockDepMutex<u64, EventFdInnerLock>,
    eventfd_type: EventFdType,
    wait_queue: WaitQueue,
}

pub fn new_eventfd(
    current_task: &CurrentTask,
    value: u32,
    eventfd_type: EventFdType,
    blocking: bool,
) -> FileHandle {
    let open_flags = if blocking { OpenFlags::RDWR } else { OpenFlags::RDWR | OpenFlags::NONBLOCK };
    Anon::new_private_file(
        current_task,
        Box::new(EventFdFileObject {
            inner: LockDepMutex::new(value.into()),
            eventfd_type,
            wait_queue: WaitQueue::default(),
        }),
        open_flags,
        "[eventfd]",
    )
}

impl EventFdFileObject {
    /// Adds `add_value` to the eventfd counter, saturating at `u64::MAX` on overflow,
    /// and notifies waiters without requiring a [`CurrentTask`].
    pub fn signal(&self, add_value: u64) {
        let events = {
            let mut inner = self.inner.lock();
            *inner = inner.saturating_add(add_value);
            if *inner == u64::MAX {
                FdEvents::POLLIN | FdEvents::POLLERR
            } else if *inner > 0 {
                FdEvents::POLLIN
            } else {
                FdEvents::empty()
            }
        };
        if !events.is_empty() {
            self.wait_queue.notify_fd_events(events);
        }
    }
}

impl FileOps for EventFdFileObject {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();

    fn write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        file.blocking_op(current_task, FdEvents::POLLOUT | FdEvents::POLLHUP, None, || {
            if data.available() != DATA_SIZE {
                return error!(EINVAL);
            }
            let written_data = data.read_to_array::<DATA_SIZE>()?;
            let add_value = u64::from_ne_bytes(written_data);
            if add_value == u64::MAX {
                return error!(EINVAL);
            }

            let should_notify = {
                let mut inner = self.inner.lock();
                if u64::MAX - *inner <= add_value {
                    return error!(EAGAIN);
                }
                *inner += add_value;
                *inner > 0
            };
            if should_notify {
                self.wait_queue.notify_fd_events(FdEvents::POLLIN);
            }
            Ok(DATA_SIZE)
        })
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        file.blocking_op(current_task, FdEvents::POLLIN | FdEvents::POLLHUP, None, || {
            if data.available() < DATA_SIZE {
                return error!(EINVAL);
            }

            let return_value = {
                let mut inner = self.inner.lock();
                if *inner == 0 {
                    return error!(EAGAIN);
                }

                match self.eventfd_type {
                    EventFdType::Counter => {
                        let start_value = *inner;
                        *inner = 0;
                        start_value
                    }
                    EventFdType::Semaphore => {
                        *inner -= 1;
                        1
                    }
                }
            };
            data.write_all(&return_value.to_ne_bytes())?;
            self.wait_queue.notify_fd_events(FdEvents::POLLOUT);

            Ok(DATA_SIZE)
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
        Some(self.wait_queue.wait_async_fd_events(waiter, events, handler))
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        let inner = self.inner.lock();
        // TODO check for HUP events
        let mut events = FdEvents::empty();
        if *inner > 0 {
            events |= FdEvents::POLLIN;
        }
        if *inner == u64::MAX {
            events |= FdEvents::POLLERR;
        }
        if *inner < u64::MAX - 1 {
            events |= FdEvents::POLLOUT;
        }
        Ok(events)
    }

    fn can_query_events_without_wait(&self) -> bool {
        // `wait_async` only registers on the eventfd's wait queue.
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::spawn_kernel_and_run;
    use crate::vfs::buffers::{VecInputBuffer, VecOutputBuffer};

    #[::fuchsia::test]
    async fn test_eventfd_signal_saturates_while_write_returns_eagain() {
        spawn_kernel_and_run(async |current_task| {
            let file = new_eventfd(current_task, 0, EventFdType::Counter, false);
            let eventfd = file.downcast_file::<EventFdFileObject>().expect("eventfd");

            // Bring the counter to the maximum writable value (`u64::MAX - 1`).
            let max_writable = u64::MAX - 1;
            let mut in_buf = VecInputBuffer::new(&max_writable.to_ne_bytes());
            assert_eq!(file.write(current_task, &mut in_buf).expect("initial write"), DATA_SIZE);
            assert_eq!(
                file.query_events(current_task).expect("query_events"),
                FdEvents::POLLIN | FdEvents::POLLRDNORM
            );

            // A zero write is allowed at `u64::MAX - 1`, while adding 1 returns `EAGAIN`.
            let mut zero_buf = VecInputBuffer::new(&0u64.to_ne_bytes());
            assert_eq!(
                file.write(current_task, &mut zero_buf).expect("zero write at max writable"),
                DATA_SIZE
            );
            let mut one_buf = VecInputBuffer::new(&1u64.to_ne_bytes());
            assert_eq!(file.write(current_task, &mut one_buf), error!(EAGAIN));

            // Kernel-internal `signal` saturates at `u64::MAX` and notifies `POLLIN | POLLERR`.
            let waiter = Waiter::new();
            let _canceler =
                file.wait_async(current_task, &waiter, FdEvents::POLLERR, EventHandler::None);
            eventfd.signal(10);
            assert_eq!(
                waiter.wait_until(current_task, zx::MonotonicInstant::INFINITE_PAST),
                Ok(())
            );
            eventfd.signal(1);
            assert_eq!(
                file.query_events(current_task).expect("query_events"),
                FdEvents::POLLIN | FdEvents::POLLERR | FdEvents::POLLRDNORM
            );

            // While saturated at `u64::MAX`, both `write(0)` and `write(1)` return `EAGAIN`,
            // and `write(u64::MAX)` returns `EINVAL`.
            let mut sat_zero_buf = VecInputBuffer::new(&0u64.to_ne_bytes());
            assert_eq!(file.write(current_task, &mut sat_zero_buf), error!(EAGAIN));
            let mut sat_one_buf = VecInputBuffer::new(&1u64.to_ne_bytes());
            assert_eq!(file.write(current_task, &mut sat_one_buf), error!(EAGAIN));
            let mut invalid_buf = VecInputBuffer::new(&u64::MAX.to_ne_bytes());
            assert_eq!(file.write(current_task, &mut invalid_buf), error!(EINVAL));

            // Reading returns `u64::MAX` and clears saturation.
            let mut out_buf = VecOutputBuffer::new(DATA_SIZE);
            assert_eq!(file.read(current_task, &mut out_buf).expect("read"), DATA_SIZE);
            let bytes: Vec<u8> = out_buf.into();
            assert_eq!(u64::from_ne_bytes(bytes.try_into().unwrap()), u64::MAX);
            assert_eq!(
                file.query_events(current_task).expect("query_events after read"),
                FdEvents::POLLOUT | FdEvents::POLLWRNORM
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_eventfd_semaphore_read_clears_saturation() {
        spawn_kernel_and_run(async |current_task| {
            let file = new_eventfd(current_task, 0, EventFdType::Semaphore, false);
            let eventfd = file.downcast_file::<EventFdFileObject>().expect("eventfd");

            eventfd.signal(u64::MAX);
            assert_eq!(
                file.query_events(current_task).expect("query_events"),
                FdEvents::POLLIN | FdEvents::POLLERR | FdEvents::POLLRDNORM
            );

            let mut out_buf = VecOutputBuffer::new(DATA_SIZE);
            assert_eq!(file.read(current_task, &mut out_buf).expect("read"), DATA_SIZE);
            let bytes: Vec<u8> = out_buf.into();
            assert_eq!(u64::from_ne_bytes(bytes.try_into().unwrap()), 1);
            assert_eq!(
                file.query_events(current_task).expect("query_events after semaphore read"),
                FdEvents::POLLIN | FdEvents::POLLRDNORM
            );
        })
        .await;
    }
}
