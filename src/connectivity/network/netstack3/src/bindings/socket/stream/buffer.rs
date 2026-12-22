// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Stream socket buffer support types.

use std::fmt::Debug;
use std::mem::MaybeUninit;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll};

use assert_matches::assert_matches;
use fuchsia_async::{self as fasync, ReadableHandle as _, WritableHandle as _};
use futures::FutureExt as _;
use futures::channel::oneshot;
use futures::task::AtomicWaker;
use log::{debug, warn};
use netstack3_core::IpExt;
use netstack3_core::socket::ShutdownType;
use netstack3_core::tcp::{
    Buffer, BufferLimits, FragmentedPayload, NoConnection, Payload, ReceiveBuffer, SendBuffer,
};
use pin_project::pin_project;
use ringbuf::traits::{Consumer as _, Observer as _, Producer as _, Raw as _};

use super::TcpSocketId;
use crate::bindings::sync::{CoreMutex, CoreMutexGuard};
use crate::bindings::util::DataNotifier;
use crate::bindings::{BindingsCtx, Ctx};

// Consider buffers idle after this much time with no data.
const TCP_IDLE_BUFFER_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

type RingBufferProd = ringbuf::Prod<Arc<ringbuf::HeapRb<u8>>>;
type RingBufferCons = ringbuf::Cons<Arc<ringbuf::HeapRb<u8>>>;

/// Allocates a heap ringbuffer with direct (non-caching) producer and consumer
/// halves so index updates are immediately visible across threads and both
/// halves implement `Sync`.
fn new_ring_buffer(capacity: usize) -> (RingBufferProd, RingBufferCons) {
    let rb = Arc::new(ringbuf::HeapRb::new(capacity));
    (ringbuf::Prod::new(rb.clone()), ringbuf::Cons::new(rb))
}

/// Allocates a new ringbuffer of `new_capacity` bytes and copies all readable
/// bytes from `old_cons` plus the leading `ooo_high_water` bytes of
/// `old_prod`'s vacant region (used by receive buffers for out-of-order
/// segments).
///
/// # Panics
///
/// Panics if `new_capacity < old_cons.occupied_len() + ooo_high_water`.
fn realloc_ring_buffer(
    old_prod: &RingBufferProd,
    old_cons: &RingBufferCons,
    new_capacity: usize,
    ooo_high_water: usize,
) -> (RingBufferProd, RingBufferCons) {
    let (mut new_prod, new_cons) = new_ring_buffer(new_capacity);

    // Copy readable bytes into the new ringbuffer.
    let (occ_a, occ_b) = old_cons.as_slices();
    assert_eq!(new_prod.push_slice(occ_a), occ_a.len());
    assert_eq!(new_prod.push_slice(occ_b), occ_b.len());

    // Copy any out-of-order bytes living in the vacant prefix. Because
    // `new_prod` is freshly allocated (`read_index == 0`), its vacant region is
    // always a single contiguous slice (`dst_b` is empty).
    if ooo_high_water > 0 {
        let (src_a, src_b) = old_prod.vacant_slices();
        let (dst, dst_b) = new_prod.vacant_slices_mut();
        assert!(dst_b.is_empty());
        let a_len = ooo_high_water.min(src_a.len());
        dst[..a_len].copy_from_slice(&src_a[..a_len]);
        let b_len = ooo_high_water - a_len;
        dst[a_len..ooo_high_water].copy_from_slice(&src_b[..b_len]);
    }

    (new_prod, new_cons)
}

/// Outcome of attempting to live-resize a ringbuffer.
#[must_use]
enum ResizeOutcome {
    /// The ringbuffer now has the requested capacity.
    Applied,
    /// The resize could not be applied yet and remains pending.
    Deferred,
}

/// Lifecycle state of the task-owned ringbuffer half inside [`SharedHalfState`].
enum TaskHalf<H> {
    /// No ringbuffer is currently allocated, and the task is still running.
    Unallocated,
    /// A ringbuffer is allocated and currently held by the task.
    Active(H),
    /// The task has stopped (or started shutdown); no new half may be installed.
    Stopped,
}

impl<H> TaskHalf<H> {
    /// Takes the active half and transitions back to [`Self::Unallocated`],
    /// leaving [`Self::Stopped`] unchanged.
    fn take_active(&mut self) -> Option<H> {
        match self {
            Self::Active(_) => match std::mem::replace(self, Self::Unallocated) {
                Self::Active(half) => Some(half),
                Self::Unallocated | Self::Stopped => unreachable!(),
            },
            Self::Unallocated | Self::Stopped => None,
        }
    }
}

/// Lifecycle state of the core-side handle inside [`SharedHalfState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoreState {
    /// Core has not yet created the buffer (for example while the socket is in
    /// `SynSent` or simultaneous-open `SynRcvd`).
    Unestablished,
    /// Core has constructed its buffer and may allocate/drive ringbuffers.
    Established,
    /// Core has dropped its handle (either before or after establishment).
    Closed,
}

/// Mutex-protected state shared between a core TCP buffer and its async I/O
/// task.
///
/// `H` is the task-owned ringbuffer half ([`RingBufferCons`] for receive or
/// [`SendBufferProducer`] for send).
struct SharedHalfState<H> {
    half: TaskHalf<H>,
    core: CoreState,
}

impl<H> SharedHalfState<H> {
    fn is_closed(&self) -> bool {
        match self.core {
            CoreState::Unestablished | CoreState::Established => false,
            CoreState::Closed => true,
        }
    }
}

/// Synchronization state shared between a core TCP buffer and its async I/O
/// task, pairing the mutex-protected [`SharedHalfState`] with an
/// [`AtomicWaker`] for waking the task on state or ringbuffer updates.
///
/// `H` is the task-owned ringbuffer half (see [`SharedHalfState`]).
struct SharedRingHalf<H> {
    state: CoreMutex<SharedHalfState<H>>,
    waker: AtomicWaker,
    /// Separate waker used when the task only needs to observe [`CoreState::Closed`]
    /// transitions (for example while idling before the deallocation timeout),
    /// avoiding spurious wakeups from data/ACK `wake()` calls.
    close_waker: AtomicWaker,
}

impl<H> SharedRingHalf<H> {
    fn new_unallocated() -> Self {
        Self {
            state: CoreMutex::new(SharedHalfState {
                half: TaskHalf::Unallocated,
                core: CoreState::Unestablished,
            }),
            waker: AtomicWaker::new(),
            close_waker: AtomicWaker::new(),
        }
    }

    fn lock(&self) -> CoreMutexGuard<'_, SharedHalfState<H>> {
        self.state.lock()
    }

    /// Wakes the task after updating the shared state or advancing a ringbuffer
    /// index.
    fn wake(&self) {
        self.waker.wake();
    }

    /// Registers `cx`'s waker before inspecting the shared state.
    ///
    /// Registering before locking and checking the condition guarantees that
    /// concurrent updates followed by [`Self::wake`] (including ringbuffer
    /// index updates made without locking `self.state`) cannot lose a wakeup.
    fn poll_state<R>(
        &self,
        cx: &mut Context<'_>,
        f: impl FnOnce(&SharedHalfState<H>) -> Poll<R>,
    ) -> Poll<R> {
        self.waker.register(cx.waker());
        f(&self.state.lock())
    }

    /// Registers `cx`'s waker only for close notifications before inspecting
    /// the shared state, clearing any previously registered data waker so
    /// subsequent [`Self::wake`] calls do not spuriously wake the task.
    fn poll_closed<R>(
        &self,
        cx: &mut Context<'_>,
        f: impl FnOnce(&SharedHalfState<H>) -> Poll<R>,
    ) -> Poll<R> {
        let _: Option<std::task::Waker> = self.waker.take();
        self.close_waker.register(cx.waker());
        f(&self.state.lock())
    }
}

/// Core-side handle to a [`SharedRingHalf`] shared with an async I/O task.
///
/// Dropping either an unestablished handle (for example when `SynSent`
/// transitions straight to `Closed` on an ICMP error) or an established buffer
/// marks the shared state closed and wakes the task.
pub(super) struct SharedCoreHandle<H>(Arc<SharedRingHalf<H>>);

/// Task-side handle to a [`SharedRingHalf`] shared with a core TCP buffer.
///
/// Dropping marks the task stopped and drops any installed ringbuffer half.
pub(super) struct SharedTaskHandle<H>(Arc<SharedRingHalf<H>>);

impl<H> Debug for SharedCoreHandle<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedCoreHandle").finish_non_exhaustive()
    }
}

impl<H> Debug for SharedTaskHandle<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedTaskHandle").finish_non_exhaustive()
    }
}

impl<H> SharedCoreHandle<H> {
    pub(super) fn new_pair() -> (Self, SharedTaskHandle<H>) {
        let shared = Arc::new(SharedRingHalf::new_unallocated());
        (Self(Arc::clone(&shared)), SharedTaskHandle(shared))
    }

    fn lock(&self) -> CoreMutexGuard<'_, SharedHalfState<H>> {
        self.0.lock()
    }

    fn wake(&self) {
        self.0.wake();
    }

    /// Marks the core-side buffer as established.
    fn mark_established(&self) {
        let mut guard = self.0.lock();
        assert_eq!(guard.core, CoreState::Unestablished);
        guard.core = CoreState::Established;
    }
}

impl<H> Drop for SharedCoreHandle<H> {
    fn drop(&mut self) {
        {
            let mut guard = self.0.lock();
            guard.core = CoreState::Closed;
        }
        self.0.wake();
        self.0.close_waker.wake();
    }
}

impl<H> SharedTaskHandle<H> {
    fn lock(&self) -> CoreMutexGuard<'_, SharedHalfState<H>> {
        self.0.lock()
    }

    fn poll_state<R>(
        &self,
        cx: &mut Context<'_>,
        f: impl FnOnce(&SharedHalfState<H>) -> Poll<R>,
    ) -> Poll<R> {
        self.0.poll_state(cx, f)
    }

    fn poll_closed<R>(
        &self,
        cx: &mut Context<'_>,
        f: impl FnOnce(&SharedHalfState<H>) -> Poll<R>,
    ) -> Poll<R> {
        self.0.poll_closed(cx, f)
    }

    fn detach_and_stop(&self) -> Option<H> {
        let mut guard = self.0.lock();
        match std::mem::replace(&mut guard.half, TaskHalf::Stopped) {
            TaskHalf::Active(half) => Some(half),
            TaskHalf::Unallocated | TaskHalf::Stopped => None,
        }
    }

    /// Waits until core establishes its buffer or drops its handle.
    ///
    /// Returns `true` if core established the buffer, or `false` if core
    /// dropped its handle before establishing.
    async fn wait_established(&self) -> bool {
        futures::future::poll_fn(|cx| {
            self.poll_state(cx, |guard| match guard.core {
                CoreState::Unestablished => Poll::Pending,
                CoreState::Established => Poll::Ready(true),
                CoreState::Closed => Poll::Ready(false),
            })
        })
        .await
    }

    async fn wait_closed(&self) {
        futures::future::poll_fn(|cx| {
            self.poll_closed(
                cx,
                |guard| {
                    if guard.is_closed() { Poll::Ready(()) } else { Poll::Pending }
                },
            )
        })
        .await
    }
}

impl<H> Drop for SharedTaskHandle<H> {
    fn drop(&mut self) {
        let _: Option<H> = self.detach_and_stop();
    }
}

/// Producer-side handle passed into [`CoreReceiveBuffer::new`] and retained
/// inside [`CoreReceiveBuffer`].
pub(super) type ReceiveBufferCoreHandle = SharedCoreHandle<RingBufferCons>;

/// Consumer-side handle passed to [`receive_task`].
pub(super) type ReceiveBufferReader = SharedTaskHandle<RingBufferCons>;

#[derive(Debug)]
pub(crate) struct CoreReceiveBuffer {
    inner: CoreReceiveBufferInner,
    notifier: Option<DataNotifier>,
    // Declared last so `inner` drops its ringbuffer half before the handle
    // marks the shared state closed and wakes `receive_task`.
    shared: ReceiveBufferCoreHandle,
}

pub(crate) enum CoreReceiveBufferInner {
    Unallocated {
        capacity: usize,
    },
    Ready {
        buffer: RingBufferProd,
        /// Upper bound on out-of-order bytes written past `write_index` that
        /// have not yet been marked readable.
        ooo_high_water: usize,
        /// Target capacity for a deferred shrink when buffered readable +
        /// out-of-order bytes did not yet fit in the requested capacity.
        pending_capacity: Option<usize>,
    },
    Defunct,
}

impl CoreReceiveBuffer {
    pub(super) fn new(
        shared: ReceiveBufferCoreHandle,
        capacity: usize,
        notifier: Option<DataNotifier>,
    ) -> Self {
        shared.mark_established();
        Self { inner: CoreReceiveBufferInner::Unallocated { capacity }, notifier, shared }
    }

    pub(super) fn set_notifier(&mut self, notifier: DataNotifier) {
        assert_matches!(self.notifier.replace(notifier), None);
    }

    /// Live-resizes an allocated receive ringbuffer pair to `size`, preserving
    /// all readable bytes and the leading `ooo_high_water` bytes of the vacant
    /// region.
    ///
    /// Returns [`ResizeOutcome::Deferred`] if a shrink cannot yet fit the
    /// buffered bytes (`size < occupied + ooo_high_water`) or if the receive
    /// task has detached its consumer half, and [`ResizeOutcome::Applied`] once
    /// the ringbuffer matches `size`.
    fn try_resize(
        shared: &ReceiveBufferCoreHandle,
        buffer: &mut RingBufferProd,
        ooo_high_water: usize,
        size: usize,
    ) -> ResizeOutcome {
        if size == buffer.capacity().get() {
            return ResizeOutcome::Applied;
        }

        let (old_prod, old_cons, should_wake) = {
            let mut guard = shared.lock();
            let old_cons = match &mut guard.half {
                TaskHalf::Active(cons) => cons,
                TaskHalf::Unallocated | TaskHalf::Stopped => return ResizeOutcome::Deferred,
            };
            let occupied = old_cons.occupied_len();
            if size < occupied + ooo_high_water {
                return ResizeOutcome::Deferred;
            }
            let (new_prod, new_cons) = realloc_ring_buffer(buffer, old_cons, size, ooo_high_water);
            (
                std::mem::replace(buffer, new_prod),
                std::mem::replace(old_cons, new_cons),
                occupied > 0,
            )
        };
        // Drop old allocations outside the mutex lock.
        drop(old_prod);
        drop(old_cons);
        if should_wake {
            shared.wake();
        }
        ResizeOutcome::Applied
    }

    fn try_dealloc(&mut self) {
        let Self { inner, notifier: _, shared } = self;
        let (stash_capacity, old_cons) = match inner {
            CoreReceiveBufferInner::Unallocated { capacity: _ }
            | CoreReceiveBufferInner::Defunct => return,
            CoreReceiveBufferInner::Ready { buffer, ooo_high_water, pending_capacity } => {
                if *ooo_high_water > 0 {
                    // There's possibly out of order data in the buffer, can't
                    // get rid of it.
                    return;
                }
                let mut guard = shared.lock();
                if !buffer.is_empty() {
                    // The reader is not caught up to the writer.
                    return;
                }
                let cap = pending_capacity.unwrap_or_else(|| buffer.capacity().get());
                let old_cons = guard.half.take_active();
                (cap, old_cons)
            }
        };
        *inner = CoreReceiveBufferInner::Unallocated { capacity: stash_capacity };
        drop(old_cons);
    }
}

impl Debug for CoreReceiveBufferInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoreReceiveBufferInner::Unallocated { capacity } => f
                .debug_struct("CoreReceiveBufferInner::Unallocated")
                .field("capacity", capacity)
                .finish_non_exhaustive(),
            CoreReceiveBufferInner::Ready { buffer, ooo_high_water, pending_capacity } => f
                .debug_struct("CoreReceiveBufferInner::Ready")
                .field("buffer_capacity", &buffer.capacity())
                .field("ooo_high_water", ooo_high_water)
                .field("pending_capacity", pending_capacity)
                .finish_non_exhaustive(),
            CoreReceiveBufferInner::Defunct => {
                f.debug_struct("CoreReceiveBufferInner::Defunct").finish()
            }
        }
    }
}

impl Buffer for CoreReceiveBuffer {
    fn limits(&self) -> BufferLimits {
        match &self.inner {
            CoreReceiveBufferInner::Unallocated { capacity } => {
                BufferLimits { capacity: *capacity, len: 0 }
            }
            CoreReceiveBufferInner::Ready { buffer, ooo_high_water: _, pending_capacity } => {
                let len = buffer.occupied_len();
                let actual_capacity = buffer.capacity().get();
                let capacity = match pending_capacity {
                    // Cap the reported capacity to the pending shrink target
                    // (clamped below at `len` so `capacity >= len` always
                    // holds) so TCP stops opening the advertised receive window
                    // up to the old allocation while draining.
                    Some(pending) => actual_capacity.min(*pending).max(len),
                    None => actual_capacity,
                };
                BufferLimits { capacity, len }
            }
            CoreReceiveBufferInner::Defunct => BufferLimits { capacity: 0, len: 0 },
        }
    }

    fn target_capacity(&self) -> usize {
        match &self.inner {
            CoreReceiveBufferInner::Unallocated { capacity } => *capacity,
            CoreReceiveBufferInner::Ready { buffer, ooo_high_water: _, pending_capacity } => {
                pending_capacity.as_ref().copied().unwrap_or_else(|| buffer.capacity().into())
            }
            CoreReceiveBufferInner::Defunct => 0,
        }
    }

    fn request_capacity(&mut self, size: usize) {
        let Self { inner, notifier: _, shared } = self;
        match inner {
            CoreReceiveBufferInner::Unallocated { capacity } => {
                *capacity = size;
            }
            CoreReceiveBufferInner::Ready { buffer, ooo_high_water, pending_capacity } => {
                *pending_capacity = match Self::try_resize(shared, buffer, *ooo_high_water, size) {
                    ResizeOutcome::Applied => None,
                    ResizeOutcome::Deferred => Some(size),
                };
            }
            CoreReceiveBufferInner::Defunct => {}
        }
    }
}

/// Helper function to implement [`ReceiveBuffer`] for [`CoreReceiveBuffer`].
///
/// Returns the number of bytes from `payload` at `payload_offset` written into
/// `target` at `target_offset`.
fn write_payload<P: Payload>(
    target_offset: usize,
    payload_offset: usize,
    target: &mut [MaybeUninit<u8>],
    payload: &P,
) -> usize {
    if target_offset > target.len() {
        return 0;
    }
    let end = target.len().min(target_offset + payload.len() - payload_offset);
    let target = &mut target[target_offset..end];
    if target.is_empty() {
        // Avoid calling into payload if we have nothing to offer as a target.
        return 0;
    }
    payload.partial_copy_uninit(payload_offset, target);
    target.len()
}

impl ReceiveBuffer for CoreReceiveBuffer {
    fn write_at<P: Payload>(&mut self, offset: usize, data: &P) -> usize {
        let Self { inner, notifier: _, shared } = self;
        match inner {
            CoreReceiveBufferInner::Defunct => 0,
            CoreReceiveBufferInner::Unallocated { capacity } => {
                // Allocate the ringbuffer outside the lock, then publish the
                // consumer half if the receive task is still alive.
                let (prod, cons) = new_ring_buffer(*capacity);
                let stopped = {
                    let mut guard = shared.lock();
                    match &guard.half {
                        TaskHalf::Stopped => true,
                        TaskHalf::Unallocated => {
                            guard.half = TaskHalf::Active(cons);
                            false
                        }
                        TaskHalf::Active(_) => {
                            unreachable!("receive buffer already has an active consumer")
                        }
                    }
                };
                if stopped {
                    debug!("failed to allocate buffer, rx task is stopped");
                    *inner = CoreReceiveBufferInner::Defunct;
                    return 0;
                }
                *inner = CoreReceiveBufferInner::Ready {
                    buffer: prod,
                    ooo_high_water: 0,
                    pending_capacity: None,
                };
                // Recurse, in our new state we can accept the data.
                self.write_at(offset, data)
            }
            CoreReceiveBufferInner::Ready { buffer, ooo_high_water, pending_capacity: _ } => {
                let (a, b) = buffer.vacant_slices_mut();
                let mut written = write_payload(offset, 0, a, data);
                if let Some(offset) = (offset + written).checked_sub(a.len()) {
                    written += write_payload(offset, written, b, data);
                }
                if written > 0 {
                    *ooo_high_water = (*ooo_high_water).max(offset + written);
                }
                written
            }
        }
    }

    fn make_readable(&mut self, count: usize, has_outstanding: bool) {
        let Self { inner, notifier, shared } = self;
        match inner {
            CoreReceiveBufferInner::Defunct => return,
            CoreReceiveBufferInner::Unallocated { capacity: _ } => {
                unreachable!("unallocated buffer can't be marked readable")
            }
            CoreReceiveBufferInner::Ready { buffer, ooo_high_water, pending_capacity } => {
                // TODO(https://fxbug.dev/440396857): fix the race condition where incoming data
                // may not have been written into the zircon socket before the client is
                // notified of the data being available.
                if let Some(notifier) = notifier {
                    notifier.notify();
                }

                if has_outstanding {
                    *ooo_high_water = ooo_high_water.saturating_sub(count);
                } else {
                    *ooo_high_water = 0;
                }
                // SAFETY:
                // - Not called concurrently (we hold a mutable reference here).
                // - Per ReceiveBuffer contract, all the bytes must've been
                //   initialized by write_at prior to marking them as readable,
                //   otherwise we'd be sending garbage to the application either
                //   way.
                unsafe { buffer.advance_write_index(count) };
                if count > 0 {
                    shared.wake();
                }
                if let Some(size) = *pending_capacity {
                    match Self::try_resize(shared, buffer, *ooo_high_water, size) {
                        ResizeOutcome::Applied => *pending_capacity = None,
                        ResizeOutcome::Deferred => {}
                    }
                }
            }
        }
    }
}

/// Abstracts [`Ctx`] and socket operations so [`receive_task`] can be tested
/// without core.
///
/// [`ReceiveTaskArgs`] is the proper production impl.
pub(super) trait ReceiveTaskOps {
    fn shutdown_recv(&mut self) -> Result<bool, NoConnection>;
    fn on_receive_buffer_read(&mut self);
    fn with_receive_buffer<F, R>(&mut self, f: F) -> Option<R>
    where
        F: FnOnce(&mut CoreReceiveBuffer) -> R;
    fn has_send_buffer(&mut self) -> bool;
}

pub(super) struct ReceiveTaskArgs<I: IpExt> {
    pub(super) ctx: Ctx,
    pub(super) id: TcpSocketId<I>,
}

#[netstack3_core::context_ip_bounds(I, BindingsCtx)]
impl<I: IpExt> ReceiveTaskOps for ReceiveTaskArgs<I> {
    fn shutdown_recv(&mut self) -> Result<bool, NoConnection> {
        let Self { ctx, id } = self;
        ctx.api().tcp().shutdown(id, ShutdownType::Receive)
    }

    fn on_receive_buffer_read(&mut self) {
        let Self { ctx, id } = self;
        ctx.api().tcp().on_receive_buffer_read(id)
    }

    fn with_receive_buffer<F, R>(&mut self, f: F) -> Option<R>
    where
        F: FnOnce(&mut CoreReceiveBuffer) -> R,
    {
        let Self { ctx, id } = self;
        ctx.api().tcp().with_receive_buffer(id, f)
    }

    fn has_send_buffer(&mut self) -> bool {
        let Self { ctx, id } = self;
        ctx.api().tcp().with_send_buffer(id, |_| ()).is_some()
    }
}

enum SocketWriteOutcome {
    Empty { closed: bool, has_buffer: bool },
    WaitWritable,
    Wrote(usize),
    Shutdown,
}

fn try_write_to_socket(reader: &ReceiveBufferReader, socket: &zx::Socket) -> SocketWriteOutcome {
    let mut guard = reader.lock();
    let closed = guard.is_closed();
    let cons = match &mut guard.half {
        TaskHalf::Active(cons) => cons,
        TaskHalf::Unallocated | TaskHalf::Stopped => {
            return SocketWriteOutcome::Empty { closed, has_buffer: false };
        }
    };
    let (a, b) = cons.as_slices();
    if a.is_empty() && b.is_empty() {
        return SocketWriteOutcome::Empty { closed, has_buffer: true };
    }
    let a_written = match socket.write(a).map_err(SocketErrorAction::from) {
        Err(SocketErrorAction::Wait) => return SocketWriteOutcome::WaitWritable,
        Err(SocketErrorAction::Shutdown) => return SocketWriteOutcome::Shutdown,
        Ok(written) => written,
    };
    let b_written = if a_written == a.len() && !b.is_empty() {
        match socket.write(b).map_err(SocketErrorAction::from) {
            Ok(written) => written,
            Err(SocketErrorAction::Wait) => 0,
            Err(SocketErrorAction::Shutdown) => return SocketWriteOutcome::Shutdown,
        }
    } else {
        0
    };
    let total_written = a_written + b_written;
    assert_eq!(ringbuf::traits::Consumer::skip(cons, total_written), total_written);
    SocketWriteOutcome::Wrote(total_written)
}

/// Waits until `handle` becomes writable (or peer-closed) after a non-blocking
/// write returns `SHOULD_WAIT`.
async fn wait_writable(handle: &fasync::RWHandle<&zx::Socket>) {
    let mut registered = false;
    futures::future::poll_fn(|cx| {
        if !registered {
            registered = true;
            futures::ready!(handle.need_writable(cx).map(|r| r.expect("waiting for writable")));
        }
        let _: fasync::WritableState =
            futures::ready!(handle.poll_writable(cx).map(|r| r.expect("poll writable")));
        Poll::Ready(())
    })
    .await
}

/// Shuttles bytes from the core buffers into a zircon socket.
pub(super) async fn receive_task<O: ReceiveTaskOps>(
    socket: Arc<zx::Socket>,
    mut ops: O,
    reader: ReceiveBufferReader,
) {
    let handle = fasync::RWHandle::new(&*socket);
    let timer = fasync::Timer::new(zx::MonotonicInstant::INFINITE);
    let mut timer = pin!(timer);
    let mut can_wait_for_idle = false;

    loop {
        match try_write_to_socket(&reader, handle.get_ref()) {
            SocketWriteOutcome::WaitWritable => {
                wait_writable(&handle).await;
            }
            SocketWriteOutcome::Shutdown => {
                // No more bytes can be written. Close the receive buffer, so
                // our peer knows we can't read anymore. Then shutdown the task.
                let _: Result<bool, NoConnection> = ops.shutdown_recv();
                return;
            }
            SocketWriteOutcome::Wrote(total_written) => {
                // We've seen data coming in from core, we can wait for idle again.
                can_wait_for_idle = true;
                if total_written > 0 {
                    ops.on_receive_buffer_read();
                }
            }
            SocketWriteOutcome::Empty { closed, has_buffer } => {
                if closed {
                    break;
                }
                let timer_fut = if can_wait_for_idle && has_buffer {
                    timer.as_mut().reset(fasync::MonotonicInstant::after(TCP_IDLE_BUFFER_TIMEOUT));
                    timer.as_mut().left_future()
                } else {
                    futures::future::pending().right_future()
                };
                let wait_data = futures::future::poll_fn(|cx| {
                    reader.poll_state(cx, |guard| {
                        let has_data = match &guard.half {
                            TaskHalf::Active(c) => !c.is_empty(),
                            TaskHalf::Unallocated | TaskHalf::Stopped => false,
                        };
                        if guard.is_closed() || has_data { Poll::Ready(()) } else { Poll::Pending }
                    })
                });
                match futures::future::select(wait_data, timer_fut).await {
                    futures::future::Either::Left(((), _timer)) => {}
                    futures::future::Either::Right(((), _wait)) => {
                        // Timed out. Try to get rid of this buffer.
                        let _: Option<()> = ops.with_receive_buffer(|b| b.try_dealloc());
                        // Regardless of whether this actually deallocated the
                        // buffer or not, we should only attempt a dealloc by
                        // idle again after we see some more data coming in.
                        can_wait_for_idle = false;
                    }
                }
            }
        }
    }

    // If core has dropped its sender it means we're not receiving data anymore.
    // Notify applications so they're aware of it only if core is still holding
    // on to the send buffer. If it's not, then the send task should also exit
    // and the signal we want to send out is PEER_CLOSED instead.
    if ops.has_send_buffer() {
        socket
            .set_disposition(
                /* disposition */ Some(zx::SocketWriteDisposition::Disabled),
                /* peer_disposition */ None,
            )
            .expect("failed to set socket disposition");
    }
}

/// Task-owned send ringbuffer producer paired with any deferred resize target.
///
/// Keeping `pending_resize` alongside `prod` ensures a pending resize target
/// only exists while a send ringbuffer is active, and lets [`send_task`] cap
/// reads from the zircon socket until [`CoreSendBuffer::mark_read`] drains
/// enough bytes to reallocate.
pub(super) struct SendBufferProducer {
    prod: RingBufferProd,
    pending_resize: Option<usize>,
}

impl SendBufferProducer {
    fn new(prod: RingBufferProd) -> Self {
        Self { prod, pending_resize: None }
    }

    fn max_writable_bytes(&self) -> usize {
        match self.pending_resize {
            Some(target) => target.saturating_sub(self.prod.occupied_len()),
            None => self.prod.vacant_len(),
        }
    }
}

/// Consumer-side handle passed into [`CoreSendBuffer::new`] and retained
/// inside [`CoreSendBuffer`].
///
/// Although [`CoreSendBuffer`] holds the [`RingBufferCons`] end directly, it
/// shares mutex-protected access to [`SendBufferProducer`] with [`send_task`]
/// so core can install the producer on lazy allocation, swap it atomically
/// during live resizes (or set `pending_resize` to cap writes until enough
/// bytes drain), drop it on idle deallocation, and wake [`send_task`] as bytes
/// are acknowledged.
pub(super) type SendBufferCoreHandle = SharedCoreHandle<SendBufferProducer>;

/// Producer-side handle passed to [`send_task`].
pub(super) type SendBufferWriter = SharedTaskHandle<SendBufferProducer>;

enum CoreSendBufferInner {
    Unallocated {
        capacity: usize,
    },
    Ready {
        buffer: RingBufferCons,
        pending_capacity: Option<usize>,
    },
    /// Socket is shutting down send.
    ///
    /// When shutting down, the buffer may carry an additional vec `extra` that
    /// is used to read _once_ from the zircon socket so that all the data is
    /// readily available to core as the shutdown is processed. `extra` is
    /// treated as data that is read _after_ `buffer`. Once in `ShuttingDown`
    /// the `CoreSendBuffer` must _not_ take in any more bytes, only reading is
    /// allowed.
    ShuttingDown {
        buffer: RingBufferCons,
        extra: Vec<u8>,
        extra_offset: usize,
        target_capacity: usize,
    },
}

impl Debug for CoreSendBufferInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unallocated { capacity } => f
                .debug_struct("CoreSendBufferInner::Unallocated")
                .field("capacity", capacity)
                .finish(),
            Self::Ready { buffer, pending_capacity } => f
                .debug_struct("CoreSendBufferInner::Ready")
                .field("buffer_capacity", &buffer.capacity())
                .field("pending_capacity", pending_capacity)
                .finish_non_exhaustive(),
            Self::ShuttingDown { buffer, extra, extra_offset, target_capacity } => f
                .debug_struct("CoreSendBufferInner::ShuttingDown")
                .field("buffer_capacity", &buffer.capacity())
                .field("target_capacity", target_capacity)
                .field("extra", &extra.len())
                .field("extra_offset", extra_offset)
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct CoreSendBuffer {
    inner: CoreSendBufferInner,
    // Declared last so `inner` drops its ringbuffer half before the handle
    // marks the shared state closed and wakes `send_task`.
    shared: SendBufferCoreHandle,
}

impl CoreSendBuffer {
    pub(super) fn new(capacity: usize, shared: SendBufferCoreHandle) -> Self {
        shared.mark_established();
        shared.wake();
        Self { inner: CoreSendBufferInner::Unallocated { capacity }, shared }
    }

    /// Allocates a new buffer and installs its producer in the shared state.
    ///
    /// Returns `true` if a buffer is now allocated, or `false` if the writer
    /// side was already stopped.
    ///
    /// # Panics
    ///
    /// Panics if the buffer is already allocated or shutting down.
    fn allocate(&mut self) -> bool {
        let Self { inner, shared } = self;
        let capacity = match inner {
            CoreSendBufferInner::Unallocated { capacity } => *capacity,
            CoreSendBufferInner::ShuttingDown { .. } | CoreSendBufferInner::Ready { .. } => {
                panic!("allocate: bad buffer state {self:?}")
            }
        };
        let (producer, cons) = new_ring_buffer(capacity);
        {
            let mut guard = shared.lock();
            match &guard.half {
                TaskHalf::Stopped => return false,
                TaskHalf::Unallocated => {
                    guard.half = TaskHalf::Active(SendBufferProducer::new(producer));
                }
                TaskHalf::Active(_) => unreachable!("send buffer already has an active producer"),
            }
        }
        *inner = CoreSendBufferInner::Ready { buffer: cons, pending_capacity: None };
        true
    }

    /// Live-resizes an allocated send ringbuffer pair to `size`, preserving all
    /// buffered bytes.
    ///
    /// Returns [`ResizeOutcome::Deferred`] if a shrink cannot yet fit the
    /// buffered bytes (`size < occupied`) and must be retried in
    /// [`SendBuffer::mark_read`], or if the send task has already detached its
    /// producer half (so `send_task_shutdown` preserves the target capacity if
    /// it transitions to `ShuttingDown`). Returns [`ResizeOutcome::Applied`]
    /// once the ringbuffer matches `size`.
    fn try_resize(
        shared: &SendBufferCoreHandle,
        buffer: &mut RingBufferCons,
        size: usize,
    ) -> ResizeOutcome {
        if size == buffer.capacity().get() {
            let had_pending_resize = match &mut shared.lock().half {
                TaskHalf::Active(producer) => producer.pending_resize.take().is_some(),
                TaskHalf::Unallocated | TaskHalf::Stopped => false,
            };
            if had_pending_resize {
                shared.wake();
            }
            return ResizeOutcome::Applied;
        }

        let (old_cons, old_prod, should_wake) = {
            let mut guard = shared.lock();
            let producer = match &mut guard.half {
                TaskHalf::Active(producer) => producer,
                TaskHalf::Unallocated | TaskHalf::Stopped => return ResizeOutcome::Deferred,
            };
            let occupied = buffer.occupied_len();
            if size < occupied {
                producer.pending_resize = Some(size);
                return ResizeOutcome::Deferred;
            }
            let (new_prod, new_cons) =
                realloc_ring_buffer(&producer.prod, buffer, size, /* ooo_high_water */ 0);
            let old_cons = std::mem::replace(buffer, new_cons);
            let old_prod = std::mem::replace(&mut producer.prod, new_prod);
            producer.pending_resize = None;
            (old_cons, old_prod, size > occupied)
        };
        // Drop old allocations outside the mutex lock.
        drop(old_cons);
        drop(old_prod);
        if should_wake {
            shared.wake();
        }
        ResizeOutcome::Applied
    }

    /// Deallocates the backing memory for this buffer if it is still empty.
    ///
    /// Returns `true` if deallocated.
    ///
    /// # Panics
    ///
    /// Panics if the buffer is already deallocated or shutting down.
    fn try_dealloc(&mut self) -> bool {
        let Self { inner, shared } = self;
        let (capacity, old_prod) = match inner {
            CoreSendBufferInner::Unallocated { .. } | CoreSendBufferInner::ShuttingDown { .. } => {
                panic!("try_dealloc: bad buffer state {self:?}")
            }
            CoreSendBufferInner::Ready { buffer, pending_capacity } => {
                let mut guard = shared.lock();
                if !buffer.is_empty() {
                    return false;
                }
                let capacity = pending_capacity.unwrap_or_else(|| buffer.capacity().get());
                let old_prod = guard.half.take_active();
                (capacity, old_prod)
            }
        };
        *inner = CoreSendBufferInner::Unallocated { capacity };
        drop(old_prod);
        true
    }
}

impl Buffer for CoreSendBuffer {
    fn limits(&self) -> BufferLimits {
        let Self { inner, shared: _ } = self;
        match inner {
            CoreSendBufferInner::Unallocated { capacity } => {
                BufferLimits { capacity: *capacity, len: 0 }
            }
            CoreSendBufferInner::Ready { buffer, pending_capacity } => {
                let len = buffer.occupied_len();
                let actual_capacity = buffer.capacity().get();
                let capacity = match pending_capacity {
                    // Cap the reported capacity to the pending shrink target
                    // (clamped below at `len` so `capacity >= len` always
                    // holds) to reflect the reduced effective capacity while
                    // draining.
                    Some(pending) => actual_capacity.min(*pending).max(len),
                    None => actual_capacity,
                };
                BufferLimits { capacity, len }
            }
            CoreSendBufferInner::ShuttingDown {
                buffer,
                extra,
                extra_offset,
                target_capacity: _,
            } => {
                let len = buffer.occupied_len() + extra.len() - *extra_offset;
                let capacity = buffer.capacity().get() + extra.len();
                BufferLimits { capacity, len }
            }
        }
    }

    fn target_capacity(&self) -> usize {
        let Self { inner, shared: _ } = self;
        match inner {
            CoreSendBufferInner::Unallocated { capacity } => *capacity,
            CoreSendBufferInner::Ready { buffer, pending_capacity } => match pending_capacity {
                None => buffer.capacity().into(),
                Some(r) => *r,
            },
            CoreSendBufferInner::ShuttingDown {
                buffer: _,
                extra: _,
                extra_offset: _,
                target_capacity,
            } => *target_capacity,
        }
    }

    fn request_capacity(&mut self, size: usize) {
        let Self { inner, shared } = self;
        match inner {
            CoreSendBufferInner::Unallocated { capacity } => {
                *capacity = size;
            }
            CoreSendBufferInner::Ready { buffer, pending_capacity } => {
                *pending_capacity = match Self::try_resize(shared, buffer, size) {
                    ResizeOutcome::Applied => None,
                    ResizeOutcome::Deferred => Some(size),
                };
            }
            CoreSendBufferInner::ShuttingDown {
                buffer: _,
                extra: _,
                extra_offset: _,
                target_capacity,
            } => {
                // When shutting down just store the user request to prevent
                // weirdness over the API but there's no way to fulfill it.
                *target_capacity = size;
            }
        }
    }
}

impl SendBuffer for CoreSendBuffer {
    type Payload<'a> = FragmentedPayload<'a, 3>;
    fn mark_read(&mut self, count: usize) {
        let Self { inner, shared } = self;
        match inner {
            CoreSendBufferInner::Unallocated { capacity: _ } => {}
            CoreSendBufferInner::Ready { buffer, pending_capacity } => {
                assert_eq!(ringbuf::traits::Consumer::skip(buffer, count), count);
                match *pending_capacity {
                    None => {
                        if count > 0 {
                            shared.wake();
                        }
                    }
                    Some(target) => {
                        if buffer.occupied_len() <= target {
                            match Self::try_resize(shared, buffer, target) {
                                ResizeOutcome::Applied => *pending_capacity = None,
                                ResizeOutcome::Deferred => {}
                            }
                        }
                    }
                }
            }
            CoreSendBufferInner::ShuttingDown {
                buffer,
                extra,
                extra_offset,
                target_capacity: _,
            } => {
                // The producer must've been closed by the send task before
                // anything happens on this buffer. This ensures when we're
                // reading the buffer length we're not racing with anything
                // else.
                assert!(!buffer.write_is_held());
                let count = count - ringbuf::traits::Consumer::skip(buffer, count);
                *extra_offset += count;
                assert!(
                    *extra_offset <= extra.len(),
                    "{extra_offset} exceed available length {}",
                    extra.len()
                );
            }
        }
    }

    fn peek_with<'a, F, R>(&'a mut self, offset: usize, f: F) -> R
    where
        F: FnOnce(Self::Payload<'a>) -> R,
    {
        let Self { inner, shared: _ } = self;
        match inner {
            CoreSendBufferInner::Unallocated { capacity: _ } => {
                return f(FragmentedPayload::new_empty());
            }
            CoreSendBufferInner::Ready { buffer, pending_capacity: _ } => {
                let (a, b) = buffer.as_slices();
                if let Some(offset) = offset.checked_sub(a.len()) {
                    f(FragmentedPayload::new_contiguous(&b[offset..]))
                } else {
                    f(FragmentedPayload::from_iter([&a[offset..], b]))
                }
            }
            CoreSendBufferInner::ShuttingDown {
                buffer,
                extra,
                extra_offset,
                target_capacity: _,
            } => {
                let (a, b) = buffer.as_slices();
                let extra = &extra[*extra_offset..];
                match offset.checked_sub(a.len()) {
                    None => {
                        // Offset is in a.
                        f(FragmentedPayload::new([&a[offset..], b, extra]))
                    }
                    Some(b_offset) => match b_offset.checked_sub(b.len()) {
                        // Offset is in b.
                        None => f(FragmentedPayload::from_iter([&b[b_offset..], extra])),
                        // Offset is in extra.
                        Some(extra_offset) => {
                            f(FragmentedPayload::new_contiguous(&extra[extra_offset..]))
                        }
                    },
                }
            }
        }
    }
}

/// Abstracts [`Ctx`] and socket operations so [`send_task`] can be tested
/// without core.
///
/// [`SendTaskArgs`] is the proper production impl.
pub(super) trait SendTaskOps {
    fn do_send(&mut self);
    fn with_send_buffer<R, F: FnOnce(&mut CoreSendBuffer) -> R>(&mut self, f: F) -> Option<R>;
}

pub(super) struct SendTaskArgs<I: IpExt> {
    pub(super) ctx: Ctx,
    pub(super) id: TcpSocketId<I>,
}

#[netstack3_core::context_ip_bounds(I, BindingsCtx)]
impl<I: IpExt> SendTaskOps for SendTaskArgs<I> {
    fn do_send(&mut self) {
        let Self { ctx, id } = self;
        ctx.api().tcp().do_send(id);
    }

    fn with_send_buffer<R, F: FnOnce(&mut CoreSendBuffer) -> R>(&mut self, f: F) -> Option<R> {
        let Self { ctx, id } = self;
        ctx.api().tcp().with_send_buffer(id, f)
    }
}

/// Shuttles bytes from the zircon socket into core buffers.
pub(super) async fn send_task<O: SendTaskOps>(
    socket: Arc<zx::Socket>,
    mut ops: O,
    shutdown_receiver: oneshot::Receiver<oneshot::Sender<()>>,
    writer: SendBufferWriter,
) {
    let handle = fasync::RWHandle::new(&*socket);
    let mut allocated = false;
    let send_loop = async {
        // Wait for core to establish the send buffer before polling the zircon
        // socket; premature peer writes while in `SynSent` or simultaneous-open
        // `SynRcvd` would otherwise observe `ops.with_send_buffer(...) == None`
        // and terminate `send_task` early.
        if !writer.wait_established().await {
            return;
        }
        loop {
            if !allocated {
                let did_alloc = futures::select! {
                    alloc = wait_and_alloc_send_buffer(&handle, &mut ops).fuse() => alloc,
                    () = writer.wait_closed().fuse() => false,
                };
                if !did_alloc {
                    return;
                }
                allocated = true;
            }

            match DriveSendBufferFut::new(&handle, &mut ops, &writer).await {
                DriveSendBufferResult::Shutdown => {
                    return;
                }
                DriveSendBufferResult::NoBuffer => {
                    allocated = false;
                }
            }
        }
    }
    .fuse();

    // We don't want to react to bindings dropping the shutdown sender, so
    // ensure we can't observe that future terminating in case that was dropped.
    let shutdown_receiver = shutdown_receiver.then(|x| async move {
        match x {
            Ok(sender) => sender,
            Err(oneshot::Canceled) => futures::future::pending().await,
        }
    });

    let signal_sender = {
        let mut send_loop = pin!(send_loop);
        let mut shutdown_receiver = pin!(shutdown_receiver);
        // Select biasing on the send loop, if that finishes we can just ignore
        // any outside shutdown requests.
        futures::select_biased! {
            () = send_loop => {
                // Send loop is over we can stop.
                return;
            }
            signal = shutdown_receiver => signal,
        }
    };

    // If we get here, it means application is requesting a send shutdown so we
    // must flush everything we can from the zircon socket and make it available
    // to core before responding and exiting from the send task.
    send_task_shutdown(socket, ops, writer);

    // Notify the bindings task that shutdown has finished. This may fail if the
    // the bindings task was cancelled, e.g. when Netstack is shutting down.
    match signal_sender.send(()) {
        Ok(()) => {}
        Err(()) => warn!("stream socket shutdown receiver closed unexpectedly"),
    }
}

enum DriveSendBufferResult {
    Shutdown,
    NoBuffer,
}

/// A hand-rolled future to drive the send buffer.
///
/// It is easier to reason about the necessary lifetimes via a hand-rolled
/// future.
#[pin_project(project = DriveSendBufferFutProj)]
struct DriveSendBufferFut<'a, O> {
    handle: &'a fasync::RWHandle<&'a zx::Socket>,
    ops: &'a mut O,
    writer: &'a SendBufferWriter,
    last_write: fasync::MonotonicInstant,
    idle_timer_deadline: fasync::MonotonicInstant,
    #[pin]
    idle_timer: fasync::Timer,
}

impl<'a, O> DriveSendBufferFut<'a, O> {
    fn new(
        handle: &'a fasync::RWHandle<&'a zx::Socket>,
        ops: &'a mut O,
        writer: &'a SendBufferWriter,
    ) -> Self {
        let last_write = fasync::MonotonicInstant::now();
        let idle_timer_deadline = zx::MonotonicInstant::INFINITE.into();
        let idle_timer = fasync::Timer::new(idle_timer_deadline);
        Self { handle, ops, writer, last_write, idle_timer_deadline, idle_timer }
    }
}

enum SocketReadOutcome {
    Read,
    NeedReadable,
    BufferFull,
    NoBuffer,
    Shutdown,
}

fn try_read_from_socket(writer: &SendBufferWriter, socket: &zx::Socket) -> SocketReadOutcome {
    let mut guard = writer.lock();
    if guard.is_closed() {
        return SocketReadOutcome::Shutdown;
    }
    let producer = match &mut guard.half {
        TaskHalf::Active(producer) => producer,
        TaskHalf::Unallocated | TaskHalf::Stopped => return SocketReadOutcome::NoBuffer,
    };
    let max_writable = producer.max_writable_bytes();
    if max_writable == 0 {
        return SocketReadOutcome::BufferFull;
    }
    let prod = &mut producer.prod;

    let (a, b) = prod.vacant_slices_mut();
    let a_len = a.len().min(max_writable);
    let b_len = b.len().min(max_writable - a_len);
    let a = &mut a[..a_len];
    let b = &mut b[..b_len];
    assert_ne!(a.len(), 0);

    let a_read = match socket.read_uninit(a).map_err(SocketErrorAction::from) {
        Err(SocketErrorAction::Wait) => return SocketReadOutcome::NeedReadable,
        Err(SocketErrorAction::Shutdown) => return SocketReadOutcome::Shutdown,
        Ok(read) => read.len(),
    };
    let b_read = if a_read == a.len() && !b.is_empty() {
        match socket.read_uninit(b).map_err(SocketErrorAction::from) {
            Ok(read) => read.len(),
            Err(SocketErrorAction::Wait | SocketErrorAction::Shutdown) => 0,
        }
    } else {
        0
    };

    let total_read = a_read + b_read;
    // SAFETY: slices a and b have been initialized by zircon socket reading up
    // to the returned slice length. `prod` is exclusively held under the mutex
    // guard.
    unsafe { prod.advance_write_index(total_read) };
    assert_ne!(total_read, 0);
    SocketReadOutcome::Read
}

impl<'a, O: SendTaskOps> Future for DriveSendBufferFut<'a, O> {
    type Output = DriveSendBufferResult;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let DriveSendBufferFutProj {
            handle,
            ops,
            writer,
            last_write,
            idle_timer_deadline,
            mut idle_timer,
        } = self.project();

        loop {
            match handle.poll_readable(cx) {
                Poll::Ready(r) => {
                    let _: fasync::ReadableState = r.expect("poll readable");
                    match try_read_from_socket(writer, handle.get_ref()) {
                        SocketReadOutcome::Shutdown => {
                            return Poll::Ready(DriveSendBufferResult::Shutdown);
                        }
                        SocketReadOutcome::NoBuffer => {
                            return Poll::Ready(DriveSendBufferResult::NoBuffer);
                        }
                        SocketReadOutcome::Read => {
                            *last_write = fasync::MonotonicInstant::now();
                            ops.do_send();
                            continue;
                        }
                        SocketReadOutcome::BufferFull => {
                            enum BufferWait {
                                Shutdown,
                                NoBuffer,
                                Retry,
                            }
                            match writer.poll_state(cx, |guard| {
                                if guard.is_closed() {
                                    Poll::Ready(BufferWait::Shutdown)
                                } else {
                                    match &guard.half {
                                        TaskHalf::Active(producer) => {
                                            if producer.max_writable_bytes() > 0 {
                                                Poll::Ready(BufferWait::Retry)
                                            } else {
                                                Poll::Pending
                                            }
                                        }
                                        TaskHalf::Unallocated | TaskHalf::Stopped => {
                                            Poll::Ready(BufferWait::NoBuffer)
                                        }
                                    }
                                }
                            }) {
                                Poll::Ready(BufferWait::Shutdown) => {
                                    return Poll::Ready(DriveSendBufferResult::Shutdown);
                                }
                                Poll::Ready(BufferWait::NoBuffer) => {
                                    return Poll::Ready(DriveSendBufferResult::NoBuffer);
                                }
                                Poll::Ready(BufferWait::Retry) => continue,
                                Poll::Pending => return Poll::Pending,
                            }
                        }
                        SocketReadOutcome::NeedReadable => match handle.need_readable(cx) {
                            Poll::Ready(r) => {
                                r.expect("need readable");
                                continue;
                            }
                            Poll::Pending => {}
                        },
                    }
                }
                Poll::Pending => {}
            }

            // If we get here our socket is idle.
            let deadline = *last_write + TCP_IDLE_BUFFER_TIMEOUT;

            // The timer deadline is stashed to avoid resetting the timer more
            // often than needed.
            if deadline != *idle_timer_deadline {
                *idle_timer_deadline = deadline;
                idle_timer.as_mut().reset(deadline);
            }
            // NB: Timer allows us to poll it without crashing even after it's
            // complete. We're avoiding a second atomic read of the timer state
            // by not using its FusedFuture implementation.
            let timer_ready = idle_timer.as_mut().poll(cx).is_ready();

            // Register our waker so core dropping the send buffer (or draining
            // it once the idle timer has fired) wakes us while idling.
            enum IdleAction {
                Shutdown,
                NoBuffer,
                Dealloc,
            }
            let check_idle = |guard: &SharedHalfState<SendBufferProducer>| {
                if guard.is_closed() {
                    Poll::Ready(IdleAction::Shutdown)
                } else {
                    match &guard.half {
                        TaskHalf::Active(producer) => {
                            if timer_ready && producer.prod.is_empty() {
                                Poll::Ready(IdleAction::Dealloc)
                            } else {
                                Poll::Pending
                            }
                        }
                        TaskHalf::Unallocated | TaskHalf::Stopped => {
                            Poll::Ready(IdleAction::NoBuffer)
                        }
                    }
                }
            };
            let idle_action = if timer_ready {
                writer.poll_state(cx, check_idle)
            } else {
                writer.poll_closed(cx, check_idle)
            };
            return match idle_action {
                Poll::Ready(IdleAction::Shutdown) => Poll::Ready(DriveSendBufferResult::Shutdown),
                Poll::Ready(IdleAction::NoBuffer) => Poll::Ready(DriveSendBufferResult::NoBuffer),
                Poll::Ready(IdleAction::Dealloc) => match ops.with_send_buffer(|b| b.try_dealloc())
                {
                    Some(true) => Poll::Ready(DriveSendBufferResult::NoBuffer),
                    Some(false) => continue,
                    // Send buffer is gone, no reason to keep going.
                    None => Poll::Ready(DriveSendBufferResult::Shutdown),
                },
                Poll::Pending => Poll::Pending,
            };
        }
    }
}

/// Waits for `handle` to become readable (or peer-closed) and lazily allocates
/// a send buffer.
///
/// Returns `true` if a send buffer is now allocated and ready to drive, or
/// `false` if the zircon socket peer closed, core dropped the send buffer, or
/// the writer side was already stopped.
async fn wait_and_alloc_send_buffer<O: SendTaskOps>(
    handle: &fasync::RWHandle<&zx::Socket>,
    ops: &mut O,
) -> bool {
    enum ReadableOrClosed {
        Readable,
        Closed,
    }

    let readable_or_closed = futures::future::poll_fn(|ctx| {
        loop {
            // Ignore what fuchsia-async tells us in poll_readable. It may cache
            // state inside it and we want to make sure our object actually has
            // this state either way.
            let _: fasync::ReadableState = futures::ready!(
                handle.poll_readable(ctx).map(|r| r.expect("waiting for readable"))
            );
            // Check if we're actually readable. Pay a syscall here
            // to avoid the buffer allocation.
            match handle.get_ref().wait_one(
                zx::Signals::SOCKET_READABLE | zx::Signals::SOCKET_PEER_CLOSED,
                zx::MonotonicInstant::INFINITE_PAST,
            ) {
                zx::WaitResult::Ok(signals) => {
                    if signals.contains(zx::Signals::SOCKET_READABLE) {
                        return Poll::Ready(ReadableOrClosed::Readable);
                    }
                    if signals.contains(zx::Signals::SOCKET_PEER_CLOSED) {
                        return Poll::Ready(ReadableOrClosed::Closed);
                    }
                    // No signals are set, re-set up our wait.
                }
                zx::WaitResult::TimedOut(_signals) => {}
                e @ zx::WaitResult::Canceled(_) | e @ zx::WaitResult::Err(_) => {
                    panic!("unexpected error reading socket signals {e:?}")
                }
            }
            futures::ready!(handle.need_readable(ctx).map(|r| r.expect("waiting for readable")))
        }
    });

    match readable_or_closed.await {
        ReadableOrClosed::Readable => {
            // Reach into the socket and allocate a new buffer here.
            //
            // If core has dropped its send buffer allocation is skipped and we
            // can shutdown.
            ops.with_send_buffer(|b| b.allocate()).unwrap_or(false)
        }
        ReadableOrClosed::Closed => false,
    }
}

fn send_task_shutdown<O: SendTaskOps>(
    socket: Arc<zx::Socket>,
    mut ops: O,
    writer: SendBufferWriter,
) {
    // Detach any active producer immediately so Core won't attempt to swap it
    // while we drain the zircon socket.
    let cur_prod = writer.detach_and_stop();

    // Disable peer writes before querying the socket so the peer cannot write
    // additional bytes between querying socket info and draining the socket.
    socket
        .set_disposition(
            /* disposition */ None,
            /* disposition_peer */ Some(zx::SocketWriteDisposition::Disabled),
        )
        .expect("set socket peer write disposition");

    // We have to look at the zircon socket to figure out how much data we need
    // to read and prealloc any necessary space.
    let zx::SocketInfo { mut rx_buf_available, .. } = socket.info().expect("zx socket get info");
    if rx_buf_available == 0 {
        // Early exit in case of no data available. Dropping `cur_prod` closes
        // the producer half so Core can finish draining any queued bytes.
        drop(cur_prod);
        return;
    }
    let (mut prod, new_cons) = match cur_prod {
        Some(SendBufferProducer { prod, pending_resize: _ }) => (prod, None),
        None => {
            let (producer, cons) = new_ring_buffer(rx_buf_available);
            (producer, Some(cons))
        }
    };

    // Attempt to read as many bytes as we can from the zircon socket into our
    // available producer slices.
    let (a, b) = prod.vacant_slices_mut();
    let a_len = a.len();
    let b_len = b.len();
    let a_read = if a_len != 0 {
        match socket.read_uninit(a).map_err(SocketErrorAction::from) {
            Ok(read) => read.len(),
            // We're already shutting down and we don't need to consider any waits
            // so consider any errors here as a no bytes available read.
            Err(SocketErrorAction::Wait | SocketErrorAction::Shutdown) => 0,
        }
    } else {
        0
    };
    rx_buf_available -= a_read;
    // Only attempt to read into b if a was completely filled, b is non-empty,
    // and we still have expected available bytes.
    let b_read = if a_read == a_len && b_len != 0 && rx_buf_available != 0 {
        match socket.read_uninit(b).map_err(SocketErrorAction::from) {
            Ok(read) => read.len(),
            // Same as above.
            Err(SocketErrorAction::Wait | SocketErrorAction::Shutdown) => 0,
        }
    } else {
        0
    };
    rx_buf_available -= b_read;
    let shutdown_bytes = a_read + b_read;
    // SAFETY: slices a and b have been initialized by zircon socket
    // reading up to the returned slice length, and b is only read when a was
    // completely filled.
    unsafe { prod.advance_write_index(shutdown_bytes) };
    // Ensure we can't produce anymore bytes from here on.
    std::mem::drop(prod);

    let extra = if rx_buf_available != 0 {
        let mut extra_uninit = vec![MaybeUninit::uninit(); rx_buf_available];
        match socket.read_uninit(&mut extra_uninit[..]).map_err(SocketErrorAction::from) {
            Ok(extra_init) => {
                let read = extra_init.len();
                let (ptr, len, capacity) = extra_uninit.into_raw_parts();

                // Nothing else should be reading from the socket and we've
                // allocated exactly how much we expect to see so we can assert
                // here that the extra vector's length is exactly what we got.
                assert_eq!(read, len);

                // SAFETY:
                // - MaybeUninit<u8> has the same layout as u8.
                // - Assertion above guarantees we've initialized the vector to
                //   its entire length.
                unsafe { Vec::from_raw_parts(ptr as *mut u8, len, capacity) }
            }
            Err(SocketErrorAction::Wait | SocketErrorAction::Shutdown) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let shutdown_bytes = shutdown_bytes + extra.len();

    // We've accumulated all the data that the application has made available
    // now all that remains is pushing it into the core socket and let it drive
    // the connection to completion as needed.

    // We can ignore whether or not a send buffer was configured, given we could
    // be racing now with core state machine progression.
    let _: Option<()> = ops.with_send_buffer(move |b| {
        replace_with::replace_with(&mut b.inner, |b| {
            match b {
                CoreSendBufferInner::Unallocated { capacity } => {
                    let buffer = new_cons.unwrap_or_else(|| {
                        panic!("shutdown missing new consumer for {shutdown_bytes} bytes")
                    });
                    CoreSendBufferInner::ShuttingDown {
                        buffer,
                        extra,
                        extra_offset: 0,
                        target_capacity: capacity,
                    }
                }
                CoreSendBufferInner::ShuttingDown { .. } => {
                    // This should be the only place we're putting the buffer in
                    // shutdown so we shouldn't find the socket with an already
                    // shutdown send buffer.
                    unreachable!("send buffer already shutting down")
                }
                CoreSendBufferInner::Ready { buffer, pending_capacity } => {
                    let target_capacity = match pending_capacity {
                        None => buffer.capacity().get(),
                        Some(r) => r,
                    };
                    let buffer = match new_cons {
                        Some(new_cons) => {
                            // Update the consumer if we had to allocate a new
                            // one. Assert that the previous one did not have
                            // any data in it, otherwise this is dropping data.
                            assert!(buffer.is_empty());
                            new_cons
                        }
                        None => buffer,
                    };
                    CoreSendBufferInner::ShuttingDown {
                        buffer,
                        extra,
                        extra_offset: 0,
                        target_capacity,
                    }
                }
            }
        })
    });
}

enum SocketErrorAction {
    Wait,
    Shutdown,
}

impl From<zx::Status> for SocketErrorAction {
    fn from(value: zx::Status) -> Self {
        match value {
            zx::Status::SHOULD_WAIT => Self::Wait,
            // If the socket is peer closed it means we're racing with socket
            // closure, so we can exit the task loop.
            zx::Status::PEER_CLOSED => Self::Shutdown,
            // BAD_STATE is reported on disposition change, which is caused by a
            // shutdown call. This means we can stop the task from running, core
            // should've discarded the buffers either way.
            zx::Status::BAD_STATE => Self::Shutdown,
            e => panic!("unexpected zircon socket error: {e:?}"),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use std::cell::RefCell;
    use std::ops::Range;
    use std::rc::Rc;

    use proptest::strategy::{Just, Strategy};
    use proptest::test_runner::{Config, TestCaseError};
    use proptest::{prop_assert, prop_assert_eq, proptest};
    use proptest_support::failed_seeds;
    use test_case::test_case;

    // Declare proptests. All functions are extracted to a `prop_`  variant to
    // keep rustfmt happier since it can't look inside this macro.
    proptest! {
        #![proptest_config(Config {
            failure_persistence: failed_seeds!(),
            ..Config::default()
        })]


        #[test]
        fn rcv_buffer_ready_in_order((warm, ops) in (
            0..(TEST_CAPACITY / 2),
            anybuffer::with_payload_ranges())
        ) {
            prop_rcv_buffer_ready_in_order(warm, ops)?
        }

        #[test]
        fn rcv_buffer_ready_out_of_order((warm, ops) in (
            0..TEST_CAPACITY,
            anybuffer::with_payload_ranges().prop_shuffle()
        )) {
            prop_rcv_buffer_ready_out_of_order(warm, ops)?
        }

        #[test]
        fn rcv_buffer_resize_with_out_of_order((warm, ops, new_cap) in (
            0..TEST_CAPACITY,
            anybuffer::with_payload_ranges(),
            1..(TEST_CAPACITY * 3),
        )) {
            prop_rcv_buffer_resize_with_out_of_order(warm, ops, new_cap)?
        }

        #[test]
        fn rcv_task_byte_shuttling(p in (1..=TEST_CAPACITY)){
            prop_rcv_task_byte_shuttling(p)?
        }

        #[test]
        fn send_buffer_ready((warm, seg, ack) in (
            0..TEST_CAPACITY,
            1..=TEST_CAPACITY,
            proptest::bool::ANY,
        )) {
            prop_send_buffer_ready_shutdown(warm, seg, None, ack)?
        }

        #[test]
        fn send_buffer_shutdown((warm, seg, extra, ack) in (
            0..TEST_CAPACITY,
            1..=TEST_CAPACITY,
            1..=TEST_CAPACITY,
            proptest::bool::ANY,
        )) {
            prop_send_buffer_ready_shutdown(warm, seg, Some(extra), ack)?
        }

        #[test]
        fn send_task_byte_shuttling((warm, seg) in (
            0..TEST_CAPACITY,
            1..=TEST_CAPACITY,
        )) {
            prop_send_task_byte_shuttling(warm, seg)?
        }

        #[test]
        fn send_task_shutdown((before, pending, close_peer) in (
            proptest::option::of(((0..TEST_CAPACITY), (0..=TEST_CAPACITY))),
            0..=2*TEST_CAPACITY,
            proptest::bool::ANY,
        )) {
            prop_send_task_shutdown(before, pending, close_peer)?
        }
    }

    const TEST_CAPACITY: usize = 16;
    const TEST_PAYLOAD: [u8; TEST_CAPACITY] =
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];

    fn active_half<H>(half: &TaskHalf<H>) -> &H {
        let TaskHalf::Active(h) = half else { panic!("expected active task half") };
        h
    }

    fn active_half_mut<H>(half: &mut TaskHalf<H>) -> &mut H {
        let TaskHalf::Active(h) = half else { panic!("expected active task half") };
        h
    }

    fn reader_occupied_len(reader: &ReceiveBufferReader) -> usize {
        match &reader.lock().half {
            TaskHalf::Active(c) => c.occupied_len(),
            TaskHalf::Unallocated | TaskHalf::Stopped => 0,
        }
    }

    fn reader_capacity(reader: &ReceiveBufferReader) -> usize {
        active_half(&reader.lock().half).capacity().get()
    }

    fn reader_clone_bytes(reader: &ReceiveBufferReader) -> Vec<u8> {
        let guard = reader.lock();
        clone_ringbuf(active_half(&guard.half))
    }

    fn reader_skip(reader: &ReceiveBufferReader, count: usize) -> usize {
        let mut guard = reader.lock();
        ringbuf::traits::Consumer::skip(active_half_mut(&mut guard.half), count)
    }

    fn prop_rcv_buffer_ready_in_order(
        warm: usize,
        ops: impl IntoIterator<Item = Range<usize>>,
    ) -> Result<(), TestCaseError> {
        // Use half capacity to test partial writes.
        const CAPACITY: usize = TEST_CAPACITY / 2;
        let (mut buffer, reader) = new_ready_receive_buffer(CAPACITY);
        warm_receive_buffer(&mut buffer, &reader, warm);
        prop_assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: CAPACITY });

        let len = ops.into_iter().try_fold(0, |offset, test_range| {
            let wr = buffer.write_at(0, &&TEST_PAYLOAD[test_range.clone()]);
            prop_assert_eq!(wr, test_range.end.min(CAPACITY) - offset);

            prop_assert_eq!(reader_occupied_len(&reader), offset);
            prop_assert_eq!(buffer.limits(), BufferLimits { len: offset, capacity: CAPACITY });

            buffer.make_readable(wr, false);
            let end = wr + offset;
            prop_assert_eq!(reader_occupied_len(&reader), end);
            prop_assert_eq!(reader_clone_bytes(&reader), &TEST_PAYLOAD[0..end]);
            prop_assert_eq!(buffer.limits(), BufferLimits { len: end, capacity: CAPACITY });
            Ok(end)
        })?;
        prop_assert_eq!(reader_skip(&reader, len), len);
        prop_assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: CAPACITY });

        Ok(())
    }

    fn prop_rcv_buffer_ready_out_of_order(
        warm: usize,
        ops: impl IntoIterator<Item = Range<usize>>,
    ) -> Result<(), TestCaseError> {
        let (mut buffer, reader) = new_ready_receive_buffer(TEST_CAPACITY);
        warm_receive_buffer(&mut buffer, &reader, warm);
        prop_assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: TEST_CAPACITY });

        let len = ops.into_iter().try_fold(0, |written, test_range| {
            let wr = buffer.write_at(test_range.start, &&TEST_PAYLOAD[test_range.clone()]);
            prop_assert_eq!(wr, test_range.end - test_range.start);
            Ok(written + wr)
        })?;

        // We have received the ranges possibly out of order, mark readable only
        // once and check that we end up in the right state.
        prop_assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: TEST_CAPACITY });
        buffer.make_readable(len, false);
        prop_assert_eq!(buffer.limits(), BufferLimits { len, capacity: TEST_CAPACITY });

        prop_assert_eq!(reader_clone_bytes(&reader), &TEST_PAYLOAD[0..len]);
        prop_assert_eq!(reader_skip(&reader, len), len);
        prop_assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: TEST_CAPACITY });

        Ok(())
    }

    fn prop_rcv_buffer_resize_with_out_of_order(
        warm: usize,
        [r0, r1, r2]: [Range<usize>; 3],
        new_cap: usize,
    ) -> Result<(), TestCaseError> {
        let (mut buffer, reader) = new_ready_receive_buffer(TEST_CAPACITY);
        warm_receive_buffer(&mut buffer, &reader, warm);

        // Write a readable prefix so wrapped readable bytes exist alongside
        // out-of-order bytes during the resize.
        let wr0 = buffer.write_at(0, &&TEST_PAYLOAD[r0.clone()]);
        prop_assert_eq!(wr0, r0.len());
        buffer.make_readable(wr0, /* has_outstanding */ false);

        // Write `r2` out of order past the `r1` gap.
        let wr2 = buffer.write_at(r1.len(), &&TEST_PAYLOAD[r2.clone()]);
        prop_assert_eq!(wr2, r2.len());

        let ooo_high_water = if wr2 > 0 { r1.len() + wr2 } else { 0 };
        let needed = wr0 + ooo_high_water;

        buffer.request_capacity(new_cap);
        prop_assert_eq!(buffer.target_capacity(), new_cap);
        let deferred = new_cap < needed;
        let current_cap = if deferred { TEST_CAPACITY } else { new_cap };
        let expected_limits_cap = if deferred { new_cap.max(wr0) } else { new_cap };
        prop_assert_eq!(buffer.limits(), BufferLimits { len: wr0, capacity: expected_limits_cap });
        prop_assert_eq!(reader_capacity(&reader), current_cap);

        // Fill the `r1` gap and mark both `r1` and `r2` readable. If `r2` was
        // empty and `new_cap` shrunk immediately below `r0.len() + r1.len()`,
        // `write_at` truncates `r1` to the remaining vacant space.
        let expected_wr1 = r1.len().min(current_cap - wr0);
        let wr1 = buffer.write_at(0, &&TEST_PAYLOAD[r1.clone()]);
        prop_assert_eq!(wr1, expected_wr1);
        let newly_readable = wr1 + wr2;
        buffer.make_readable(newly_readable, /* has_outstanding */ false);

        let total_len = wr0 + newly_readable;
        let expected_limits_cap = if deferred { new_cap.max(total_len) } else { new_cap };
        prop_assert_eq!(
            buffer.limits(),
            BufferLimits { len: total_len, capacity: expected_limits_cap }
        );
        prop_assert_eq!(reader_capacity(&reader), current_cap);
        prop_assert_eq!(reader_clone_bytes(&reader), &TEST_PAYLOAD[0..total_len]);

        if deferred {
            let to_drain = total_len - new_cap;
            prop_assert_eq!(reader_skip(&reader, to_drain), to_drain);
            buffer.make_readable(0, /* has_outstanding */ false);
            prop_assert_eq!(buffer.limits(), BufferLimits { len: new_cap, capacity: new_cap });
            prop_assert_eq!(reader_capacity(&reader), new_cap);
            prop_assert_eq!(reader_clone_bytes(&reader), &TEST_PAYLOAD[to_drain..total_len]);
            prop_assert_eq!(reader_skip(&reader, new_cap), new_cap);
        } else {
            prop_assert_eq!(reader_skip(&reader, total_len), total_len);
        }
        prop_assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: new_cap });
        Ok(())
    }

    fn prop_rcv_task_byte_shuttling(partial_read: usize) -> Result<(), TestCaseError> {
        // Set up a buffer and a zircon socket that is full enough to cause
        // partial writes by the read task. The happy byte-shuttling case is
        // covered by integration tests.
        let mut executor = fasync::TestExecutor::new_with_fake_time();
        let (mut buffer, reader) = new_receive_buffer_and_reader(TEST_CAPACITY);
        let (socket, task_socket) = zx::Socket::create_stream();

        let zx::SocketInfo { rx_buf_max, .. } = socket.info().unwrap();
        let socket_preamble = rx_buf_max - partial_read;
        let total_msg = std::iter::repeat(0xAA)
            .take(socket_preamble)
            .chain(TEST_PAYLOAD)
            .chain(TEST_PAYLOAD)
            .collect::<Vec<_>>();
        let mut recvbuf = vec![0u8; total_msg.len()];
        prop_assert_eq!(task_socket.write(&total_msg[..socket_preamble]), Ok(socket_preamble));

        let rcv_task = receive_task(Arc::new(task_socket), (), reader);
        let mut rcv_task = pin!(rcv_task);

        prop_assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);

        let mut send_slice = &total_msg[socket_preamble..];
        let mut recv_slice = &mut recvbuf[..];

        while !send_slice.is_empty() {
            let wr = buffer.write_at(0, &send_slice);
            prop_assert!(wr != 0, "test can't make progress");

            buffer.make_readable(wr, false);
            prop_assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);
            prop_assert_eq!(socket.read(&mut recv_slice[..partial_read]), Ok(partial_read));
            send_slice = &send_slice[wr..];
            recv_slice = &mut recv_slice[partial_read..];
        }
        // We managed to send TEST_PAYLOAD twice over the socket, read
        // everything else now and check that the data is correct.
        let in_buffer = buffer.limits().len;
        let in_socket = recv_slice.len() - in_buffer;
        prop_assert_eq!(socket.read(recv_slice), Ok(in_socket));
        prop_assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);
        if in_buffer != 0 {
            prop_assert_eq!(socket.read(&mut recv_slice[in_socket..]), Ok(in_buffer));
        }

        // Most of the buffer is basically trash, just compare the tail of the
        // buffers to avoid comparing the entire buffer which is ~256K long to
        // match the zircon socket.
        let buffer_tail = total_msg.len() - TEST_PAYLOAD.len() * 2 - partial_read;
        prop_assert_eq!(&total_msg[buffer_tail..], &recvbuf[buffer_tail..]);

        // Dropping buffer causes receive task to end.
        drop(buffer);
        prop_assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Ready(()));

        Ok(())
    }

    fn prop_send_buffer_ready_shutdown(
        warm: usize,
        segment: usize,
        extra: Option<usize>,
        ack: bool,
    ) -> Result<(), TestCaseError> {
        let (mut producer, mut cons) = new_ring_buffer(TEST_CAPACITY);
        // Prime the buffer with `warm` bytes` so we exercise the ring buffer
        // split slices.
        prop_assert_eq!(producer.push_iter(std::iter::repeat(0xAA).take(warm)), warm);
        prop_assert_eq!(ringbuf::traits::Consumer::skip(&mut cons, warm), warm);

        prop_assert_eq!(producer.push_slice(&TEST_PAYLOAD), TEST_PAYLOAD.len());

        let (core_handle, writer) = SendBufferCoreHandle::new_pair();
        let inner = match extra {
            Some(extra) => {
                drop(producer);
                CoreSendBufferInner::ShuttingDown {
                    buffer: cons,
                    extra: (&TEST_PAYLOAD[..extra]).to_vec(),
                    extra_offset: 0,
                    target_capacity: TEST_CAPACITY,
                }
            }
            None => {
                writer.lock().half = TaskHalf::Active(SendBufferProducer::new(producer));
                CoreSendBufferInner::Ready { buffer: cons, pending_capacity: None }
            }
        };
        let mut buffer = CoreSendBuffer { inner, shared: core_handle };

        let expect = TEST_PAYLOAD
            .into_iter()
            .chain((&TEST_PAYLOAD[..extra.unwrap_or(0)]).iter().copied())
            .collect::<Vec<_>>();
        let mut read = vec![0xBB; expect.len()];

        prop_assert_eq!(buffer.limits().len, expect.len());

        let mut read_offset = 0;
        let mut buffer_offset = 0;
        while read_offset != read.len() {
            let read_end = (read_offset + segment).min(read.len());
            buffer.peek_with(buffer_offset, |pl| {
                pl.partial_copy(0, &mut read[read_offset..read_end]);
            });
            prop_assert_eq!(&read[read_offset..read_end], &expect[read_offset..read_end]);

            let did_read = read_end - read_offset;
            read_offset = read_end;

            if ack {
                buffer.mark_read(did_read);
                prop_assert_eq!(buffer.limits().len, read.len() - read_end);
                // NB: Producer must be dropped for the shutting down buffer
                // case, since we don't allow any more bytes to be produced
                // there.
                match &writer.lock().half {
                    TaskHalf::Active(producer) => {
                        prop_assert_eq!(producer.prod.vacant_len(), read_offset);
                    }
                    TaskHalf::Unallocated | TaskHalf::Stopped => {}
                }
            } else {
                buffer_offset += did_read;
            }
        }
        prop_assert_eq!(read, expect);
        Ok(())
    }

    fn prop_send_task_byte_shuttling(warm: usize, seg: usize) -> Result<(), TestCaseError> {
        let mut executor = fasync::TestExecutor::new_with_fake_time();

        let (core_handle, writer) = SendBufferCoreHandle::new_pair();
        let buffer = CoreSendBuffer::new(TEST_CAPACITY, core_handle);
        let buffer = Rc::new(RefCell::new(Some(buffer)));
        let (socket, task_socket) = zx::Socket::create_stream();
        let (_shutdown_sender, shutdown_receiver) = oneshot::channel();
        let send_task =
            send_task(Arc::new(task_socket), Rc::clone(&buffer), shutdown_receiver, writer);
        let mut send_task = pin!(send_task);

        if warm != 0 {
            let warm_buff = std::iter::repeat(0xAA).take(warm).collect::<Vec<u8>>();
            prop_assert_eq!(socket.write(&warm_buff), Ok(warm));
            prop_assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
            {
                let mut buffer_opt = buffer.borrow_mut();
                let buffer = buffer_opt.as_mut().unwrap();
                let inner = match &buffer.inner {
                    CoreSendBufferInner::Ready { buffer, pending_capacity: _ } => buffer,
                    s => return Err(TestCaseError::fail(format!("bad buffer state {s:?}"))),
                };
                prop_assert_eq!(inner.write_index(), warm);
                buffer.mark_read(warm);
            }
        }

        prop_assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        let expect = [&TEST_PAYLOAD[..], &TEST_PAYLOAD[..]].concat();
        prop_assert_eq!(socket.write(&expect), Ok(expect.len()));

        // Loop until we've accumulated `expect` in our send buffer.
        let mut received = vec![0u8; expect.len()];
        let mut received_offset = 0;
        while received_offset != received.len() {
            prop_assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
            let mut buffer_opt = buffer.borrow_mut();
            let buffer = buffer_opt.as_mut().unwrap();
            match &buffer.inner {
                CoreSendBufferInner::Ready { .. } => {}
                s => return Err(TestCaseError::fail(format!("bad buffer state {s:?}"))),
            }
            let expect_len = TEST_CAPACITY.min(received.len() - received_offset);
            prop_assert_eq!(buffer.limits().len, expect_len);

            let received_end = received.len().min(received_offset + seg);
            buffer
                .peek_with(0, |f| f.partial_copy(0, &mut received[received_offset..received_end]));
            let mark_read = received_end - received_offset;
            buffer.mark_read(mark_read);
            prop_assert_eq!(buffer.limits().len, expect_len - mark_read);
            received_offset = received_end;
        }

        prop_assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        prop_assert_eq!(buffer.borrow().as_ref().unwrap().limits().len, 0);
        prop_assert_eq!(received, expect);

        // Drop the core send buffer; tx task should finish.
        let _: CoreSendBuffer = buffer.borrow_mut().take().unwrap();
        prop_assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Ready(()));
        Ok(())
    }

    fn prop_send_task_shutdown(
        before: Option<(usize, usize)>,
        pending: usize,
        close_peer: bool,
    ) -> Result<(), TestCaseError> {
        let mut expect = vec![];

        let (core_handle, writer) = SendBufferCoreHandle::new_pair();
        let mut buffer = CoreSendBuffer::new(TEST_CAPACITY, core_handle);
        if let Some((warm, in_buffer)) = before {
            prop_assert!(buffer.allocate());
            {
                let mut guard = writer.lock();
                let prod = &mut active_half_mut(&mut guard.half).prod;
                prop_assert_eq!(prod.push_iter(std::iter::repeat(0xAA).take(warm)), warm);
            }
            buffer.mark_read(warm);

            let in_buffer = &TEST_PAYLOAD[..in_buffer];
            expect.extend_from_slice(in_buffer);
            {
                let mut guard = writer.lock();
                let prod = &mut active_half_mut(&mut guard.half).prod;
                prop_assert_eq!(prod.push_slice(in_buffer), in_buffer.len());
            }
        }

        // Use a different slice for what goes into extra so alignment to
        // capacity doesn't hide problems.
        let pending =
            TEST_PAYLOAD.into_iter().cycle().map(|x| x | 0x80).take(pending).collect::<Vec<_>>();
        expect.extend_from_slice(&pending[..]);

        let buffer = Rc::new(RefCell::new(Some(buffer)));
        let (socket, task_socket) = zx::Socket::create_stream();
        prop_assert_eq!(socket.write(&pending[..]), Ok(pending.len()));
        let peer_socket = if close_peer {
            drop(socket);
            None
        } else {
            Some(socket)
        };

        let task_socket = Arc::new(task_socket);
        super::send_task_shutdown(Arc::clone(&task_socket), Rc::clone(&buffer), writer);
        if let Some(peer_socket) = peer_socket {
            // Keep task_socket alive so the write observes the disabled
            // disposition (BAD_STATE) rather than PEER_CLOSED.
            prop_assert_eq!(peer_socket.write(&[0u8]), Err(zx::Status::BAD_STATE));
        }
        drop(task_socket);
        let mut buffer = Rc::try_unwrap(buffer).unwrap().into_inner().unwrap();
        if !pending.is_empty() {
            let (buffer, extra) = match &buffer.inner {
                CoreSendBufferInner::ShuttingDown {
                    buffer,
                    extra,
                    extra_offset: _,
                    target_capacity: _,
                } => (buffer, extra),
                b => return Err(TestCaseError::fail(format!("bad buffer state {b:?}"))),
            };
            let expect_buffer_len = expect.len().min(buffer.capacity().get());
            prop_assert_eq!(buffer.occupied_len(), expect_buffer_len);
            prop_assert_eq!(extra.len(), expect.len() - expect_buffer_len);
        }

        let mut got = vec![0xAAu8; expect.len()];
        buffer.peek_with(0, |p| p.partial_copy(0, &mut got[..]));
        prop_assert_eq!(got, expect);
        Ok(())
    }

    #[test]
    fn rcv_buffer_update_capacity() {
        let (mut buffer, reader) = new_receive_buffer_and_reader(TEST_CAPACITY / 2);
        assert_eq!(buffer.target_capacity(), TEST_CAPACITY / 2);
        // Requesting capacity in unallocated state takes effect immediately.
        assert_matches!(&buffer.inner, CoreReceiveBufferInner::Unallocated { .. });
        buffer.request_capacity(TEST_CAPACITY);
        assert_eq!(buffer.target_capacity(), TEST_CAPACITY);
        assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: TEST_CAPACITY });

        force_receive_buffer_ready(&mut buffer);
        assert_eq!(buffer.target_capacity(), TEST_CAPACITY);
        assert_eq!(reader_capacity(&reader), TEST_CAPACITY);

        const CAP1: usize = 2;
        const CAP2: usize = 4;
        const CAP3: usize = 8;

        // Updating capacity on an empty buffer takes effect immediately.
        buffer.request_capacity(CAP1);
        assert_eq!(buffer.target_capacity(), CAP1);
        assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: CAP1 });
        assert_eq!(reader_capacity(&reader), CAP1);

        // Growing while there are out-of-order bytes takes effect immediately
        // and preserves the out-of-order bytes.
        const PAYLOAD: &[u8] = &[1, 2];
        assert_eq!(buffer.write_at(0, &PAYLOAD), PAYLOAD.len());
        buffer.request_capacity(CAP2);
        assert_eq!(buffer.target_capacity(), CAP2);
        assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: CAP2 });
        assert_eq!(reader_capacity(&reader), CAP2);

        buffer.request_capacity(CAP3);
        assert_eq!(buffer.target_capacity(), CAP3);
        assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: CAP3 });
        assert_eq!(reader_capacity(&reader), CAP3);

        buffer.make_readable(1, /* has_outstanding */ true);
        buffer.make_readable(1, /* has_outstanding */ false);
        assert_eq!(reader_clone_bytes(&reader), PAYLOAD);

        // Shrinking below occupied bytes defers the resize until bytes drain
        // and `make_readable` runs, while immediately capping `limits()` to
        // `max(target, len)` and reporting the target capacity.
        buffer.request_capacity(1);
        assert_eq!(buffer.target_capacity(), 1);
        assert_eq!(buffer.limits(), BufferLimits { len: PAYLOAD.len(), capacity: PAYLOAD.len() });
        assert_eq!(reader_capacity(&reader), CAP3);
        assert_eq!(reader_skip(&reader, 1), 1);
        assert_eq!(buffer.limits(), BufferLimits { len: 1, capacity: 1 });
        assert_eq!(reader_capacity(&reader), CAP3);
        buffer.make_readable(0, /* has_outstanding */ false);
        assert_eq!(buffer.limits(), BufferLimits { len: 1, capacity: 1 });
        assert_eq!(reader_capacity(&reader), 1);
        assert_eq!(reader_clone_bytes(&reader), &PAYLOAD[1..]);

        // `try_dealloc` preserves a pending shrink target once drained.
        buffer.request_capacity(CAP1);
        assert_eq!(buffer.write_at(0, &&PAYLOAD[..1]), 1);
        buffer.make_readable(1, /* has_outstanding */ false);
        buffer.request_capacity(1);
        assert_eq!(reader_skip(&reader, 2), 2);
        buffer.try_dealloc();
        assert_matches!(&buffer.inner, CoreReceiveBufferInner::Unallocated { capacity: 1 });

        // After dropping the buffer the shared state is marked closed.
        drop(buffer);
        assert_eq!(reader.lock().core, CoreState::Closed);
    }

    #[test]
    fn rcv_task_resize_while_blocked_on_socket() {
        let mut executor = fasync::TestExecutor::new();
        const INITIAL_CAP: usize = 8;
        const SHRUNK_CAP: usize = 4;
        let (buffer, reader) = new_ready_receive_buffer(INITIAL_CAP);
        let buffer = Rc::new(RefCell::new(buffer));
        let (socket, task_socket) = zx::Socket::create_stream();

        // Fill the zircon socket so `receive_task` stalls in `wait_writable`.
        let zx::SocketInfo { rx_buf_max, .. } = socket.info().unwrap();
        let fill = vec![0xAAu8; rx_buf_max];
        assert_eq!(task_socket.write(&fill), Ok(rx_buf_max));

        let rcv_task = receive_task(Arc::new(task_socket), Rc::clone(&buffer), reader);
        let mut rcv_task = pin!(rcv_task);

        let payload = &TEST_PAYLOAD[..INITIAL_CAP];
        {
            let mut buffer = buffer.borrow_mut();
            assert_eq!(buffer.write_at(0, &payload), INITIAL_CAP);
            buffer.make_readable(INITIAL_CAP, /* has_outstanding */ false);
        }
        assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);

        // Defer a shrink, let `receive_task` drain half while staying blocked
        // on the full socket, then trigger the resize while it waits.
        buffer.borrow_mut().request_capacity(SHRUNK_CAP);
        let mut read_buf = vec![0u8; SHRUNK_CAP];
        assert_eq!(socket.read(&mut read_buf), Ok(SHRUNK_CAP));
        assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);
        assert_eq!(
            buffer.borrow().limits(),
            BufferLimits { len: SHRUNK_CAP, capacity: SHRUNK_CAP }
        );
        assert_matches!(
            &buffer.borrow().inner,
            CoreReceiveBufferInner::Ready { buffer, pending_capacity: Some(SHRUNK_CAP), .. }
                if buffer.capacity().get() == INITIAL_CAP
        );

        buffer.borrow_mut().make_readable(0, /* has_outstanding */ false);
        assert_eq!(
            buffer.borrow().limits(),
            BufferLimits { len: SHRUNK_CAP, capacity: SHRUNK_CAP }
        );
        assert_matches!(
            &buffer.borrow().inner,
            CoreReceiveBufferInner::Ready { buffer, pending_capacity: None, .. }
                if buffer.capacity().get() == SHRUNK_CAP
        );

        // Drain the zircon socket and verify `receive_task` picks up the
        // resized ringbuffer and delivers all bytes in order.
        let mut remainder = vec![0u8; rx_buf_max];
        assert_eq!(socket.read(&mut remainder), Ok(rx_buf_max));
        assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);
        assert_eq!(buffer.borrow().limits(), BufferLimits { len: 0, capacity: SHRUNK_CAP });

        let mut tail = [0u8; SHRUNK_CAP];
        assert_eq!(socket.read(&mut tail), Ok(SHRUNK_CAP));
        assert_eq!(&remainder[rx_buf_max - SHRUNK_CAP..], &payload[..SHRUNK_CAP]);
        assert_eq!(&tail[..], &payload[SHRUNK_CAP..]);
    }

    #[test]
    fn rcv_buffer_pending_shrink_applied_when_make_readable_clears_ooo() {
        const INITIAL_CAP: usize = 8;
        const SHRUNK_CAP: usize = 4;
        let (mut buffer, reader) = new_ready_receive_buffer(INITIAL_CAP);

        // Write an in-order prefix and an out-of-order segment past `SHRUNK_CAP`.
        let prefix = &TEST_PAYLOAD[..2];
        let ooo = &TEST_PAYLOAD[4..6];
        assert_eq!(buffer.write_at(0, &prefix), prefix.len());
        assert_eq!(buffer.write_at(4, &ooo), ooo.len());

        // Shrink is deferred while `ooo_high_water` (6) exceeds `SHRUNK_CAP`,
        // while `limits()` already caps reported capacity to `SHRUNK_CAP`.
        buffer.request_capacity(SHRUNK_CAP);
        assert_eq!(buffer.target_capacity(), SHRUNK_CAP);
        assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: SHRUNK_CAP });
        assert_eq!(reader_capacity(&reader), INITIAL_CAP);

        // Marking the prefix readable with `has_outstanding == false` clears
        // `ooo_high_water`, so the pending shrink is applied immediately.
        buffer.make_readable(prefix.len(), /* has_outstanding */ false);
        assert_eq!(buffer.limits(), BufferLimits { len: prefix.len(), capacity: SHRUNK_CAP });
        assert_eq!(reader_capacity(&reader), SHRUNK_CAP);
        assert_eq!(reader_clone_bytes(&reader), prefix);
    }

    #[test]
    fn rcv_buffer_cancel_pending_shrink() {
        const INITIAL_CAP: usize = 8;
        const SHRUNK_CAP: usize = 2;
        let (mut buffer, reader) = new_ready_receive_buffer(INITIAL_CAP);

        let payload = &TEST_PAYLOAD[..6];
        assert_eq!(buffer.write_at(0, &payload), payload.len());
        buffer.make_readable(payload.len(), /* has_outstanding */ false);

        buffer.request_capacity(SHRUNK_CAP);
        assert_eq!(buffer.target_capacity(), SHRUNK_CAP);
        assert_eq!(buffer.limits(), BufferLimits { len: payload.len(), capacity: payload.len() });

        // Requesting the current capacity cancels the pending shrink.
        buffer.request_capacity(INITIAL_CAP);
        assert_eq!(buffer.target_capacity(), INITIAL_CAP);
        assert_eq!(buffer.limits(), BufferLimits { len: payload.len(), capacity: INITIAL_CAP });

        // Draining below `SHRUNK_CAP` leaves capacity at `INITIAL_CAP`.
        assert_eq!(reader_skip(&reader, payload.len()), payload.len());
        buffer.make_readable(0, /* has_outstanding */ false);
        assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: INITIAL_CAP });
        assert_eq!(reader_capacity(&reader), INITIAL_CAP);
    }

    #[test]
    fn rcv_buffer_write_at_transitions_unallocated_to_defunct_when_task_stopped() {
        let (mut buffer, reader) = new_receive_buffer_and_reader(TEST_CAPACITY);
        assert_matches!(&buffer.inner, CoreReceiveBufferInner::Unallocated { .. });

        // Dropping the reader transitions the shared half to `TaskHalf::Stopped`.
        drop(reader);

        assert_eq!(buffer.write_at(0, &&TEST_PAYLOAD[..]), 0);
        assert_matches!(&buffer.inner, CoreReceiveBufferInner::Defunct);
        assert_eq!(buffer.limits(), BufferLimits { len: 0, capacity: 0 });
        assert_eq!(buffer.target_capacity(), 0);
    }

    #[test]
    fn receive_task_discard_on_idle() {
        let mut executor = fasync::TestExecutor::new_with_fake_time();
        let (buffer, reader) = new_receive_buffer_and_reader(TEST_CAPACITY);
        let (socket, task_socket) = zx::Socket::create_stream();
        let buffer = Rc::new(RefCell::new(buffer));
        let rcv_task = receive_task(Arc::new(task_socket), Rc::clone(&buffer), reader);
        let mut rcv_task = pin!(rcv_task);
        assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);
        assert_matches!(&buffer.borrow().inner, CoreReceiveBufferInner::Unallocated { .. });

        // Do some rounds of receiving data and hitting idle to show
        // deallocation and reallocation.
        const ROUNDS: usize = 3;
        for round in 0..ROUNDS {
            {
                let mut buffer = buffer.borrow_mut();
                let subslice = &TEST_PAYLOAD[round * 2..round * 2 + 2];
                assert_eq!(buffer.write_at(0, &subslice), subslice.len());
                let has_outstanding = true;
                // Only have of the buffer is made readable.
                buffer.make_readable(1, has_outstanding);
            }
            assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);
            assert_matches!(&buffer.borrow().inner, CoreReceiveBufferInner::Ready { .. });

            // Task should be waiting for an idle state.
            let next_wake =
                fasync::TestExecutor::next_timer().expect("should be waiting on a timer");
            assert_eq!(next_wake, executor.now() + TCP_IDLE_BUFFER_TIMEOUT);
            executor.set_fake_time(next_wake);

            // We have hit an idle timeout but we still have outstanding data,
            // we can't deallocate the buffer.
            assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);
            assert_matches!(&buffer.borrow().inner, CoreReceiveBufferInner::Ready { .. });
            // No new idle timer is installed because of this failed attempt.
            assert_eq!(fasync::TestExecutor::next_timer(), None);

            // Make more data available, but without any out of order bytes.
            let has_outstanding = false;
            buffer.borrow_mut().make_readable(1, has_outstanding);

            assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);
            assert_matches!(&buffer.borrow().inner, CoreReceiveBufferInner::Ready { .. });
            let next_wake =
                fasync::TestExecutor::next_timer().expect("should be waiting on a timer");
            assert_eq!(next_wake, executor.now() + TCP_IDLE_BUFFER_TIMEOUT);
            executor.set_fake_time(next_wake);

            assert_eq!(executor.run_until_stalled(&mut rcv_task), Poll::Pending);
            let capacity = assert_matches!(
                &buffer.borrow().inner,
                CoreReceiveBufferInner::Unallocated { capacity } => *capacity
            );
            assert_eq!(capacity, TEST_CAPACITY);
            assert_eq!(fasync::TestExecutor::next_timer(), None);
        }

        const EXPECT_BYTES: usize = ROUNDS * 2;
        let mut app_buffer = [0u8; EXPECT_BYTES + 1];
        assert_eq!(socket.read(&mut app_buffer), Ok(EXPECT_BYTES));
        assert_eq!(&app_buffer[..EXPECT_BYTES], &TEST_PAYLOAD[..EXPECT_BYTES]);
    }

    #[test]
    fn send_task_change_capacity() {
        let mut executor = fasync::TestExecutor::new_with_fake_time();

        const CAP1: usize = TEST_CAPACITY;
        const CAP2: usize = CAP1 + 4;
        const CAP3: usize = CAP2 + 4;
        const CAP4: usize = CAP3 + 8;
        const CAP_SHRINK: usize = TEST_CAPACITY / 2;

        let (core_handle, writer) = SendBufferCoreHandle::new_pair();
        let buffer = CoreSendBuffer::new(CAP1, core_handle);
        let buffer = Rc::new(RefCell::new(Some(buffer)));
        let (socket, task_socket) = zx::Socket::create_stream();
        let (_shutdown_sender, shutdown_receiver) = oneshot::channel();
        let send_task =
            send_task(Arc::new(task_socket), Rc::clone(&buffer), shutdown_receiver, writer);
        let mut send_task = pin!(send_task);

        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);

        // Buffer is still not allocated.
        assert_matches!(
            &buffer.borrow().as_ref().unwrap().inner,
            CoreSendBufferInner::Unallocated { .. }
        );
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: 0, capacity: CAP1 }
        );
        assert_eq!(buffer.borrow().as_ref().unwrap().target_capacity(), CAP1);
        buffer.borrow_mut().as_mut().unwrap().request_capacity(CAP2);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: 0, capacity: CAP2 }
        );
        assert_eq!(buffer.borrow().as_ref().unwrap().target_capacity(), CAP2);

        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        assert_matches!(
            &buffer.borrow().as_ref().unwrap().inner,
            CoreSendBufferInner::Unallocated { .. }
        );

        // Send something to allocate the buffer.
        assert_eq!(socket.write(&TEST_PAYLOAD), Ok(TEST_PAYLOAD.len()));
        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        buffer.borrow_mut().as_mut().unwrap().mark_read(TEST_PAYLOAD.len());
        assert_matches!(
            &buffer.borrow().as_ref().unwrap().inner,
            CoreSendBufferInner::Ready { .. }
        );
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: 0, capacity: CAP2 }
        );

        // Growing an empty buffer takes effect immediately.
        buffer.borrow_mut().as_mut().unwrap().request_capacity(CAP3);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: 0, capacity: CAP3 }
        );
        assert_eq!(buffer.borrow().as_ref().unwrap().target_capacity(), CAP3);

        // Fill the buffer completely with more data than CAP3, so send_task
        // parks waiting for vacant space.
        let big_payload = [&TEST_PAYLOAD[..], &TEST_PAYLOAD[..]].concat();
        assert_eq!(socket.write(&big_payload), Ok(big_payload.len()));
        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: CAP3, capacity: CAP3 }
        );

        // Growing a full buffer takes effect immediately without draining,
        // preserves existing bytes, and wakes send_task to pull remaining bytes
        // from the zircon socket.
        buffer.borrow_mut().as_mut().unwrap().request_capacity(CAP4);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: CAP3, capacity: CAP4 }
        );
        assert_eq!(buffer.borrow().as_ref().unwrap().target_capacity(), CAP4);

        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: big_payload.len(), capacity: CAP4 }
        );
        let got = buffer.borrow_mut().as_mut().unwrap().peek_with(0, |p| p.to_vec());
        assert_eq!(got, big_payload);

        // Shrinking below occupied_len defers the allocation shrink until
        // mark_read drains enough bytes, while immediately capping `limits()`
        // to `max(target, len)` and reporting `target_capacity`.
        buffer.borrow_mut().as_mut().unwrap().request_capacity(CAP_SHRINK);
        assert_eq!(buffer.borrow().as_ref().unwrap().target_capacity(), CAP_SHRINK);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: big_payload.len(), capacity: big_payload.len() }
        );
        assert_matches!(
            &buffer.borrow().as_ref().unwrap().inner,
            CoreSendBufferInner::Ready { buffer, pending_capacity: Some(CAP_SHRINK) }
                if buffer.capacity().get() == CAP4
        );

        // Queue extra bytes on the zircon socket while the shrink is pending.
        // Because `occupied > CAP_SHRINK`, `max_writable_bytes` must cap reads
        // at 0 and keep `send_task` parked even after a partial drain that
        // stays above `CAP_SHRINK`.
        let extra = &TEST_PAYLOAD[..CAP_SHRINK];
        assert_eq!(socket.write(extra), Ok(extra.len()));
        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: big_payload.len(), capacity: big_payload.len() }
        );

        let partial_drain = 4;
        assert!(big_payload.len() - partial_drain > CAP_SHRINK);
        buffer.borrow_mut().as_mut().unwrap().mark_read(partial_drain);
        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits {
                len: big_payload.len() - partial_drain,
                capacity: big_payload.len() - partial_drain,
            }
        );
        assert_matches!(
            &buffer.borrow().as_ref().unwrap().inner,
            CoreSendBufferInner::Ready { buffer, pending_capacity: Some(CAP_SHRINK) }
                if buffer.capacity().get() == CAP4
        );

        // Draining strictly below `CAP_SHRINK` applies the shrink immediately
        // and wakes `send_task` to resume reading up to `CAP_SHRINK` bytes.
        let kept_from_big = CAP_SHRINK - 2;
        let to_drain = big_payload.len() - partial_drain - kept_from_big;
        buffer.borrow_mut().as_mut().unwrap().mark_read(to_drain);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: kept_from_big, capacity: CAP_SHRINK }
        );
        assert_matches!(
            &buffer.borrow().as_ref().unwrap().inner,
            CoreSendBufferInner::Ready { buffer, pending_capacity: None }
                if buffer.capacity().get() == CAP_SHRINK
        );
        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: CAP_SHRINK, capacity: CAP_SHRINK }
        );
        let expected_after_shrink =
            [&big_payload[big_payload.len() - kept_from_big..], &extra[..2]].concat();
        assert_eq!(
            buffer.borrow_mut().as_mut().unwrap().peek_with(0, |p| p.to_vec()),
            expected_after_shrink
        );

        // Drain the rest of `extra` so the buffer is empty at `CAP_SHRINK`.
        buffer.borrow_mut().as_mut().unwrap().mark_read(CAP_SHRINK);
        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: extra.len() - 2, capacity: CAP_SHRINK }
        );
        assert_eq!(buffer.borrow_mut().as_mut().unwrap().peek_with(0, |p| p.to_vec()), &extra[2..]);
        buffer.borrow_mut().as_mut().unwrap().mark_read(extra.len() - 2);

        // Also verify cancelling a pending shrink wakes `send_task` to resume
        // reading up to the current capacity.
        let fill = &TEST_PAYLOAD[..CAP_SHRINK];
        let more = &TEST_PAYLOAD[CAP_SHRINK..CAP_SHRINK + 4];
        assert_eq!(socket.write(fill), Ok(fill.len()));
        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: CAP_SHRINK, capacity: CAP_SHRINK }
        );
        buffer.borrow_mut().as_mut().unwrap().request_capacity(CAP_SHRINK / 2);
        assert_eq!(socket.write(more), Ok(more.len()));
        // Drain half the buffer (`occupied == CAP_SHRINK / 2 + 1 > target`) so
        // vacant space exists in the old ringbuffer, yet `send_task` stays
        // parked because of `pending_resize`.
        let partial = CAP_SHRINK / 2 - 1;
        buffer.borrow_mut().as_mut().unwrap().mark_read(partial);
        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: CAP_SHRINK - partial, capacity: CAP_SHRINK - partial }
        );
        // Cancelling the shrink back to `CAP_SHRINK` wakes `send_task` to pull
        // `partial` bytes from `more`.
        buffer.borrow_mut().as_mut().unwrap().request_capacity(CAP_SHRINK);
        assert_matches!(
            &buffer.borrow().as_ref().unwrap().inner,
            CoreSendBufferInner::Ready { buffer, pending_capacity: None }
                if buffer.capacity().get() == CAP_SHRINK
        );
        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Pending);
        assert_eq!(
            buffer.borrow().as_ref().unwrap().limits(),
            BufferLimits { len: CAP_SHRINK, capacity: CAP_SHRINK }
        );
        assert_eq!(
            buffer.borrow_mut().as_mut().unwrap().peek_with(0, |p| p.to_vec()),
            [&fill[partial..], &more[..partial]].concat()
        );

        // Drop the core send buffer; tx task should finish.
        let _: CoreSendBuffer = buffer.borrow_mut().take().unwrap();
        assert_eq!(executor.run_until_stalled(&mut send_task), Poll::Ready(()));
    }

    #[test_case(true; "ack_before_idle")]
    #[test_case(false; "ack_after_idle")]
    fn send_task_discard_on_idle(ack_before_idle: bool) {
        let mut executor = fasync::TestExecutor::new_with_fake_time();
        let (core_handle, writer) = SendBufferCoreHandle::new_pair();
        let buffer = CoreSendBuffer::new(TEST_CAPACITY, core_handle);
        let (socket, task_socket) = zx::Socket::create_stream();
        let buffer = Rc::new(RefCell::new(Some(buffer)));
        let (_shutdown_sender, shutdown_receiver) = oneshot::channel();
        let snd_task =
            send_task(Arc::new(task_socket), Rc::clone(&buffer), shutdown_receiver, writer);
        let mut snd_task = pin!(snd_task);
        assert_eq!(executor.run_until_stalled(&mut snd_task), Poll::Pending);
        assert_matches!(
            &buffer.borrow().as_ref().unwrap().inner,
            CoreSendBufferInner::Unallocated { .. }
        );

        // Do some rounds of sending data and hitting idle to show
        // deallocation and reallocation.
        const ROUNDS: usize = 3;
        for round in 0..ROUNDS {
            let payload = &TEST_PAYLOAD[round * 2..round * 2 + 2];
            assert_eq!(socket.write(&payload[..1]), Ok(1));
            assert_eq!(executor.run_until_stalled(&mut snd_task), Poll::Pending);
            assert_matches!(
                &buffer.borrow().as_ref().unwrap().inner,
                CoreSendBufferInner::Ready { .. }
            );

            // Task should be waiting for an idle state.
            let next_wake =
                fasync::TestExecutor::next_timer().expect("should be waiting on a timer");
            assert_eq!(next_wake, executor.now() + TCP_IDLE_BUFFER_TIMEOUT);
            executor.set_fake_time(next_wake);

            // We have hit an idle timeout but we still have unacked data,
            // we can't deallocate the buffer.
            assert_eq!(executor.run_until_stalled(&mut snd_task), Poll::Pending);
            assert_matches!(
                &buffer.borrow().as_ref().unwrap().inner,
                CoreSendBufferInner::Ready { .. }
            );
            // No new idle timer is installed because of this failed attempt.
            assert_eq!(fasync::TestExecutor::next_timer(), None);

            // We can write more data and that'll reset the idle timer.
            assert_eq!(socket.write(&payload[1..]), Ok(1));
            assert_eq!(executor.run_until_stalled(&mut snd_task), Poll::Pending);
            assert_matches!(
                &buffer.borrow().as_ref().unwrap().inner,
                CoreSendBufferInner::Ready { .. }
            );
            let next_wake =
                fasync::TestExecutor::next_timer().expect("should be waiting on a timer");
            assert_eq!(next_wake, executor.now() + TCP_IDLE_BUFFER_TIMEOUT);
            executor.set_fake_time(next_wake);

            if !ack_before_idle {
                // Hit the idle state again before all the bytes are acked.
                assert_eq!(executor.run_until_stalled(&mut snd_task), Poll::Pending);
                assert_eq!(fasync::TestExecutor::next_timer(), None);
                assert_matches!(
                    &buffer.borrow().as_ref().unwrap().inner,
                    CoreSendBufferInner::Ready { .. }
                );
            }

            // Check the buffer contents and ack outstanding bytes.
            {
                let mut buffer_opt = buffer.borrow_mut();
                let buffer = buffer_opt.as_mut().unwrap();
                let buffer_payload = buffer.peek_with(0, |payload| payload.to_vec());
                assert_eq!(&buffer_payload[..], payload);
                buffer.mark_read(2);
            }

            assert_eq!(executor.run_until_stalled(&mut snd_task), Poll::Pending);
            let capacity = assert_matches!(
                &buffer.borrow().as_ref().unwrap().inner,
                CoreSendBufferInner::Unallocated { capacity } => *capacity
            );
            assert_eq!(capacity, TEST_CAPACITY);
            assert_eq!(fasync::TestExecutor::next_timer(), None);
        }
    }

    impl ReceiveTaskOps for () {
        fn shutdown_recv(&mut self) -> Result<bool, NoConnection> {
            Ok(true)
        }

        fn on_receive_buffer_read(&mut self) {}

        fn with_receive_buffer<F, R>(&mut self, _: F) -> Option<R>
        where
            F: FnOnce(&mut CoreReceiveBuffer) -> R,
        {
            None
        }

        fn has_send_buffer(&mut self) -> bool {
            false
        }
    }

    impl ReceiveTaskOps for Rc<RefCell<CoreReceiveBuffer>> {
        fn shutdown_recv(&mut self) -> Result<bool, NoConnection> {
            unimplemented!()
        }

        fn on_receive_buffer_read(&mut self) {}

        fn with_receive_buffer<F, R>(&mut self, f: F) -> Option<R>
        where
            F: FnOnce(&mut CoreReceiveBuffer) -> R,
        {
            Some(f(&mut self.borrow_mut()))
        }

        fn has_send_buffer(&mut self) -> bool {
            false
        }
    }

    impl SendTaskOps for Rc<RefCell<Option<CoreSendBuffer>>> {
        fn do_send(&mut self) {}
        fn with_send_buffer<R, F: FnOnce(&mut CoreSendBuffer) -> R>(&mut self, f: F) -> Option<R> {
            self.borrow_mut().as_mut().map(f)
        }
    }

    fn clone_ringbuf<B: ringbuf::traits::Consumer<Item = u8>>(b: &B) -> Vec<u8> {
        let (a, b) = b.as_slices();
        [a, b].concat()
    }

    #[test]
    fn unestablished_core_handles_wake_and_close_tasks_on_drop() {
        let mut executor = fasync::TestExecutor::new();
        let (local, peer) = zx::Socket::create_stream();
        let socket = Arc::new(local);

        let (rx_handle, rx_reader) = ReceiveBufferCoreHandle::new_pair();
        let mut rx_task = pin!(receive_task(Arc::clone(&socket), (), rx_reader));
        assert_eq!(executor.run_until_stalled(&mut rx_task), Poll::Pending);

        let (tx_handle, tx_writer) = SendBufferCoreHandle::new_pair();
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let tx_ops = Rc::new(RefCell::new(None));
        let mut tx_task = pin!(send_task(Arc::clone(&socket), tx_ops, shutdown_rx, tx_writer));
        assert_eq!(executor.run_until_stalled(&mut tx_task), Poll::Pending);

        // Premature writes on the peer socket before establishment must keep
        // `send_task` pending rather than letting it exit early.
        assert_eq!(peer.write(&TEST_PAYLOAD), Ok(TEST_PAYLOAD.len()));
        assert_eq!(executor.run_until_stalled(&mut tx_task), Poll::Pending);

        // Dropping unestablished handles (e.g. SynSent => Closed before
        // `into_buffers`) must wake and terminate both tasks.
        drop(rx_handle);
        drop(tx_handle);
        assert_eq!(executor.run_until_stalled(&mut rx_task), Poll::Ready(()));
        assert_eq!(executor.run_until_stalled(&mut tx_task), Poll::Ready(()));
    }

    #[test]
    fn send_task_handles_premature_writes_on_establishment() {
        let mut executor = fasync::TestExecutor::new_with_fake_time();
        let (local, peer) = zx::Socket::create_stream();
        let socket = Arc::new(local);

        let (tx_handle, tx_writer) = SendBufferCoreHandle::new_pair();
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let tx_ops = Rc::new(RefCell::new(None));
        let mut tx_task =
            pin!(send_task(Arc::clone(&socket), Rc::clone(&tx_ops), shutdown_rx, tx_writer));
        assert_eq!(executor.run_until_stalled(&mut tx_task), Poll::Pending);

        // Write before the send buffer exists; `send_task` must stay pending.
        assert_eq!(peer.write(&TEST_PAYLOAD), Ok(TEST_PAYLOAD.len()));
        assert_eq!(executor.run_until_stalled(&mut tx_task), Poll::Pending);

        // Once core establishes the send buffer, `send_task` must wake,
        // allocate, and shuttle the already-buffered bytes into core.
        *tx_ops.borrow_mut() = Some(CoreSendBuffer::new(TEST_CAPACITY, tx_handle));
        assert_eq!(executor.run_until_stalled(&mut tx_task), Poll::Pending);
        let got = tx_ops.borrow_mut().as_mut().unwrap().peek_with(0, |p| p.to_vec());
        assert_eq!(got, TEST_PAYLOAD);

        // Dropping the core send buffer terminates `send_task`.
        let _: CoreSendBuffer = tx_ops.borrow_mut().take().unwrap();
        assert_eq!(executor.run_until_stalled(&mut tx_task), Poll::Ready(()));
    }

    #[test]
    fn send_task_shutdown_while_unestablished_disables_peer_writes() {
        let mut executor = fasync::TestExecutor::new();
        let (local, peer) = zx::Socket::create_stream();
        let socket = Arc::new(local);

        let (_tx_handle, tx_writer) = SendBufferCoreHandle::new_pair();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let tx_ops = Rc::new(RefCell::new(None));
        let mut tx_task = pin!(send_task(Arc::clone(&socket), tx_ops, shutdown_rx, tx_writer));
        assert_eq!(executor.run_until_stalled(&mut tx_task), Poll::Pending);

        // Premature peer write must not cause `send_task` to exit before
        // shutdown runs.
        assert_eq!(peer.write(&TEST_PAYLOAD), Ok(TEST_PAYLOAD.len()));
        assert_eq!(executor.run_until_stalled(&mut tx_task), Poll::Pending);

        let (done_tx, mut done_rx) = oneshot::channel();
        shutdown_tx.send(done_tx).unwrap();
        assert_eq!(executor.run_until_stalled(&mut tx_task), Poll::Ready(()));
        assert_eq!(done_rx.try_recv(), Ok(Some(())));
        // Keep `socket` alive so the write observes the disabled disposition
        // (`BAD_STATE`) rather than `PEER_CLOSED`.
        assert_eq!(peer.write(&[0u8]), Err(zx::Status::BAD_STATE));
        drop(socket);
    }

    fn new_receive_buffer_and_reader(capacity: usize) -> (CoreReceiveBuffer, ReceiveBufferReader) {
        let (core_handle, reader) = ReceiveBufferCoreHandle::new_pair();
        let b = CoreReceiveBuffer::new(core_handle, capacity, /* notifier */ None);
        (b, reader)
    }

    fn force_receive_buffer_ready(buffer: &mut CoreReceiveBuffer) {
        // Force entering the allocated state by writing some data to it.
        assert_eq!(buffer.write_at(0, &()), 0);
        let has_outstanding = false;
        buffer.make_readable(0, has_outstanding);
        assert_matches!(&mut buffer.inner, CoreReceiveBufferInner::Ready { .. });
    }

    fn new_ready_receive_buffer(capacity: usize) -> (CoreReceiveBuffer, ReceiveBufferReader) {
        let (mut b, rd) = new_receive_buffer_and_reader(capacity);
        force_receive_buffer_ready(&mut b);
        (b, rd)
    }

    fn warm_receive_buffer(
        buffer: &mut CoreReceiveBuffer,
        reader: &ReceiveBufferReader,
        warm: usize,
    ) {
        let CoreReceiveBuffer { inner, .. } = buffer;
        let prod = assert_matches!(inner, CoreReceiveBufferInner::Ready { buffer, .. } => buffer);
        assert_eq!(prod.push_iter(std::iter::repeat(0xAA).take(warm)), warm);
        assert_eq!(reader_skip(reader, warm), warm);
    }

    mod anybuffer {
        use super::*;

        /// Produces 3 random ranges covering contiguous subslices of
        /// `TEST_PAYLOAD` (in order).
        pub(super) fn with_payload_ranges() -> impl Strategy<Value = [Range<usize>; 3]> {
            (0..TEST_CAPACITY)
                .prop_flat_map(|start| {
                    (Just(0..start), (start..TEST_CAPACITY).prop_map(move |end| start..end))
                })
                .prop_flat_map(|(first, second)| {
                    let start = second.end;
                    let third = (start..TEST_CAPACITY).prop_map(move |end| start..end);
                    (Just(first), Just(second), third)
                })
                .prop_map(|(a, b, c)| [a, b, c])
        }
    }
}
