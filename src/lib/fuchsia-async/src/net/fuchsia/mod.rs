// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![allow(missing_docs)]

mod tcp;
pub use self::tcp::*;

mod udp;
pub use self::udp::*;

use fuchsia_sync::Mutex;
use futures::io::{self, AsyncRead, AsyncWrite};
use futures::ready;
use futures::task::{AtomicWaker, Context};

use std::convert::{AsMut, AsRef};
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::{fmt, mem};
use zx::StatusExt;

use crate::runtime::{EHandle, PacketReceiver, ReceiverRegistration};

const READABLE: usize = libc::EPOLLIN as usize;
const WRITABLE: usize = libc::EPOLLOUT as usize;
const ERROR: usize = libc::EPOLLERR as usize;
const HUP: usize = libc::EPOLLHUP as usize;

#[derive(Clone, Copy)]
struct FdioPtr(NonNull<syscall::fdio_t>);

impl FdioPtr {
    fn as_ptr(self) -> *const syscall::fdio_t {
        self.0.as_ptr().cast_const()
    }
}

// SAFETY: `fdio_t` is thread-safe for concurrent `fdio_unsafe_wait_begin` and
// `fdio_unsafe_wait_end` calls, and `fdio_unsafe_release` may be called from any
// thread once no other uses of the pointer remain.
unsafe impl Send for FdioPtr {}
unsafe impl Sync for FdioPtr {}

pub(crate) struct EventedFdPacketReceiver {
    // Holds the `fdio_t` pointer while the owning `EventedFd` is alive.
    // `EventedFd::drop` takes this under the lock before calling
    // `fdio_unsafe_release`, synchronizing with any in-flight `receive_packet`
    // call (which may still be running after `ReceiverRegistration::drop`
    // returns until the current epoch completes).
    fdio: Mutex<Option<FdioPtr>>,
    signals: AtomicUsize,
    read_task: AtomicWaker,
    write_task: AtomicWaker,
}

impl PacketReceiver for EventedFdPacketReceiver {
    fn receive_packet(&self, packet: zx::Packet) {
        let observed_signals = if let zx::PacketContents::SignalOne(p) = packet.contents() {
            p.observed()
        } else {
            return;
        };

        let mut events: u32 = 0;
        {
            let fdio = self.fdio.lock();
            let Some(fdio) = *fdio else {
                // `EventedFd` is being dropped, so `fdio` is no longer valid
                // and no task can poll this `EventedFd` anymore.
                return;
            };
            // SAFETY: Holding `self.fdio` guarantees `EventedFd::drop` has not
            // yet called `fdio_unsafe_release` or dropped `inner`.
            unsafe {
                syscall::fdio_unsafe_wait_end(fdio.as_ptr(), observed_signals.bits(), &mut events);
            }
        }
        let events = events as usize;

        let old = self.signals.fetch_or(events, Ordering::SeqCst);
        let became_readable = ((events & READABLE) != 0) && ((old & READABLE) == 0);
        let became_writable = ((events & WRITABLE) != 0) && ((old & WRITABLE) == 0);
        let err_occurred = (events & (ERROR | HUP)) != 0;

        if became_readable || err_occurred {
            self.read_task.wake();
        }
        if became_writable || err_occurred {
            self.write_task.wake();
        }
    }
}

/// A type which can be used for receiving IO events for a file descriptor.
pub struct EventedFd<T> {
    // Valid `fdio_t` reference acquired from `fdio_unsafe_fd_to_io` and released
    // in `Drop` after clearing `signal_receiver`'s copy.
    fdio: FdioPtr,
    // Declared before `inner` so the receiver is deregistered before the fd
    // closes when fields are dropped after `EventedFd::drop`.
    signal_receiver: ReceiverRegistration<EventedFdPacketReceiver>,
    inner: T,
}

impl<T> Unpin for EventedFd<T> {}

impl<T> Drop for EventedFd<T> {
    fn drop(&mut self) {
        // Clear `fdio` under the lock so any in-flight `receive_packet` finishes
        // `fdio_unsafe_wait_end` before we release `fdio` and drop `inner`, and
        // any later `receive_packet` returns early without touching `fdio`.
        let _ = self.signal_receiver.receiver().fdio.lock().take();

        // SAFETY: `self.fdio` is no longer reachable from `EventedFdPacketReceiver`
        // and will not be used again. `signal_receiver` is then dropped before
        // `inner`, deregistering the receiver before the fd closes.
        unsafe {
            syscall::fdio_unsafe_release(self.fdio.as_ptr());
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for EventedFd<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // FIXME(https://github.com/rust-lang/rust/issues/67364): This could be
        // better written with `.finish_non_exhaustive()` once that feature is
        // stablized.
        f.debug_struct("EventedFd").field("inner", &self.inner).finish()
    }
}

impl<T> AsRef<T> for EventedFd<T>
where
    T: AsRawFd,
{
    // Returns a reference to the underlying IO object.
    fn as_ref(&self) -> &T {
        &self.inner
    }
}

impl<T> AsMut<T> for EventedFd<T>
where
    T: AsRawFd,
{
    // Returns a mutable reference to the underlying IO object.
    fn as_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

impl<T> EventedFd<T>
where
    T: AsRawFd,
{
    /// Creates a new EventedFd.
    ///
    /// # Safety
    ///
    /// The raw file descriptor returned from `inner.as_raw_fd()` must not be
    /// closed until the returned `EventedFd` is dropped.
    pub unsafe fn new(inner: T) -> io::Result<Self> {
        let ehandle = EHandle::local();
        let fdio = unsafe { syscall::fdio_unsafe_fd_to_io(inner.as_raw_fd()) };
        let fdio = NonNull::new(fdio.cast_mut())
            .map(FdioPtr)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EBADF))?;
        let signal_receiver = ehandle.register_receiver(EventedFdPacketReceiver {
            fdio: Mutex::new(Some(fdio)),
            // Optimistically assume that the fd is readable and writable.
            // Reads and writes will be attempted before queueing a packet.
            // This makes fds slightly faster to read/write the first time
            // they're accessed after being created, provided they start off as
            // readable or writable. In return, there will be an extra wasted
            // syscall per read/write if the fd is not readable or writable.
            signals: AtomicUsize::new(READABLE | WRITABLE),
            read_task: AtomicWaker::new(),
            write_task: AtomicWaker::new(),
        });

        let evented_fd = EventedFd { fdio, signal_receiver, inner };

        // Make sure a packet is delivered if an error or closure occurs.
        evented_fd.schedule_packet(ERROR | HUP);

        // Need to schedule packets to maintain the invariant that
        // if !READABLE or !WRITABLE a packet has been scheduled.
        evented_fd.schedule_packet(READABLE);
        evented_fd.schedule_packet(WRITABLE);

        Ok(evented_fd)
    }
    /// Tests to see if this resource is ready to be read from.
    /// If it is not, it arranges for the current task to receive a notification
    /// when a "readable" signal arrives.
    pub fn poll_readable(&self, cx: &mut Context<'_>) -> Poll<Result<(), zx::Status>> {
        let receiver = self.signal_receiver.receiver();
        if (receiver.signals.load(Ordering::SeqCst) & (READABLE | ERROR | HUP)) != 0 {
            Poll::Ready(Ok(()))
        } else {
            self.need_read(cx);
            Poll::Pending
        }
    }

    /// Tests to see if this resource is ready to be written to.
    /// If it is not, it arranges for the current task to receive a notification
    /// when a "writable" signal arrives.
    pub fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<Result<(), zx::Status>> {
        let receiver = self.signal_receiver.receiver();
        if (receiver.signals.load(Ordering::SeqCst) & (WRITABLE | ERROR | HUP)) != 0 {
            Poll::Ready(Ok(()))
        } else {
            self.need_write(cx);
            Poll::Pending
        }
    }

    /// Arranges for the current task to receive a notification when a "readable"
    /// signal arrives.
    pub fn need_read(&self, cx: &mut Context<'_>) {
        let receiver = self.signal_receiver.receiver();
        receiver.read_task.register(cx.waker());
        let old = receiver.signals.fetch_and(!READABLE, Ordering::SeqCst);
        // We only need to schedule a new packet if one isn't already scheduled.
        // If READABLE was already false, a packet was already scheduled.
        if (old & READABLE) != 0 {
            self.schedule_packet(READABLE);
        }
    }

    /// Arranges for the current task to receive a notification when a "writable"
    /// signal arrives.
    pub fn need_write(&self, cx: &mut Context<'_>) {
        let receiver = self.signal_receiver.receiver();
        receiver.write_task.register(cx.waker());
        let old = receiver.signals.fetch_and(!WRITABLE, Ordering::SeqCst);
        // We only need to schedule a new packet if one isn't already scheduled.
        // If WRITABLE was already false, a packet was already scheduled.
        if (old & WRITABLE) != 0 {
            self.schedule_packet(WRITABLE);
        }
    }

    fn schedule_packet(&self, signals: usize) {
        unsafe {
            let (mut raw_handle, mut raw_signals) = (0, 0);
            syscall::fdio_unsafe_wait_begin(
                self.fdio.as_ptr(),
                signals as u32,
                &mut raw_handle,
                &mut raw_signals,
            );

            let handle = zx::NullableHandle::from_raw(raw_handle);
            let signals = zx::Signals::from_bits_truncate(raw_signals);

            let res = handle.wait_async(
                self.signal_receiver.port(),
                self.signal_receiver.key(),
                signals,
                zx::WaitAsyncOpts::empty(),
            );

            // The handle is borrowed, so we cannot drop it.
            mem::forget(handle);
            res.expect("Error scheduling EventedFd notification");
        }
    }

    /// Clears all incoming signals.
    pub fn clear(&self) {
        self.signal_receiver.receiver().signals.store(0, Ordering::SeqCst);
    }
}

impl<T: AsRawFd> AsRawFd for EventedFd<T> {
    fn as_raw_fd(&self) -> RawFd {
        self.as_ref().as_raw_fd()
    }
}

impl<T: AsRawFd + Read> AsyncRead for EventedFd<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<Result<usize, io::Error>> {
        ready!(EventedFd::poll_readable(&*self, cx)).map_err(|s| s.into_io_error())?;
        let res = (*self).as_mut().read(buf);
        if let Err(e) = &res
            && e.kind() == io::ErrorKind::WouldBlock
        {
            self.need_read(cx);
            return Poll::Pending;
        }
        Poll::Ready(res)
    }

    // TODO: override poll_vectored_read and call readv on the underlying handle
}

impl<T: AsRawFd + Write> AsyncWrite for EventedFd<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        ready!(EventedFd::poll_writable(&*self, cx)).map_err(|s| s.into_io_error())?;
        let res = (*self).as_mut().write(buf);
        if let Err(e) = &res
            && e.kind() == io::ErrorKind::WouldBlock
        {
            self.need_write(cx);
            return Poll::Pending;
        }
        Poll::Ready(res)
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    // TODO: override poll_vectored_write and call writev on the underlying handle
}

impl<T> AsyncRead for &EventedFd<T>
where
    T: AsRawFd,
    for<'b> &'b T: Read,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<Result<usize, io::Error>> {
        ready!(EventedFd::poll_readable(*self, cx)).map_err(|s| s.into_io_error())?;
        let res = (*self).as_ref().read(buf);
        if let Err(e) = &res
            && e.kind() == io::ErrorKind::WouldBlock
        {
            self.need_read(cx);
            return Poll::Pending;
        }
        Poll::Ready(res)
    }
}

impl<T> AsyncWrite for &EventedFd<T>
where
    T: AsRawFd,
    for<'b> &'b T: Write,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        ready!(EventedFd::poll_writable(*self, cx)).map_err(|s| s.into_io_error())?;
        let res = (*self).as_ref().write(buf);
        if let Err(e) = &res
            && e.kind() == io::ErrorKind::WouldBlock
        {
            self.need_write(cx);
            return Poll::Pending;
        }
        Poll::Ready(res)
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }
}

mod syscall {
    #![allow(non_camel_case_types, improper_ctypes)]
    use std::os::unix::io::RawFd;
    pub use zx::sys::{zx_handle_t, zx_signals_t};

    // This is the "improper" c type
    pub type fdio_t = ();

    // From libfdio.so
    unsafe extern "C" {
        pub fn fdio_unsafe_fd_to_io(fd: RawFd) -> *const fdio_t;
        pub fn fdio_unsafe_release(io: *const fdio_t);

        pub fn fdio_unsafe_wait_begin(
            io: *const fdio_t,
            events: u32,
            handle_out: &mut zx_handle_t,
            signals_out: &mut zx_signals_t,
        );

        pub fn fdio_unsafe_wait_end(io: *const fdio_t, signals: zx_signals_t, events_out: &mut u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalExecutor, SendExecutorBuilder};
    use futures::channel::oneshot;
    use std::os::fd::OwnedFd;
    use std::sync::Arc;
    use std::task::{Wake, Waker};

    const DROP_RACE_EXECUTOR_THREADS: u8 = 4;
    const DROP_RACE_ITERATIONS: usize = 2000;
    const WAKER_DROP_EXECUTOR_THREADS: u8 = 2;

    #[test]
    fn new_invalid_fd_returns_ebadf() {
        #[derive(Debug)]
        struct InvalidFd;

        impl AsRawFd for InvalidFd {
            fn as_raw_fd(&self) -> RawFd {
                -1
            }
        }

        let _exec = LocalExecutor::default();
        // SAFETY: `-1` is never closed, and `fdio_unsafe_fd_to_io` returns null for invalid fds.
        let err = unsafe { EventedFd::new(InvalidFd) }.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
    }

    #[test]
    fn drop_racing_with_packet_delivery() {
        let mut exec = SendExecutorBuilder::new().num_threads(DROP_RACE_EXECUTOR_THREADS).build();
        exec.run(async {
            for _ in 0..DROP_RACE_ITERATIONS {
                let (sock0, mut sock1) =
                    socket2::Socket::pair(socket2::Domain::UNIX, socket2::Type::STREAM, None)
                        .expect("Socket::pair failed");
                sock1.write_all(&[0u8]).expect("write_all failed");

                // SAFETY: The `OwnedFd` is owned by `evented` and stays open until `evented` is
                // dropped.
                let evented =
                    unsafe { EventedFd::new(OwnedFd::from(sock0)) }.expect("EventedFd::new failed");
                evented.schedule_packet(READABLE);
                evented.schedule_packet(WRITABLE);
                drop(evented);
                drop(sock1);
            }
        });
    }

    #[test]
    fn drop_inside_waker_does_not_deadlock() {
        fn assert_send_sync_unpin<T: Send + Sync + Unpin>() {}
        assert_send_sync_unpin::<EventedFd<OwnedFd>>();

        struct DropOnWake {
            evented: Mutex<Option<EventedFd<OwnedFd>>>,
            notify: Mutex<Option<oneshot::Sender<()>>>,
        }

        impl Wake for DropOnWake {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                let evented = self.evented.lock().take();
                drop(evented);
                if let Some(tx) = self.notify.lock().take() {
                    let _ = tx.send(());
                }
            }
        }

        let mut exec = SendExecutorBuilder::new().num_threads(WAKER_DROP_EXECUTOR_THREADS).build();
        exec.run(async {
            let (sock0, mut sock1) =
                socket2::Socket::pair(socket2::Domain::UNIX, socket2::Type::STREAM, None)
                    .expect("Socket::pair failed");

            // SAFETY: The `OwnedFd` is owned by `evented` and stays open until `evented` is
            // dropped.
            let evented =
                unsafe { EventedFd::new(OwnedFd::from(sock0)) }.expect("EventedFd::new failed");

            let (tx, rx) = oneshot::channel();
            let state = Arc::new(DropOnWake {
                evented: Mutex::new(Some(evented)),
                notify: Mutex::new(Some(tx)),
            });

            {
                let waker = Waker::from(Arc::clone(&state));
                let mut cx = Context::from_waker(&waker);
                let guard = state.evented.lock();
                guard.as_ref().unwrap().need_read(&mut cx);
            }

            sock1.write_all(&[0u8]).expect("write_all failed");

            rx.await.expect("oneshot sender dropped before waking");

            assert!(state.evented.lock().is_none());
            drop(sock1);
        });
    }
}
