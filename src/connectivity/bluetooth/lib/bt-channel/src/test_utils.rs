// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Test-only utilities for [`bt_channel::Channel`].

use bt_channel::{Channel, ChannelFactory};
use futures::channel::{mpsc, oneshot};
use futures::future::Shared;
use futures::stream::FusedStream;
use futures::{FutureExt, Sink, Stream};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Default maximum TX packet size for [`FakeChannel::create`].
pub const DEFAULT_MAX_TX: usize = 672;

/// Error returned by [`FakeChannel`] when the channel has been closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FakeChannelError {
    Closed,
}

impl fmt::Display for FakeChannelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(f, "channel closed"),
        }
    }
}

impl std::error::Error for FakeChannelError {}

/// In-memory [`Channel`] implementation for host and Fuchsia unit tests.
///
/// Backed by unbounded `futures::channel::mpsc` queues so synchronous [`write`](Self::write) and
/// `Sink::poll_ready` do not stall on backpressure.
#[derive(Debug)]
pub struct FakeChannel {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    max_tx_size: usize,
    _close_tx: oneshot::Sender<()>,
    closed_rx: Shared<oneshot::Receiver<()>>,
}

impl FakeChannel {
    /// Creates a connected pair of [`FakeChannel`]s with [`DEFAULT_MAX_TX`].
    pub fn create() -> (Self, Self) {
        Self::create_with_max_tx(DEFAULT_MAX_TX)
    }

    /// Creates a connected pair of [`FakeChannel`]s with the specified `max_tx_size` (in bytes).
    pub fn create_with_max_tx(max_tx_size: usize) -> (Self, Self) {
        let (tx1, rx1) = mpsc::unbounded();
        let (tx2, rx2) = mpsc::unbounded();
        let (close_tx1, close_rx1) = oneshot::channel();
        let (close_tx2, close_rx2) = oneshot::channel();
        (
            Self {
                tx: tx1,
                rx: rx2,
                max_tx_size,
                _close_tx: close_tx1,
                closed_rx: close_rx2.shared(),
            },
            Self {
                tx: tx2,
                rx: rx1,
                max_tx_size,
                _close_tx: close_tx2,
                closed_rx: close_rx1.shared(),
            },
        )
    }

    /// Returns the maximum TX packet size supported by this channel, in bytes.
    pub fn max_tx_packet_size(&self) -> usize {
        self.max_tx_size
    }

    /// Attempts to write a packet to the channel without blocking.
    pub fn write(&self, bytes: &[u8]) -> Result<(), FakeChannelError> {
        self.tx.unbounded_send(bytes.to_vec()).map_err(|_| FakeChannelError::Closed)
    }

    /// Returns `true` if the peer has closed the channel.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Returns a future that resolves once the peer closes or drops its endpoint.
    pub fn closed(&self) -> impl Future<Output = Result<(), FakeChannelError>> + Send + 'static {
        let closed_rx = self.closed_rx.clone();
        async move {
            let _ = closed_rx.await;
            Ok(())
        }
    }
}

impl Stream for FakeChannel {
    type Item = Result<Vec<u8>, FakeChannelError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.rx).poll_next(cx).map(|opt| opt.map(Ok))
    }
}

impl FusedStream for FakeChannel {
    fn is_terminated(&self) -> bool {
        self.rx.is_terminated()
    }
}

impl Sink<Vec<u8>> for FakeChannel {
    type Error = FakeChannelError;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.is_closed() {
            Poll::Ready(Err(FakeChannelError::Closed))
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Vec<u8>) -> Result<(), Self::Error> {
        if self.is_closed() {
            return Err(FakeChannelError::Closed);
        }
        self.tx.unbounded_send(item).map_err(|_| FakeChannelError::Closed)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_flush(cx)
    }
}

impl Channel for FakeChannel {
    type ChannelError = FakeChannelError;

    fn max_tx_packet_size(&self) -> usize {
        FakeChannel::max_tx_packet_size(self)
    }

    fn write(&self, bytes: &[u8]) -> Result<(), Self::ChannelError> {
        FakeChannel::write(self, bytes)
    }

    fn is_closed(&self) -> bool {
        FakeChannel::is_closed(self)
    }

    fn closed(&self) -> impl Future<Output = Result<(), Self::ChannelError>> + Send + 'static {
        FakeChannel::closed(self)
    }
}

impl ChannelFactory for FakeChannel {
    type Config = ();

    fn config(&self) -> Self::Config {}

    fn create_pair(_config: &Self::Config, max_tx_size: u16) -> (Self, Self) {
        Self::create_with_max_tx(usize::from(max_tx_size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use futures::executor::block_on;
    use futures::{SinkExt, StreamExt};

    #[test]
    fn bidirectional_send_write_and_receive() {
        let (mut local, mut remote) = FakeChannel::create_with_max_tx(512);
        assert_eq!(Channel::max_tx_packet_size(&local), 512);
        assert_eq!(Channel::max_tx_packet_size(&remote), 512);
        assert!(!Channel::is_closed(&local));
        assert!(!Channel::is_closed(&remote));

        Channel::write(&local, b"hello").expect("write succeeds");
        block_on(remote.send(b"world".to_vec())).expect("sink send succeeds");

        assert_eq!(block_on(remote.next()), Some(Ok(b"hello".to_vec())));
        assert_eq!(block_on(local.next()), Some(Ok(b"world".to_vec())));
    }

    #[test]
    fn peer_drop_signals_closed_and_terminates_stream() {
        let (mut local, remote) = FakeChannel::create();
        assert_eq!(Channel::max_tx_packet_size(&local), DEFAULT_MAX_TX);
        let mut closed_fut = std::pin::pin!(Channel::closed(&local));
        assert!(closed_fut.as_mut().now_or_never().is_none());

        Channel::write(&remote, b"last").expect("write before drop");
        drop(remote);

        assert!(Channel::is_closed(&local));
        assert_eq!(Channel::write(&local, b"after"), Err(FakeChannelError::Closed));
        assert_eq!(block_on(local.send(b"after".to_vec())), Err(FakeChannelError::Closed));
        // Both a pre-existing and a newly created `closed()` future resolve after peer drop.
        assert_eq!(block_on(closed_fut), Ok(()));
        assert_eq!(block_on(Channel::closed(&local)), Ok(()));

        // Buffered packet drains before stream terminates.
        assert!(!local.is_terminated());
        assert_eq!(block_on(local.next()), Some(Ok(b"last".to_vec())));
        assert_eq!(block_on(local.next()), None);
        assert!(local.is_terminated());
    }

    #[test]
    fn sink_close_is_flush_only() {
        let (mut local, mut remote) = FakeChannel::create();
        let mut local_closed = std::pin::pin!(Channel::closed(&local));

        // `SinkExt::close` only flushes and does not tear down the link (matching Fuchsia
        // `SocketConnection` / `FidlClientConnection`).
        block_on(remote.close()).expect("sink close flushes");
        assert!(!Channel::is_closed(&remote));
        assert!(!Channel::is_closed(&local));
        assert!(local_closed.as_mut().now_or_never().is_none());

        Channel::write(&remote, b"after_sink_close").expect("write succeeds after sink close");
        assert_eq!(block_on(local.next()), Some(Ok(b"after_sink_close".to_vec())));
    }

    #[test]
    fn channel_factory_creates_connected_pair_with_max_tx() {
        let (seed, _seed_peer) = FakeChannel::create();
        let config = ChannelFactory::config(&seed);
        let (local, mut remote) = FakeChannel::create_pair(&config, 256);
        assert_eq!(Channel::max_tx_packet_size(&local), 256);
        assert_eq!(Channel::max_tx_packet_size(&remote), 256);

        Channel::write(&local, b"pair").expect("write succeeds");
        assert_eq!(block_on(remote.next()), Some(Ok(b"pair".to_vec())));
    }
}
