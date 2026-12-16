// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Transport traits and packet envelope connecting [`crate::hci::HciRunner`] to a controller.
//!
//! An HCI transport splits into a receive half implementing [`HciRx`] and a send half implementing
//! [`HciTx`] so inbound packet reads and outbound packet writes proceed concurrently without a
//! shared transport lock.
//!
//! [`IncomingHciPacket`] wraps inbound events in shared [`Buffer`] views so [`crate::events`] can
//! fan them out without copying, and wraps inbound ACL, SCO, and ISO data frames in exclusive
//! [`BufferMut`] views. Both [`Buffer`] and [`BufferMut`] are `!Send` and `!Sync` for
//! single-threaded execution.

use sapphire_buffer::{Buffer, BufferMut};

/// Errors reported by an HCI transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {}

/// The receive half of an HCI transport.
// The returned futures are not required to be `Send`.
// TODO(https://fxbug.dev/535983448): Replace with a `Stream` of `IncomingHciPacket`s.
#[allow(async_fn_in_trait)]
pub trait HciRx<'buf> {
    /// Waits for the next packet from the controller.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if reading from the controller transport fails.
    async fn next_packet(&mut self) -> Result<IncomingHciPacket<'buf>, TransportError>;
}

/// The send half of an HCI transport.
// The returned futures are not required to be `Send`.
// TODO(https://fxbug.dev/535983448): Replace with a `Sink` of outgoing packets.
#[allow(async_fn_in_trait)]
pub trait HciTx {
    /// Sends one HCI command packet without an H4 packet indicator byte to the controller.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if writing `packet` to the controller transport fails.
    // TODO(https://fxbug.dev/535983448): Take a validated outgoing packet enum covering commands
    // and data instead of raw command bytes once data channels are added.
    async fn send_packet(&mut self, packet: impl AsRef<[u8]>) -> Result<(), TransportError>;
}

/// An HCI packet received from the controller without an H4 packet indicator byte.
///
/// The buffer for every variant must span the exact packet length declared by its HCI header, with
/// no missing or trailing bytes. Truncated buffers or trailing bytes cause
/// [`HciRunner::run`](crate::hci::HciRunner::run) to fail with
/// [`HciError::ControllerError`](crate::hci::HciError::ControllerError).
///
/// # Examples
///
/// ```
/// use sapphire_buffer::BufferMut;
/// use sapphire_hci::transport::IncomingHciPacket;
///
/// let mut raw = [0x01u8, 0x00, 0x00, 0x00];
/// let buf = BufferMut::new(&mut raw[..]);
///
/// let packet = IncomingHciPacket::Acl(buf);
/// assert!(matches!(packet, IncomingHciPacket::Acl(b) if b.len() == 4));
/// ```
pub enum IncomingHciPacket<'buf> {
    /// An HCI event packet backed by a shared, read-only [`Buffer`].
    Event(Buffer<'buf>),
    /// An HCI ACL data packet backed by an exclusive [`BufferMut`].
    Acl(BufferMut<'buf>),
    /// An HCI SCO synchronous data packet backed by an exclusive [`BufferMut`].
    Sco(BufferMut<'buf>),
    /// An HCI ISO isochronous data packet backed by an exclusive [`BufferMut`].
    Iso(BufferMut<'buf>),
}
