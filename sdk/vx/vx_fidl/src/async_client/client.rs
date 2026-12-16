// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! RAII [`AsyncClient`] pairing an owned Zircon [`Channel`] with a monotonic
//! userspace `txid` counter.

use core::mem::ManuallyDrop;

use vx_fidl::endpoints::{ClientEnd, ProtocolMarker};
use vx_types::ZxTime;
use vx_zx::{AsHandleRef, Channel, HandleDisposition, HandleInfo, HandleRef, Peered, Port, Status};

use crate::transport::{
    arm_reply_wait, drain_queued_messages, read_reply_matching_txid_into, send_request,
    wait_for_reply_into, wait_for_reply_may_discard_into, wait_for_reply_on_port_into,
};
use crate::types::{PendingCall, PollReply, PortWait, ReadReply, ReadReplyOutcome, ReplyLen, Txid};

/// Single-threaded non-blocking two-way FIDL client owning a Zircon [`Channel`]
/// and monotonic userspace `txid` counter (`1..=0x7FFF_FFFF`).
///
/// Designed for one in-flight call at a time (or sequential calls across
/// timeouts, where late replies to timed-out transactions that fit in
/// `resp_buf` are safely discarded with zero handle leaks; use
/// [`Self::call_may_discard`] when a smaller call may follow an oversized
/// timed-out reply, since plain [`Self::call`] leaves oversized messages queued). Marked `#[curry::opaque]` and `#[repr(C)]` with
/// `#[owned]` handle storage and non-inlined constructors, accessors, and
/// auto-generated [`AsyncClient::sealed_drop`] teardown backing [`Drop`] so
/// callers never inline internal field offsets or drop glue.
#[curry::opaque(drop = Self::reset_counter, align = 4)]
#[repr(C)]
pub struct AsyncClient {
    #[owned]
    channel: Channel,
    txid_counter: u32,
}

const _: () = assert!(core::mem::size_of::<AsyncClient>() == 8);
const _: () = assert!(core::mem::align_of::<AsyncClient>() == 4);
const _: () = assert!(core::mem::offset_of!(AsyncClient, channel) == 0);
const _: () = assert!(core::mem::offset_of!(AsyncClient, txid_counter) == 4);

impl Default for AsyncClient {
    #[inline(always)]
    fn default() -> Self {
        Self::empty()
    }
}

impl AsyncClient {
    #[inline(always)]
    fn reset_counter(&mut self) {
        self.txid_counter = 0;
    }

    /// Wrap an owned [`Channel`] with a fresh monotonic `txid` counter.
    #[curry::verified]
    pub const fn new(channel: Channel) -> Self {
        Self { channel: ManuallyDrop::new(channel), txid_counter: 0 }
    }

    /// Construct an empty [`AsyncClient`] holding an invalid [`Channel`].
    #[curry::verified]
    pub fn empty() -> Self {
        Self { channel: ManuallyDrop::new(Channel::invalid()), txid_counter: 0 }
    }

    /// Reset `self` in place, closing any owned [`Channel`] handle and zeroing
    /// the `txid` counter.
    #[curry::verified]
    pub fn init_empty(&mut self) {
        *self = Self::empty();
    }

    /// Construct an [`AsyncClient`] from a typed [`ClientEnd<P>`].
    #[inline(always)]
    pub fn from_client_end<P: ProtocolMarker>(end: ClientEnd<P>) -> Self {
        Self::new(end.into_channel())
    }

    /// Unwrap this client and return the owned [`Channel`].
    #[curry::verified]
    pub fn into_channel(mut self) -> Channel {
        let ch = core::mem::take(&mut *self.channel);
        core::mem::forget(self);
        ch
    }

    /// Borrow the underlying [`Channel`].
    #[curry::verified]
    pub fn as_channel(&self) -> &Channel {
        &self.channel
    }

    /// Return the most recently allocated [`Txid`], or `None` if no request
    /// has been sent yet.
    #[curry::verified]
    pub const fn last_txid(&self) -> Option<Txid> {
        Txid::new(self.txid_counter)
    }

    /// Allocate a non-zero userspace [`Txid`], frame `req_buf`, and send via
    /// `zx_channel_write_etc`.
    #[curry::verified]
    pub fn send_request(
        &mut self,
        ordinal: u64,
        flexible: bool,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
    ) -> Result<Txid, Status> {
        send_request(&self.channel, &mut self.txid_counter, ordinal, flexible, req_buf, req_handles)
    }

    /// Send a two-way request and write the resulting [`PendingCall`] into `out`.
    #[curry::verified]
    pub fn send_pending_into(
        &mut self,
        ordinal: u64,
        flexible: bool,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
        out: &mut PendingCall,
    ) -> Result<(), Status> {
        let txid = self.send_request(ordinal, flexible, req_buf, req_handles)?;
        *out = PendingCall::new(txid, ordinal, flexible);
        Ok(())
    }

    /// Send a two-way request and return a [`PendingCall`] descriptor.
    #[inline(always)]
    pub fn send_pending(
        &mut self,
        ordinal: u64,
        flexible: bool,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
    ) -> Result<PendingCall, Status> {
        let txid = self.send_request(ordinal, flexible, req_buf, req_handles)?;
        Ok(PendingCall::new(txid, ordinal, flexible))
    }

    /// Arm a one-shot `zx_object_wait_async` on `port` for this client's channel.
    #[curry::verified]
    pub fn arm_reply_wait(&self, port: &Port, key: u64) -> Result<(), Status> {
        arm_reply_wait(&self.channel, port, key)
    }

    /// Non-blockingly read one message and validate it against `pending`,
    /// writing counts into `out_len`.
    #[curry::verified]
    pub fn read_pending_into(
        &self,
        pending: &PendingCall,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
        out_len: &mut ReplyLen,
    ) -> Result<ReadReplyOutcome, Status> {
        read_reply_matching_txid_into(&self.channel, pending, resp_buf, resp_handles, out_len)
    }

    /// Non-blockingly read one message and validate it against `pending`.
    #[inline(always)]
    pub fn read_pending(
        &self,
        pending: PendingCall,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReadReply, Status> {
        let mut len = ReplyLen::ZERO;
        match self.read_pending_into(&pending, resp_buf, resp_handles, &mut len)? {
            ReadReplyOutcome::Ready => Ok(ReadReply::Ready(len)),
            ReadReplyOutcome::Pending => Ok(ReadReply::Pending),
            ReadReplyOutcome::EventSkipped => Ok(ReadReply::EventSkipped),
            ReadReplyOutcome::StaleSkipped => Ok(ReadReply::StaleSkipped),
        }
    }

    /// Non-blockingly poll for a reply matching `pending`, skipping any queued
    /// unsolicited events or stale replies.
    #[inline(always)]
    pub fn poll_pending(
        &self,
        pending: PendingCall,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<PollReply, Status> {
        let mut len = ReplyLen::ZERO;
        loop {
            match self.read_pending_into(&pending, resp_buf, resp_handles, &mut len)? {
                ReadReplyOutcome::Ready => return Ok(PollReply::Ready(len)),
                ReadReplyOutcome::EventSkipped | ReadReplyOutcome::StaleSkipped => continue,
                ReadReplyOutcome::Pending => return Ok(PollReply::Pending),
            }
        }
    }

    /// Wait for a reply matching `pending` using `zx_object_wait_one`, writing
    /// counts into `out_len`.
    #[curry::verified]
    pub fn wait_pending_into(
        &self,
        pending: &PendingCall,
        deadline: ZxTime,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
        out_len: &mut ReplyLen,
    ) -> Result<(), Status> {
        wait_for_reply_into(&self.channel, pending, deadline, resp_buf, resp_handles, out_len)
    }

    /// Wait for a reply matching `pending` using `zx_object_wait_one`.
    #[inline(always)]
    pub fn wait_pending(
        &self,
        pending: PendingCall,
        deadline: ZxTime,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        let mut len = ReplyLen::ZERO;
        self.wait_pending_into(&pending, deadline, resp_buf, resp_handles, &mut len)?;
        Ok(len)
    }

    /// Same as [`Self::wait_pending_into`], passing `ZX_CHANNEL_READ_MAY_DISCARD`
    /// so oversized or excess-handle messages are popped and discarded instead
    /// of wedging subsequent calls with smaller buffers.
    #[curry::verified]
    pub fn wait_pending_may_discard_into(
        &self,
        pending: &PendingCall,
        deadline: ZxTime,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
        out_len: &mut ReplyLen,
    ) -> Result<(), Status> {
        wait_for_reply_may_discard_into(
            &self.channel,
            pending,
            deadline,
            resp_buf,
            resp_handles,
            out_len,
        )
    }

    /// Same as [`Self::wait_pending`], passing `ZX_CHANNEL_READ_MAY_DISCARD`.
    #[inline(always)]
    pub fn wait_pending_may_discard(
        &self,
        pending: PendingCall,
        deadline: ZxTime,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        let mut len = ReplyLen::ZERO;
        self.wait_pending_may_discard_into(&pending, deadline, resp_buf, resp_handles, &mut len)?;
        Ok(len)
    }

    /// Wait for a reply matching `pending` using a **dedicated** [`Port`],
    /// writing counts into `out_len`.
    #[curry::verified]
    pub fn wait_pending_on_port_into(
        &self,
        wait: &PortWait<'_>,
        pending: &PendingCall,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
        out_len: &mut ReplyLen,
    ) -> Result<(), Status> {
        wait_for_reply_on_port_into(&self.channel, wait, pending, resp_buf, resp_handles, out_len)
    }

    /// Wait for a reply matching `pending` using a **dedicated** [`Port`].
    ///
    /// On timeout or error, the one-shot `ZX_WAIT_ASYNC_ONCE` observer is
    /// canceled via `zx_port_cancel_key`.
    #[inline(always)]
    pub fn wait_pending_on_port(
        &self,
        port: &Port,
        key: u64,
        pending: PendingCall,
        deadline: ZxTime,
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        let mut len = ReplyLen::ZERO;
        let wait = PortWait::new(port, key, deadline);
        self.wait_pending_on_port_into(&wait, &pending, resp_buf, resp_handles, &mut len)?;
        Ok(len)
    }

    /// Execute a full cooperative two-way FIDL call (`send_request` +
    /// `wait_pending_into`).
    #[inline(always)]
    pub fn call(
        &mut self,
        ordinal: u64,
        flexible: bool,
        deadline: ZxTime,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        let txid = self.send_request(ordinal, flexible, req_buf, req_handles)?;
        let pending = PendingCall::new(txid, ordinal, flexible);
        self.wait_pending(pending, deadline, resp_buf, resp_handles)
    }

    /// Non-blockingly discard any already-queued messages before sending a new
    /// request, propagating any valid 24-byte zero-handle RFC-0053 epitaph.
    #[curry::verified]
    #[doc(hidden)]
    pub fn drain_queued(&self) -> Result<(), Status> {
        drain_queued_messages(&self.channel)
    }

    /// Execute a full cooperative two-way FIDL call (`send_request` +
    /// `wait_pending_may_discard_into`), draining any already-queued stale
    /// replies or unsolicited events before sending (propagating any queued
    /// RFC-0053 epitaph verbatim) and using `ZX_CHANNEL_READ_MAY_DISCARD` while
    /// waiting so an oversized late reply cannot permanently wedge subsequent
    /// calls using a smaller `resp_buf`.
    ///
    /// If an oversized message arrives *in flight* after `send_request`, it is
    /// discarded and any remaining already-queued messages are scanned without
    /// blocking for the matching `txid`. If none is queued yet, this returns
    /// `Err(Status::BUFFER_TOO_SMALL)` without blocking. Because the request was
    /// already sent, `Err(Status::BUFFER_TOO_SMALL)` does **not** mean the
    /// server did not execute it; callers must not blindly retry non-idempotent
    /// operations (size `resp_buf` to the protocol's largest reply and event for
    /// full immunity without discarding).
    #[inline(always)]
    pub fn call_may_discard(
        &mut self,
        ordinal: u64,
        flexible: bool,
        deadline: ZxTime,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        self.drain_queued()?;
        let txid = self.send_request(ordinal, flexible, req_buf, req_handles)?;
        let pending = PendingCall::new(txid, ordinal, flexible);
        self.wait_pending_may_discard(pending, deadline, resp_buf, resp_handles)
    }

    /// Execute a full two-way FIDL call using a **dedicated** [`Port`].
    ///
    /// On timeout or error, the one-shot `ZX_WAIT_ASYNC_ONCE` observer is
    /// canceled via `zx_port_cancel_key`.
    #[inline(always)]
    pub fn call_on_port(
        &mut self,
        port: &Port,
        key: u64,
        ordinal: u64,
        flexible: bool,
        deadline: ZxTime,
        req_buf: &mut [u8],
        req_handles: &mut [HandleDisposition<'_>],
        resp_buf: &mut [u8],
        resp_handles: &mut [HandleInfo],
    ) -> Result<ReplyLen, Status> {
        let txid = self.send_request(ordinal, flexible, req_buf, req_handles)?;
        let pending = PendingCall::new(txid, ordinal, flexible);
        self.wait_pending_on_port(port, key, pending, deadline, resp_buf, resp_handles)
    }
}

impl AsHandleRef for AsyncClient {
    #[curry::verified]
    fn as_handle_ref(&self) -> HandleRef<'_> {
        self.channel.as_handle_ref()
    }
}

impl Peered for AsyncClient {}

impl From<Channel> for AsyncClient {
    #[inline(always)]
    fn from(channel: Channel) -> Self {
        Self::new(channel)
    }
}

impl From<AsyncClient> for Channel {
    #[inline(always)]
    fn from(client: AsyncClient) -> Self {
        client.into_channel()
    }
}

impl<P: ProtocolMarker> From<ClientEnd<P>> for AsyncClient {
    #[inline(always)]
    fn from(end: ClientEnd<P>) -> Self {
        Self::from_client_end(end)
    }
}
