// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(target_os = "fuchsia")]
use fidl_fuchsia_bluetooth as fidl_bt;
#[cfg(target_os = "fuchsia")]
use fuchsia_bluetooth::types::{Channel, ConnectionBackendType};
use futures::{Sink, Stream};
#[cfg(target_os = "fuchsia")]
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

#[cfg(target_os = "fuchsia")]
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

#[cfg(all(test, target_os = "fuchsia"))]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use bt_channel_test_support::{Transport, create_test_channels};
    use futures::{SinkExt, StreamExt};
    use test_case::test_case;

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn config_and_create_pair_preserve_backend_and_max_tx(transport: Transport) {
        let _exec = fuchsia_async::TestExecutor::new();
        let (l2cap_local, _l2cap_remote) = create_test_channels(transport);
        let config = l2cap_local.config();

        let expected_config = match transport {
            Transport::Socket => ConnectionBackendType::Socket,
            Transport::Fidl => ConnectionBackendType::FidlClient,
        };
        assert_eq!(config, expected_config);

        let max_tx_size: u16 = 512;
        let (local, remote) = Channel::create_pair(&config, max_tx_size);
        assert_eq!(local.max_tx_packet_size(), usize::from(max_tx_size));
        assert_eq!(remote.max_tx_packet_size(), usize::from(max_tx_size));
        match transport {
            Transport::Socket => {
                assert_eq!(local.connection_type(), ConnectionBackendType::Socket);
                assert_eq!(remote.connection_type(), ConnectionBackendType::Socket);
            }
            Transport::Fidl => {
                assert_eq!(local.connection_type(), ConnectionBackendType::FidlServer);
                assert_eq!(remote.connection_type(), ConnectionBackendType::FidlClient);
            }
        }
    }

    #[fuchsia::test]
    fn fidl_server_config_falls_back_to_fidl_pair() {
        let _exec = fuchsia_async::TestExecutor::new();
        let (_l2cap_local, l2cap_remote) = create_test_channels(Transport::Fidl);
        let config = l2cap_remote.config();
        assert_eq!(config, ConnectionBackendType::FidlServer);

        let max_tx_size: u16 = 512;
        let (local, remote) = Channel::create_pair(&config, max_tx_size);
        assert_eq!(local.max_tx_packet_size(), usize::from(max_tx_size));
        assert_eq!(remote.max_tx_packet_size(), usize::from(max_tx_size));
        assert_eq!(local.connection_type(), ConnectionBackendType::FidlServer);
        assert_eq!(remote.connection_type(), ConnectionBackendType::FidlClient);
    }

    #[test_case(ConnectionBackendType::Socket ; "socket")]
    #[test_case(ConnectionBackendType::FidlClient ; "fidl")]
    #[fuchsia::test]
    async fn bidirectional_data_and_close_propagation(config: ConnectionBackendType) {
        let (mut local, mut remote) = Channel::create_pair(&config, 672);

        // Local -> remote and remote -> local via `BrEdrChannel::write`.
        let local_write_payload = vec![0x01, 0x02, 0x03];
        BrEdrChannel::write(&mut local, &local_write_payload).expect("local write succeeds");
        assert_eq!(remote.next().await, Some(Ok(local_write_payload)));

        let remote_write_payload = vec![0x04, 0x05];
        BrEdrChannel::write(&mut remote, &remote_write_payload).expect("remote write succeeds");
        assert_eq!(local.next().await, Some(Ok(remote_write_payload)));

        // Local -> remote and remote -> local via `SinkExt::send`.
        let local_send_payload = vec![0x10, 0x20, 0x30];
        local.send(local_send_payload.clone()).await.expect("local send succeeds");
        assert_eq!(remote.next().await, Some(Ok(local_send_payload)));

        let remote_send_payload = vec![0xAA, 0xBB, 0xCC, 0xDD];
        remote.send(remote_send_payload.clone()).await.expect("remote send succeeds");
        assert_eq!(local.next().await, Some(Ok(remote_send_payload)));

        // Dropping `remote` closes `local`: `next()` yields `None` and `write()` returns `Err`.
        drop(remote);
        assert_matches!(local.next().await, None);
        assert!(BrEdrChannel::write(&mut local, &[0xFF]).is_err());

        // Dropping `local` closes `remote`: `next()` yields `None` and `send()` returns `Err`.
        let (local, mut remote) = Channel::create_pair(&config, 672);
        drop(local);
        assert_matches!(remote.next().await, None);
        assert!(remote.is_closed());
        assert!(remote.send(vec![0xFF]).await.is_err());
    }
}
