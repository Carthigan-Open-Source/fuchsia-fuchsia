// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A transport implementation which uses Zircon channels.

use core::marker::PhantomData;
use core::mem::{replace, take};
use core::pin::Pin;
use core::slice;
use core::task::{Context, Poll};

use fidl_next_codec::decoder::InternalHandleDecoder;
use fidl_next_codec::encoder::InternalHandleEncoder;
use fidl_next_codec::fuchsia::{HandleDecoder, HandleEncoder};
use fidl_next_codec::{AsDecoder, CHUNK_SIZE, Chunk, DecodeError, Decoder, EncodeError, Encoder};
use fuchsia_async::{RWHandle, ReadableHandle as _};
use fuchsia_loom::sync::{Arc, Mutex};
use zx::sys::{
    ZX_CHANNEL_MAX_MSG_HANDLES, ZX_ERR_BUFFER_TOO_SMALL, ZX_ERR_PEER_CLOSED, ZX_ERR_SHOULD_WAIT,
    ZX_OK, zx_channel_read, zx_channel_write, zx_handle_t,
};
use zx::{Channel, NullableHandle, Status};

use crate::{NonBlockingTransport, Transport};

/// The shared part of a channel.
pub struct Shared {
    channel: RWHandle<Channel>,
    pool: Arc<BufferPool>,
}

impl Shared {
    fn new(channel: Channel) -> Self {
        Self { channel: RWHandle::new(channel), pool: Arc::new(BufferPool::new()) }
    }
}

/// Most buffers a channel keeps for reuse. A request/response exchange needs
/// two or three in rotation (one being sent or read into, one held by the
/// decoded message); the rest absorb short bursts of concurrent requests.
const MAX_POOLED_BUFFERS: usize = 4;

/// Largest chunk capacity (16 KiB) of a buffer that a channel keeps for reuse.
/// A buffer that grew past this to carry a larger message is freed instead of
/// pooled, so an idle channel holds at most `MAX_POOLED_BUFFERS` buffers of
/// this size.
const MAX_POOLED_CHUNKS: usize = 16 * 1024 / CHUNK_SIZE;

/// Largest handle capacity of a buffer that a channel keeps for reuse. This is
/// twice the per-message limit, because growing a buffer to fit a message can
/// double its capacity.
const MAX_POOLED_HANDLES: usize = 2 * ZX_CHANNEL_MAX_MSG_HANDLES as usize;

/// Storage that one channel recycles for its sends and receives, so that
/// steady-state traffic doesn't allocate.
///
/// Pooled storage keeps its capacity, so a message larger than the default
/// capacity grows a buffer once instead of hitting `ZX_ERR_BUFFER_TOO_SMALL`
/// on every receive.
///
/// The pool holds bare vectors rather than `Buffer`s, so it never holds a
/// reference to itself. A buffer that outlives its channel keeps the pool
/// alive until the buffer is dropped.
struct BufferPool {
    free: Mutex<Vec<(Vec<Chunk>, Vec<NullableHandle>)>>,
}

impl BufferPool {
    fn new() -> Self {
        Self { free: Mutex::new(Vec::new()) }
    }

    /// Returns an empty buffer which goes back to `pool` when dropped.
    fn take(pool: &Arc<Self>) -> Buffer {
        let recycled = pool.free.lock().ok().and_then(|mut free| free.pop());
        let mut buffer = match recycled {
            Some((chunks, handles)) => Buffer::from_raw_parts(chunks, handles),
            None => Buffer::new(),
        };
        buffer.pool = Some(Arc::clone(pool));
        buffer
    }

    /// Clears and recycles `chunks` and `handles` for reuse.
    ///
    /// The storage is freed instead if the pool is full or its capacity is
    /// outside the pooled range. Storage smaller than the default capacity
    /// (such as vectors a caller took out of a buffer) isn't pooled, so every
    /// pooled buffer still reads small messages in one call.
    fn recycle(&self, mut chunks: Vec<Chunk>, mut handles: Vec<NullableHandle>) {
        chunks.clear();
        // Closes any handles that weren't moved out by decoding.
        handles.clear();
        let poolable = (DEFAULT_CHUNK_CAPACITY..=MAX_POOLED_CHUNKS).contains(&chunks.capacity())
            && (DEFAULT_HANDLE_CAPACITY..=MAX_POOLED_HANDLES).contains(&handles.capacity());
        if !poolable {
            return;
        }
        if let Ok(mut free) = self.free.lock()
            && free.len() < MAX_POOLED_BUFFERS
        {
            free.push((chunks, handles));
        }
    }
}

/// Default initial capacity in chunks (256 bytes) for channel buffers.
const DEFAULT_CHUNK_CAPACITY: usize = 256 / CHUNK_SIZE;
/// Default initial capacity in handles for channel buffers.
const DEFAULT_HANDLE_CAPACITY: usize = 8;

/// A channel buffer that contains handles and chunks.
pub struct Buffer {
    /// The chunks of the buffer.
    pub chunks: Vec<Chunk>,
    /// The handles of the buffer.
    pub handles: Vec<NullableHandle>,
    /// Where to return the buffer's storage when it's dropped.
    pool: Option<Arc<BufferPool>>,
}

impl Default for Buffer {
    fn default() -> Self {
        Self::new()
    }
}

impl Buffer {
    /// New buffer with the default initial capacity.
    pub fn new() -> Self {
        Self {
            chunks: Vec::with_capacity(DEFAULT_CHUNK_CAPACITY),
            handles: Vec::with_capacity(DEFAULT_HANDLE_CAPACITY),
            pool: None,
        }
    }

    /// Creates a buffer that holds the given chunks and handles, such as a
    /// message read from a channel without this transport.
    ///
    /// The buffer doesn't belong to any channel's pool, so its storage is freed
    /// when it's dropped.
    pub fn from_raw_parts(chunks: Vec<Chunk>, handles: Vec<NullableHandle>) -> Self {
        Self { chunks, handles, pool: None }
    }

    /// Reserves room for `additional` chunks without letting amortized doubling
    /// cross `MAX_POOLED_CHUNKS` while the target size still fits in the pool.
    #[inline]
    fn reserve_chunks(&mut self, additional: usize) {
        let needed = self.chunks.len().checked_add(additional).expect("capacity overflow");
        if needed <= self.chunks.capacity() {
            return;
        }
        // `reserve` could double the capacity past the pool's limit, and the
        // buffer would be freed instead of reused. Cap amortized growth at
        // `MAX_POOLED_CHUNKS` so multi-write encodes neither overshoot the pool
        // limit nor reallocate per field.
        if needed <= MAX_POOLED_CHUNKS
            && self.chunks.capacity().saturating_mul(2) > MAX_POOLED_CHUNKS
        {
            self.chunks.reserve_exact(MAX_POOLED_CHUNKS - self.chunks.len());
        } else {
            self.chunks.reserve(additional);
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.recycle(take(&mut self.chunks), take(&mut self.handles));
        }
    }
}

impl InternalHandleEncoder for Buffer {
    #[inline]
    fn __internal_handle_count(&self) -> usize {
        self.handles.len()
    }
}

impl Encoder for Buffer {
    #[inline]
    fn bytes_written(&self) -> usize {
        Encoder::bytes_written(&self.chunks)
    }

    #[inline]
    fn write_zeroes(&mut self, len: usize) {
        self.reserve_chunks(len.div_ceil(CHUNK_SIZE));
        Encoder::write_zeroes(&mut self.chunks, len);
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.reserve_chunks(bytes.len().div_ceil(CHUNK_SIZE));
        Encoder::write(&mut self.chunks, bytes);
    }

    #[inline]
    fn rewrite(&mut self, pos: usize, bytes: &[u8]) {
        Encoder::rewrite(&mut self.chunks, pos, bytes)
    }
}

impl HandleEncoder for Buffer {
    fn push_handle(&mut self, handle: NullableHandle) -> Result<(), EncodeError> {
        self.handles.push(handle);
        Ok(())
    }

    fn handles_pushed(&self) -> usize {
        self.handles.len()
    }
}

// SAFETY: Moving a `Vec` does not invalidate any references to its elements.
// The chunks returned from `take_chunks` are located on the heap.
unsafe impl<'de> AsDecoder<'de> for Buffer {
    type Decoder = BufferDecoder<'de>;

    fn as_decoder(&'de mut self) -> Self::Decoder {
        BufferDecoder { buffer: self, chunks_taken: 0, handles_taken: 0 }
    }
}

/// The state for a channel send future.
pub struct SendFutureState {
    buffer: Buffer,
}

/// The exclusive part of a channel.
pub struct Exclusive {
    _phantom: PhantomData<()>,
}

/// The state for a channel receive future.
pub struct RecvFutureState {
    buffer: Option<Buffer>,
}

/// A decoder for a [`Buffer`].
pub struct BufferDecoder<'de> {
    buffer: &'de mut Buffer,
    chunks_taken: usize,
    handles_taken: usize,
}

impl InternalHandleDecoder for BufferDecoder<'_> {
    fn __internal_take_handles(&mut self, count: usize) -> Result<(), DecodeError> {
        if count > self.buffer.handles.len() - self.handles_taken {
            return Err(DecodeError::InsufficientHandles);
        }

        for i in self.handles_taken..self.handles_taken + count {
            let handle = replace(&mut self.buffer.handles[i], NullableHandle::invalid());
            drop(handle);
        }
        self.handles_taken += count;

        Ok(())
    }

    fn __internal_handles_remaining(&self) -> usize {
        self.buffer.handles.len() - self.handles_taken
    }
}

impl<'de> Decoder<'de> for BufferDecoder<'de> {
    fn take_chunks(&mut self, count: usize) -> Result<&'de mut [Chunk], DecodeError> {
        if count > self.buffer.chunks.len() - self.chunks_taken {
            return Err(DecodeError::InsufficientData);
        }

        let chunks = unsafe { self.buffer.chunks.as_mut_ptr().add(self.chunks_taken) };
        self.chunks_taken += count;

        unsafe { Ok(slice::from_raw_parts_mut(chunks, count)) }
    }

    fn commit(&mut self) {
        for handle in &mut self.buffer.handles[0..self.handles_taken] {
            // This handle was taken. To commit the current changes, we need to forget it.
            let _ = replace(handle, NullableHandle::invalid()).into_raw();
        }
    }

    fn finish(&self) -> Result<(), DecodeError> {
        if self.chunks_taken != self.buffer.chunks.len() {
            return Err(DecodeError::ExtraBytes {
                num_extra: (self.buffer.chunks.len() - self.chunks_taken) * CHUNK_SIZE,
            });
        }

        if self.handles_taken != self.buffer.handles.len() {
            return Err(DecodeError::ExtraHandles {
                num_extra: self.buffer.handles.len() - self.handles_taken,
            });
        }

        Ok(())
    }
}

impl HandleDecoder for BufferDecoder<'_> {
    fn take_raw_handle(&mut self) -> Result<zx_handle_t, DecodeError> {
        if self.handles_taken >= self.buffer.handles.len() {
            return Err(DecodeError::InsufficientHandles);
        }

        let handle = self.buffer.handles[self.handles_taken].raw_handle();
        self.handles_taken += 1;

        Ok(handle)
    }

    fn handles_remaining(&mut self) -> usize {
        self.buffer.handles.len() - self.handles_taken
    }
}

impl Transport for Channel {
    type Error = Status;

    fn split(self) -> (Self::Shared, Self::Exclusive) {
        (Shared::new(self), Exclusive { _phantom: PhantomData })
    }

    type Shared = Shared;
    type SendBuffer = Buffer;
    type SendFutureState = SendFutureState;

    fn acquire(shared: &Self::Shared) -> Self::SendBuffer {
        BufferPool::take(&shared.pool)
    }

    fn begin_send(_: &Self::Shared, buffer: Self::SendBuffer) -> Self::SendFutureState {
        SendFutureState { buffer }
    }

    fn poll_send(
        future_state: Pin<&mut Self::SendFutureState>,
        _: &mut Context<'_>,
        shared: &Self::Shared,
    ) -> Poll<Result<(), Option<Self::Error>>> {
        Poll::Ready(Self::send_immediately(future_state.get_mut(), shared))
    }

    type Exclusive = Exclusive;
    type RecvFutureState = RecvFutureState;
    type RecvBuffer = Buffer;

    fn begin_recv(shared: &Self::Shared, _: &mut Self::Exclusive) -> Self::RecvFutureState {
        RecvFutureState { buffer: Some(BufferPool::take(&shared.pool)) }
    }

    fn poll_recv(
        mut future_state: Pin<&mut Self::RecvFutureState>,
        cx: &mut Context<'_>,
        shared: &Self::Shared,
        _: &mut Self::Exclusive,
    ) -> Poll<Result<Self::RecvBuffer, Option<Self::Error>>> {
        let buffer = future_state.buffer.as_mut().unwrap();

        let mut actual_bytes = 0;
        let mut actual_handles = 0;

        loop {
            let result = unsafe {
                zx_channel_read(
                    shared.channel.get_ref().raw_handle(),
                    0,
                    buffer.chunks.as_mut_ptr().cast(),
                    buffer.handles.as_mut_ptr().cast(),
                    (buffer.chunks.capacity() * CHUNK_SIZE) as u32,
                    buffer.handles.capacity() as u32,
                    &mut actual_bytes,
                    &mut actual_handles,
                )
            };

            match result {
                ZX_OK => {
                    unsafe {
                        buffer.chunks.set_len(actual_bytes as usize / CHUNK_SIZE);
                        buffer.handles.set_len(actual_handles as usize);
                    }
                    return Poll::Ready(Ok(future_state.buffer.take().unwrap()));
                }
                ZX_ERR_PEER_CLOSED => return Poll::Ready(Err(None)),
                ZX_ERR_BUFFER_TOO_SMALL => {
                    // Both vectors are empty here, so reserving `n` guarantees a
                    // capacity of at least `n`.
                    let min_chunks = (actual_bytes as usize).div_ceil(CHUNK_SIZE);
                    buffer.reserve_chunks(min_chunks);
                    buffer.handles.reserve(actual_handles as usize);
                }
                ZX_ERR_SHOULD_WAIT => {
                    if matches!(shared.channel.need_readable(cx)?, Poll::Pending) {
                        return Poll::Pending;
                    }
                }
                raw => return Poll::Ready(Err(Some(Status::err_from_raw(raw)))),
            }
        }
    }
}

impl NonBlockingTransport for Channel {
    fn send_immediately(
        future_state: &mut Self::SendFutureState,
        shared: &Self::Shared,
    ) -> Result<(), Option<Self::Error>> {
        let result = unsafe {
            zx_channel_write(
                shared.channel.get_ref().raw_handle(),
                0,
                future_state.buffer.chunks.as_ptr().cast::<u8>(),
                (future_state.buffer.chunks.len() * CHUNK_SIZE) as u32,
                future_state.buffer.handles.as_ptr().cast(),
                future_state.buffer.handles.len() as u32,
            )
        };

        // SAFETY: `zx_channel_write` unconditionally consumes all handles in
        // `handles` on both success and failure. `NullableHandle` is a
        // transparent `zx_handle_t` wrapper with no heap allocation or drop
        // side effects other than closing the handle, so setting `len` to `0`
        // prevents `Buffer`'s `Drop` from double-closing consumed handles
        // (`ZX_POL_BAD_HANDLE`).
        unsafe {
            future_state.buffer.handles.set_len(0);
        }

        match result {
            ZX_OK => Ok(()),
            ZX_ERR_PEER_CLOSED => Err(None),
            _ => Err(Some(Status::err_from_raw(result))),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::pin::pin;

    use fidl_next_codec::{
        AsDecoder as _, CHUNK_SIZE, DecoderExt as _, Encoder as _, EncoderExt as _,
    };
    use fuchsia_async as fasync;
    use fuchsia_loom::sync::Arc;
    use futures::future::poll_fn;
    use zx::{Channel, EventPair, Instant, NullableHandle, Rights, Signals, Status, WaitResult};

    use crate::fuchsia::channel::{
        Buffer, DEFAULT_CHUNK_CAPACITY, DEFAULT_HANDLE_CAPACITY, Exclusive, MAX_POOLED_BUFFERS,
        MAX_POOLED_CHUNKS, Shared,
    };
    use crate::testing::*;
    use crate::{
        ClientDispatcher, Flexibility, NonBlockingTransport as _, ProtocolError, Transport as _,
    };

    #[fasync::run_singlethreaded(test)]
    async fn close_on_drop() {
        test_close_on_drop(Channel::create).await;
    }

    #[fasync::run_singlethreaded(test)]
    async fn one_way() {
        test_one_way(Channel::create).await;
    }

    #[fasync::run_singlethreaded(test)]
    async fn one_way_nonblocking() {
        test_one_way_nonblocking(Channel::create).await;
    }

    #[fasync::run_singlethreaded(test)]
    async fn two_way() {
        test_two_way(Channel::create).await;
    }

    #[fasync::run_singlethreaded(test)]
    async fn multiple_two_way() {
        test_multiple_two_way(Channel::create).await;
    }

    #[fasync::run_singlethreaded(test)]
    async fn event() {
        test_event(Channel::create).await;
    }

    struct HandleAndBoolean {
        handle: NullableHandle,
        boolean: bool,
    }

    mod wire {
        use core::mem::MaybeUninit;

        use fidl_next_codec::fuchsia::{HandleDecoder, HandleEncoder};
        use fidl_next_codec::{
            Constrained, Decode, DecodeError, Encode, EncodeError, FromWire, Slot, ValidationError,
            Wire, munge, wire,
        };

        #[derive(Debug)]
        #[repr(C)]
        pub struct HandleAndBoolean {
            handle: wire::fuchsia::Handle,
            boolean: bool,
        }

        impl Constrained for HandleAndBoolean {
            type Constraint = ();

            fn validate(_: Slot<'_, Self>, _: Self::Constraint) -> Result<(), ValidationError> {
                Ok(())
            }
        }

        unsafe impl Wire for HandleAndBoolean {
            type Narrowed<'de> = Self;

            fn zero_padding(out: &mut MaybeUninit<Self>) {
                unsafe {
                    out.as_mut_ptr().write_bytes(0, 1);
                }
            }
        }

        unsafe impl<E: HandleEncoder + ?Sized> Encode<HandleAndBoolean, E> for super::HandleAndBoolean {
            fn encode(
                self,
                encoder: &mut E,
                out: &mut MaybeUninit<HandleAndBoolean>,
                _: (),
            ) -> Result<(), EncodeError> {
                munge!(let HandleAndBoolean { handle, boolean } = out);
                self.handle.encode(encoder, handle, ())?;
                self.boolean.encode(encoder, boolean, ())?;
                Ok(())
            }
        }

        unsafe impl<D: HandleDecoder + ?Sized> Decode<D> for HandleAndBoolean {
            fn decode(slot: Slot<'_, Self>, decoder: &mut D, _: ()) -> Result<(), DecodeError> {
                munge!(let Self { handle, boolean } = slot);
                Decode::decode(handle, decoder, ())?;
                Decode::decode(boolean, decoder, ())?;
                Ok(())
            }
        }

        impl FromWire<HandleAndBoolean> for super::HandleAndBoolean {
            fn from_wire(wire: HandleAndBoolean) -> Self {
                Self { handle: zx::NullableHandle::from_wire(wire.handle), boolean: wire.boolean }
            }
        }
    }

    #[test]
    fn partial_decode_drops_handles() {
        let (encode_end, check_end) = Channel::create();

        let mut buffer =
            Buffer::encode(HandleAndBoolean { handle: encode_end.into_handle(), boolean: false })
                .expect("encoding should succeed");
        // Modify the buffer so that the boolean value is invalid
        *buffer.chunks[0] |= 0x00000002_00000000;

        let mut decoder = buffer.as_decoder();
        decoder
            .decode::<wire::HandleAndBoolean>()
            .expect_err("decoding an invalid boolean should fail");

        // Decoding failed, so the handle should still be in the buffer.
        assert_eq!(
            check_end.wait_one(Signals::CHANNEL_PEER_CLOSED, Instant::INFINITE_PAST),
            WaitResult::TimedOut(Signals::CHANNEL_WRITABLE),
        );

        drop(buffer);

        // The handle should have been dropped with the buffer.
        assert_eq!(
            check_end.wait_one(Signals::CHANNEL_PEER_CLOSED, Instant::INFINITE_PAST),
            WaitResult::Ok(Signals::CHANNEL_PEER_CLOSED),
        );
    }

    #[test]
    fn complete_decode_moves_handles() {
        let (encode_end, check_end) = Channel::create();

        let mut buffer =
            Buffer::encode(HandleAndBoolean { handle: encode_end.into_handle(), boolean: false })
                .expect("encoding should succeed");

        let mut decoder = buffer.as_decoder();
        let decoded = decoder.decode::<wire::HandleAndBoolean>().expect("decoding should succeed");

        // The handle should remain un-signaled after successful decoding.
        assert_eq!(
            check_end.wait_one(Signals::CHANNEL_PEER_CLOSED, Instant::INFINITE_PAST),
            WaitResult::TimedOut(Signals::CHANNEL_WRITABLE),
        );

        drop(decoded);

        // Now the handle should be signaled.
        assert_eq!(
            check_end.wait_one(Signals::CHANNEL_PEER_CLOSED, Instant::INFINITE_PAST),
            WaitResult::Ok(Signals::CHANNEL_PEER_CLOSED),
        );
    }

    #[fasync::run_singlethreaded(test)]
    async fn send_immediately_with_handles_on_peer_closed_does_not_double_close() {
        let (client_end, server_end) = Channel::create();
        drop(server_end);

        let (shared, _exclusive) = client_end.split();
        let (send_eventpair, peer_eventpair) = EventPair::create();

        let mut buffer = Channel::acquire(&shared);
        buffer
            .encode_next(HandleAndBoolean { handle: send_eventpair.into_handle(), boolean: true })
            .expect("encoding should succeed");

        let mut future_state = Channel::begin_send(&shared, buffer);
        assert_eq!(Channel::send_immediately(&mut future_state, &shared), Err(None));
        assert!(future_state.buffer.handles.is_empty());
        drop(future_state);

        assert_eq!(
            peer_eventpair.wait_one(Signals::EVENTPAIR_PEER_CLOSED, Instant::INFINITE_PAST),
            WaitResult::Ok(Signals::EVENTPAIR_PEER_CLOSED),
        );
    }

    #[fasync::run_singlethreaded(test)]
    async fn send_immediately_with_handles_on_write_error_does_not_double_close() {
        let (client_end, _server_end) = Channel::create();
        let read_only_channel = client_end
            .replace_handle(Rights::READ | Rights::WAIT)
            .expect("replacing rights should succeed");

        let (shared, _exclusive) = read_only_channel.split();
        let (send_eventpair, peer_eventpair) = EventPair::create();

        let mut buffer = Channel::acquire(&shared);
        buffer
            .encode_next(HandleAndBoolean { handle: send_eventpair.into_handle(), boolean: true })
            .expect("encoding should succeed");

        let mut future_state = Channel::begin_send(&shared, buffer);
        assert_eq!(
            Channel::send_immediately(&mut future_state, &shared),
            Err(Some(Status::ACCESS_DENIED)),
        );
        assert!(future_state.buffer.handles.is_empty());
        drop(future_state);

        assert_eq!(
            peer_eventpair.wait_one(Signals::EVENTPAIR_PEER_CLOSED, Instant::INFINITE_PAST),
            WaitResult::Ok(Signals::EVENTPAIR_PEER_CLOSED),
        );
    }

    #[fasync::run_singlethreaded(test)]
    async fn client_send_two_way_with_handles_on_peer_closed_does_not_double_close() {
        let (client_end, server_end) = Channel::create();
        let client_dispatcher = ClientDispatcher::new(client_end);
        let client = client_dispatcher.client();
        drop(server_end);

        let (send_eventpair, peer_eventpair) = EventPair::create();
        let result = client
            .send_two_way(
                42,
                Flexibility::Strict,
                HandleAndBoolean { handle: send_eventpair.into_handle(), boolean: true },
            )
            .expect("encoding should succeed")
            .send_immediately();
        assert!(matches!(result, Err(ProtocolError::PeerClosed)));

        assert_eq!(
            peer_eventpair.wait_one(Signals::EVENTPAIR_PEER_CLOSED, Instant::INFINITE_PAST),
            WaitResult::Ok(Signals::EVENTPAIR_PEER_CLOSED),
        );
    }

    #[fasync::run_singlethreaded(test)]
    async fn dropping_unsent_send_state_closes_handles() {
        let (client_end, _server_end) = Channel::create();
        let (shared, _exclusive) = client_end.split();
        let (send_eventpair, peer_eventpair) = EventPair::create();

        let mut buffer = Channel::acquire(&shared);
        buffer
            .encode_next(HandleAndBoolean { handle: send_eventpair.into_handle(), boolean: true })
            .expect("encoding should succeed");
        let future_state = Channel::begin_send(&shared, buffer);

        assert_eq!(
            peer_eventpair.wait_one(Signals::EVENTPAIR_PEER_CLOSED, Instant::INFINITE_PAST),
            WaitResult::TimedOut(Signals::NONE),
        );

        drop(future_state);

        assert_eq!(
            peer_eventpair.wait_one(Signals::EVENTPAIR_PEER_CLOSED, Instant::INFINITE_PAST),
            WaitResult::Ok(Signals::EVENTPAIR_PEER_CLOSED),
        );
    }

    async fn recv_once(
        shared: &Shared,
        exclusive: &mut Exclusive,
    ) -> Result<Buffer, Option<Status>> {
        let mut future_state = pin!(Channel::begin_recv(shared, exclusive));
        poll_fn(|cx| Channel::poll_recv(future_state.as_mut(), cx, shared, exclusive)).await
    }

    #[fasync::run_singlethreaded(test)]
    async fn recv_across_default_capacity_boundaries() {
        let buffer = Buffer::new();
        assert!(buffer.chunks.capacity() >= DEFAULT_CHUNK_CAPACITY);
        assert!(buffer.handles.capacity() >= DEFAULT_HANDLE_CAPACITY);

        let default_bytes = DEFAULT_CHUNK_CAPACITY * CHUNK_SIZE;
        let (send_end, recv_end) = Channel::create();
        let (shared, mut exclusive) = recv_end.split();

        let cases = [
            // Fits within default capacity.
            (0, 0),
            (16, 0),
            (default_bytes, DEFAULT_HANDLE_CAPACITY),
            // Exceeds byte capacity only (handles <= DEFAULT_HANDLE_CAPACITY).
            (default_bytes + CHUNK_SIZE, 0),
            (default_bytes + CHUNK_SIZE, 2),
            // Exceeds handle capacity only (bytes <= default_bytes).
            (0, DEFAULT_HANDLE_CAPACITY + 1),
            (16, DEFAULT_HANDLE_CAPACITY + 4),
            // Exceeds both capacities.
            (default_bytes * 4, DEFAULT_HANDLE_CAPACITY * 2),
        ];

        for (byte_count, handle_count) in cases {
            let expected_bytes: Vec<u8> = (0..byte_count).map(|i| (i % 251) as u8).collect();
            let mut send_handles = Vec::with_capacity(handle_count);
            let mut peer_handles = Vec::with_capacity(handle_count);
            for _ in 0..handle_count {
                let (send_eventpair, peer_eventpair) = EventPair::create();
                send_handles.push(send_eventpair.into_handle());
                peer_handles.push(peer_eventpair);
            }
            send_end.write(&expected_bytes, &mut send_handles).expect("write should succeed");

            let received = recv_once(&shared, &mut exclusive).await.expect("recv should succeed");
            assert_eq!(received_bytes(&received), expected_bytes);
            assert_eq!(received.handles.len(), handle_count);

            for peer in &peer_handles {
                assert_eq!(
                    peer.wait_one(Signals::EVENTPAIR_PEER_CLOSED, Instant::INFINITE_PAST),
                    WaitResult::TimedOut(Signals::NONE),
                );
            }
            drop(received);
            for peer in &peer_handles {
                assert_eq!(
                    peer.wait_one(Signals::EVENTPAIR_PEER_CLOSED, Instant::INFINITE_PAST),
                    WaitResult::Ok(Signals::EVENTPAIR_PEER_CLOSED),
                );
            }
        }
    }

    fn received_bytes(buffer: &Buffer) -> Vec<u8> {
        buffer.chunks.iter().flat_map(|chunk| chunk.to_le_bytes()).collect()
    }

    #[fasync::run_singlethreaded(test)]
    async fn send_buffers_are_recycled() {
        let (client_end, _server_end) = Channel::create();
        let (shared, _exclusive) = client_end.split();

        let mut buffer = Channel::acquire(&shared);
        buffer.write_zeroes(800);
        let ptr = buffer.chunks.as_ptr();
        let mut future_state = Channel::begin_send(&shared, buffer);
        assert_eq!(Channel::send_immediately(&mut future_state, &shared), Ok(()));
        drop(future_state);

        let buffer = Channel::acquire(&shared);
        assert!(buffer.chunks.is_empty());
        assert_eq!(buffer.chunks.as_ptr(), ptr);
        assert!(buffer.chunks.capacity() >= 800 / CHUNK_SIZE);
    }

    #[fasync::run_singlethreaded(test)]
    async fn pool_is_bounded() {
        let (client_end, _server_end) = Channel::create();
        let (shared, _exclusive) = client_end.split();

        let buffers: Vec<_> =
            (0..MAX_POOLED_BUFFERS + 2).map(|_| Channel::acquire(&shared)).collect();
        assert!(shared.pool.free.lock().unwrap().is_empty());
        drop(buffers);
        assert_eq!(shared.pool.free.lock().unwrap().len(), MAX_POOLED_BUFFERS);
    }

    #[fasync::run_singlethreaded(test)]
    async fn recv_grows_and_reuses_recycled_buffer() {
        let (send_end, recv_end) = Channel::create();
        let (shared, mut exclusive) = recv_end.split();

        send_end.write(&[1; 16], &mut []).expect("write should succeed");
        let small = recv_once(&shared, &mut exclusive).await.expect("recv should succeed");
        assert_eq!(received_bytes(&small), [1; 16]);
        drop(small);

        // Larger than the recycled buffer's capacity, but small enough to go
        // back into the pool.
        let large: Vec<u8> = (0..4096u32).map(|i| i as u8).collect();
        send_end.write(&large, &mut []).expect("write should succeed");
        let received = recv_once(&shared, &mut exclusive).await.expect("recv should succeed");
        assert_eq!(received_bytes(&received), large);
        drop(received);

        // The next receive reuses the grown buffer.
        send_end.write(&[2; 16], &mut []).expect("write should succeed");
        let reused = recv_once(&shared, &mut exclusive).await.expect("recv should succeed");
        assert_eq!(received_bytes(&reused), [2; 16]);
        assert!(reused.chunks.capacity() >= large.len() / CHUNK_SIZE);
    }

    #[fasync::run_singlethreaded(test)]
    async fn pool_keeps_buffers_up_to_max_pooled_chunks() {
        let (send_end, recv_end) = Channel::create();
        let (shared, mut exclusive) = recv_end.split();
        let max_bytes = MAX_POOLED_CHUNKS * CHUNK_SIZE;

        let largest = vec![3; max_bytes];
        send_end.write(&largest, &mut []).expect("write should succeed");
        let received = recv_once(&shared, &mut exclusive).await.expect("recv should succeed");
        assert_eq!(received_bytes(&received), largest);
        drop(received);
        assert_eq!(shared.pool.free.lock().unwrap().len(), 1);

        let oversized = vec![4; max_bytes + CHUNK_SIZE];
        send_end.write(&oversized, &mut []).expect("write should succeed");
        let received = recv_once(&shared, &mut exclusive).await.expect("recv should succeed");
        assert_eq!(received_bytes(&received), oversized);
        drop(received);
        assert!(shared.pool.free.lock().unwrap().is_empty());
    }

    #[fasync::run_singlethreaded(test)]
    async fn regrown_recv_buffer_stays_poolable() {
        let (send_end, recv_end) = Channel::create();
        let (shared, mut exclusive) = recv_end.split();

        // Consecutive receives of slightly different sizes near 8 KiB. Doubling
        // the first buffer's capacity to fit the second message would take it
        // past `MAX_POOLED_CHUNKS`.
        for byte_count in [8224, 8240] {
            let message = vec![5; byte_count];
            send_end.write(&message, &mut []).expect("write should succeed");
            let received = recv_once(&shared, &mut exclusive).await.expect("recv should succeed");
            assert_eq!(received_bytes(&received), message);
            drop(received);

            let free = shared.pool.free.lock().unwrap();
            assert_eq!(free.len(), 1);
            assert!(free[0].0.capacity() <= MAX_POOLED_CHUNKS);
        }
    }

    #[fasync::run_singlethreaded(test)]
    async fn regrown_send_buffer_stays_poolable() {
        let (client_end, _server_end) = Channel::create();
        let (shared, _exclusive) = client_end.split();

        // Grow a pooled buffer to 8,224 bytes (1,028 chunks), whose capacity
        // would overshoot `MAX_POOLED_CHUNKS` if doubled on the next send.
        let mut buffer = Channel::acquire(&shared);
        buffer.write_zeroes(8224);
        assert!(buffer.chunks.capacity() > MAX_POOLED_CHUNKS / 2);
        assert!(buffer.chunks.capacity() < MAX_POOLED_CHUNKS);
        drop(buffer);

        // Take the recycled buffer and encode 8,240 bytes (1,030 chunks) using
        // both `write` and `write_zeroes`, capping capacity at `MAX_POOLED_CHUNKS`.
        let mut buffer = Channel::acquire(&shared);
        buffer.write(&[1; 8224]);
        buffer.write_zeroes(16);
        assert_eq!(buffer.chunks.len(), 8240 / CHUNK_SIZE);
        assert_eq!(buffer.chunks.capacity(), MAX_POOLED_CHUNKS);

        // Further writes up to 16 KiB reuse the capped allocation without
        // reallocating per field.
        let ptr = buffer.chunks.as_ptr();
        let remaining = MAX_POOLED_CHUNKS * CHUNK_SIZE - buffer.bytes_written();
        buffer.write(&vec![2; remaining / 2]);
        buffer.write_zeroes(remaining - remaining / 2);
        assert_eq!(buffer.chunks.as_ptr(), ptr);
        assert_eq!(buffer.chunks.len(), MAX_POOLED_CHUNKS);
        assert_eq!(buffer.chunks.capacity(), MAX_POOLED_CHUNKS);
        drop(buffer);

        {
            let free = shared.pool.free.lock().unwrap();
            assert_eq!(free.len(), 1);
            assert_eq!(free[0].0.capacity(), MAX_POOLED_CHUNKS);
        }

        // Verify `write` alone also caps growth at `MAX_POOLED_CHUNKS`.
        shared.pool.free.lock().unwrap().clear();
        let mut buffer = Channel::acquire(&shared);
        buffer.write_zeroes(8224);
        drop(buffer);

        let mut buffer = Channel::acquire(&shared);
        buffer.write(&[3; 8240]);
        assert_eq!(buffer.chunks.capacity(), MAX_POOLED_CHUNKS);
        drop(buffer);

        {
            let free = shared.pool.free.lock().unwrap();
            assert_eq!(free.len(), 1);
            assert_eq!(free[0].0.capacity(), MAX_POOLED_CHUNKS);
        }

        // Encoding an oversized message (> 16 KiB) succeeds and is freed on
        // drop instead of pooled.
        let mut buffer = Channel::acquire(&shared);
        buffer.write(&vec![4; MAX_POOLED_CHUNKS * CHUNK_SIZE + CHUNK_SIZE]);
        assert!(buffer.chunks.capacity() > MAX_POOLED_CHUNKS);
        drop(buffer);
        assert!(shared.pool.free.lock().unwrap().is_empty());
    }

    #[fasync::run_singlethreaded(test)]
    async fn taken_storage_is_not_pooled() {
        let (client_end, _server_end) = Channel::create();
        let (shared, _exclusive) = client_end.split();

        let mut buffer = Channel::acquire(&shared);
        buffer.chunks = Vec::new();
        drop(buffer);
        assert!(shared.pool.free.lock().unwrap().is_empty());
    }

    #[fasync::run_singlethreaded(test)]
    async fn buffer_outliving_its_channel_frees_the_pool() {
        let (client_end, _server_end) = Channel::create();
        let (shared, _exclusive) = client_end.split();
        let pool = Arc::downgrade(&shared.pool);

        let buffer = Channel::acquire(&shared);
        drop(shared);
        assert!(pool.upgrade().is_some());
        drop(buffer);
        assert!(pool.upgrade().is_none());
    }

    #[fasync::run_singlethreaded(test)]
    async fn recycled_recv_buffer_closes_unclaimed_handles() {
        let (send_end, recv_end) = Channel::create();
        let (shared, mut exclusive) = recv_end.split();
        let (send_eventpair, peer_eventpair) = EventPair::create();

        send_end.write(&[0; 8], &mut [send_eventpair.into_handle()]).expect("write should succeed");
        let received = recv_once(&shared, &mut exclusive).await.expect("recv should succeed");
        assert_eq!(received.handles.len(), 1);
        drop(received);

        assert_eq!(
            peer_eventpair.wait_one(Signals::EVENTPAIR_PEER_CLOSED, Instant::INFINITE_PAST),
            WaitResult::Ok(Signals::EVENTPAIR_PEER_CLOSED),
        );
        assert!(shared.pool.free.lock().unwrap()[0].1.is_empty());
    }
}
