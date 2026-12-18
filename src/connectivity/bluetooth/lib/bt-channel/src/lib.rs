// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use futures::stream::FusedStream;
use futures::{Sink, Stream};
use std::error::Error;
use std::fmt::Debug;
use std::future::Future;

/// A bidirectional Bluetooth packet channel (e.g., an L2CAP or RFCOMM channel).
///
/// `Unpin` allows polling directly with `StreamExt::next` and `SinkExt::send`, and `'static`
/// allows moving channels into long-lived protocol driver futures.
///
/// Callers should drop the channel to close the underlying link rather than relying on
/// `Sink::poll_close`, which may only flush pending writes on some backends.
pub trait Channel:
    Stream<Item = Result<Vec<u8>, Self::ChannelError>>
    + FusedStream
    + Sink<Vec<u8>, Error = Self::ChannelError>
    + Unpin
    + Send
    + 'static
{
    /// The error type returned when reading from or writing to the channel fails.
    type ChannelError: Error + Send + Sync + 'static;

    /// Returns the maximum TX packet size supported by this channel, in bytes.
    fn max_tx_packet_size(&self) -> usize;

    /// Attempts to write a packet to the channel without blocking.
    ///
    /// # Errors
    ///
    /// Returns an error if the packet cannot be written (for example, if the channel is closed,
    /// its send buffer is full, or the packet exceeds backend limits). Exact failure conditions
    /// vary by backend; test fakes may only report closure.
    fn write(&self, bytes: &[u8]) -> Result<(), Self::ChannelError>;

    /// Returns `true` if the channel has been closed.
    fn is_closed(&self) -> bool;

    /// Returns a future that resolves once the peer closes the channel.
    ///
    /// # Errors
    ///
    /// Resolves to `Ok(())` on normal peer closure. Returns an error only if waiting on the
    /// underlying transport fails.
    fn closed(&self) -> impl Future<Output = Result<(), Self::ChannelError>> + Send + 'static;
}

/// Capability for a [`Channel`] type to construct connected in-process `(local, remote)` pairs.
///
/// Used by multiplexing protocols (such as RFCOMM) that spawn new logical channels on demand
/// using per-session transport configuration extracted from an existing channel.
pub trait ChannelFactory: Sized {
    /// Per-session configuration extracted from a channel and passed to [`Self::create_pair`].
    type Config: Clone + Debug + Send + Sync + 'static;

    /// Extracts the per-session configuration from this channel.
    fn config(&self) -> Self::Config;

    /// Creates a connected `(local, remote)` pair of channels with the given `config` and
    /// `max_tx_size` (in bytes).
    ///
    /// On asymmetric backends the two ends are not interchangeable: `local` is retained by the
    /// multiplexer/server side, while `remote` is handed to the peer or application client (for
    /// example, Fuchsia FIDL channels return `(server, client)` where only the `remote` client
    /// end can be converted back into a FIDL channel).
    fn create_pair(config: &Self::Config, max_tx_size: u16) -> (Self, Self);
}
