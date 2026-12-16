// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Non-blocking `Port`- and cooperative-wait two-way FIDL v2 client runtime
//! (`//sdk/vx/vx_fidl:vx_fidl_async_client`).
//!
//! Mirroring upstream Fuchsia's single-threaded `fidl::client::Client`, this
//! crate performs two-way FIDL transactions and server-event receives without
//! ever blocking in `zx_channel_call`.
//!
//! # Modules
//!
//! - [`types`]: compact register-friendly transaction descriptors and outcome enums.
//! - [`transport`]: verified send, reply/event validation, and wait/poll primitives.
//! - [`client`]: RAII [`AsyncClient`] pairing an owned `Channel` with a monotonic `txid` counter.
//! - [`proxy`]: [`AsyncProxy`], [`AsyncProtocolMarker`], [`NoSyncProxy`], and creation helpers.
//!
//! # Safety, Protocol & Verification Invariants
//!
//! - 100% safe (`#![forbid(unsafe_code)]`), `#![no_std]`, zero heap allocation,
//!   zero indirect calls.
//! - Userspace `txid`s allocate monotonically in `1..=0x7FFF_FFFF`
//!   ([`USERSPACE_TXID_MASK`]), disjoint from kernel `zx_channel_call` txids
//!   (`0x8000_0000..=0xFFFF_FFFF`).
//! - Unsolicited non-epitaph events (`txid == 0`) and late replies to earlier
//!   timed-out calls (`0 < txid < expected.txid`, matching upstream
//!   `MessageInterest::Discard`) have all attached handles closed cleanly via
//!   `vx_fidl::server::close_handle_infos` and return
//!   `Ok(ReadReplyOutcome::EventSkipped)` / `Ok(ReadReplyOutcome::StaleSkipped)`
//!   from [`read_reply_matching_txid_into`]; [`poll_reply`], [`wait_for_reply`],
//!   and [`wait_for_reply_on_port`] automatically skip them and continue
//!   draining/waiting. Bogus/never-issued non-zero reply `txid`s
//!   (`txid > expected.txid`) close their handles and return
//!   `Err(Status::IO_INVALID)` per upstream `InvalidResponseTxid`.
//! - Epitaph errors (`ordinal == FIDL_ORDINAL_EPITAPH`) return their exact
//!   negative [`Status`] verbatim per RFC-0053 (including [`Status::NEXT`] and
//!   [`Status::SHOULD_WAIT`]), cleanly disambiguated from internal loop states
//!   via [`ReadReplyOutcome`].
//! - Dynamic header flags follow RFC-0138: on known ordinals (including
//!   epitaphs), all 256 `dynamic_flags` values are accepted via
//!   `vx_fidl_wire::parse_header`.
//! - Monotonic txid note: `0 < txid < expected.txid` classification assumes the
//!   31-bit userspace txid counter (`1..=0x7FFF_FFFF`) has not wrapped around
//!   (over 2 billion sequential calls on a single channel).
//! - Event-wait helpers ([`validate_event_header`], [`read_event_into`],
//!   [`wait_for_event_into`], [`wait_for_event_on_port_into`]) are strict and
//!   intended for single-event waits on quiet/fresh channels: unlike the reply
//!   path, they do not skip unrelated events or late replies, and instead close
//!   attached handles and return `Err(Status::INVALID_ARGS)`.
#![no_std]
#![forbid(unsafe_code)]

mod client;
mod proxy;
mod transport;
mod types;

pub use client::AsyncClient;
pub use proxy::{
    AsyncProtocolMarker, AsyncProxy, NoSyncProxy, create_async_proxy, into_async_proxy,
};
pub use transport::{
    arm_reply_wait, next_txid, poll_reply, read_event_into, read_reply_matching_txid,
    read_reply_matching_txid_into, read_reply_matching_txid_may_discard_into, send_request,
    validate_event_header, validate_reply_header, wait_for_event_into, wait_for_event_on_port_into,
    wait_for_reply, wait_for_reply_into, wait_for_reply_may_discard_into, wait_for_reply_on_port,
    wait_for_reply_on_port_into, wait_port_signal,
};
pub use types::{
    PendingCall, PollReply, PortWait, ReadReply, ReadReplyOutcome, ReplyLen, Txid,
    USERSPACE_TXID_MASK,
};
pub use vx_async::CHANNEL_WAIT_SIGNALS as REPLY_WAIT_SIGNALS;
pub use vx_fidl::{AlignedBuf, decode_epitaph};
pub use vx_fidl_wire::{FIDL_EPITAPH_SIZE, FIDL_ORDINAL_EPITAPH};
pub use vx_zx::Status;
