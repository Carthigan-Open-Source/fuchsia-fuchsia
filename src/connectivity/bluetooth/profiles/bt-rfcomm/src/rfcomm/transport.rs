// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_bluetooth as fidl_bt;
use fuchsia_bluetooth::types::{Channel, ConnectionBackendType};
use futures::{Sink, Stream};
use log::warn;
use std::fmt::Debug;

/// A bidirectional packet channel used by RFCOMM for both the underlying L2CAP link and
/// multiplexed RFCOMM DLCs.
///
/// The `Unpin` bound allows polling the channel directly with `StreamExt::next` and
/// `SinkExt::send`, and `'static` is required because channels are moved into the `'static`
/// session and channel runner futures.
pub trait BrEdrChannel:
    Stream<Item = Result<Vec<u8>, Self::ChannelError>>
    + Sink<Vec<u8>, Error = Self::ChannelError>
    + Sized
    + Unpin
    + Send
    + 'static
{
    /// The error type returned when reading from or writing to the channel fails.
    type ChannelError: Debug + Send + 'static;

    /// Per-session configuration extracted from the L2CAP channel and passed to
    /// [`BrEdrChannel::create_pair`] when opening DLCs.
    type Config: Clone + Debug + Send + Sync + 'static;

    /// Returns the maximum TX packet size supported by this channel, in bytes.
    fn max_tx_packet_size(&self) -> usize;

    /// Attempts to write a packet to the channel without blocking.
    fn write(&mut self, bytes: &[u8]) -> Result<(), Self::ChannelError>;

    /// Extracts the per-session configuration from the L2CAP channel during session
    /// initialization, to be passed to [`BrEdrChannel::create_pair`] when opening DLCs.
    fn config(&self) -> Self::Config;

    /// Creates a connected `(local, remote)` pair of DLC channels with the given `config` and
    /// `max_tx_size` (in bytes).
    ///
    /// The `local` end is driven by the RFCOMM session channel and the `remote` end is delivered
    /// to the RFCOMM application.
    fn create_pair(config: &Self::Config, max_tx_size: u16) -> (Self, Self);
}

impl BrEdrChannel for Channel {
    type ChannelError = <Self as Sink<Vec<u8>>>::Error;
    type Config = ConnectionBackendType;

    fn max_tx_packet_size(&self) -> usize {
        self.max_tx_size()
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Self::ChannelError> {
        Channel::write(self, bytes).map(|_| ())
    }

    fn config(&self) -> Self::Config {
        let backend_type = self.connection_type();
        if backend_type == ConnectionBackendType::FidlServer {
            warn!("RFCOMM session initialized with unexpected FidlServer backend type");
        }
        backend_type
    }

    fn create_pair(config: &Self::Config, max_tx_size: u16) -> (Self, Self) {
        match config {
            ConnectionBackendType::Socket => {
                Channel::create_socket_pair_with_max_tx(max_tx_size.into())
            }
            ConnectionBackendType::FidlClient | ConnectionBackendType::FidlServer => {
                let (proxy, stream) =
                    fidl::endpoints::create_proxy_and_stream::<fidl_bt::ChannelMarker>();
                let remote = Channel::from_fidl_client(proxy, max_tx_size.into());
                let local = Channel::from_fidl_server(stream, max_tx_size.into());
                (local, remote)
            }
        }
    }
}
