// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::num::NonZeroU64;
use futures::prelude::*;
use futures::task::{Context, Poll};
use netext::TokioAsyncReadExt;
use std::fmt;
use std::io::{Error, ErrorKind};
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;
use timeout::timeout;
use tokio::net::TcpStream;

const FB_HANDSHAKE: [u8; 4] = *b"FB01";

///////////////////////////////////////////////////////////////////////////////
// TcpNetworkInterface
//

pub struct TcpNetworkInterface<T> {
    stream: T,
    read_avail_bytes: Option<NonZeroU64>,
    /// Returns a tuple of (avail_bytes, bytes_read, bytes)
    read_task:
        Option<Pin<Box<dyn Future<Output = std::io::Result<(u64, usize, Box<[u8]>)>> + Send>>>,
    /// Task to write a Fastboot over TCP message.
    ///
    /// In TCP mode the Fastboot Protocol expects the first 8 bytes (sizeof u64) of each message
    /// to indicate the size in bytes of the rest of the message. The task writes these bytes and
    /// the data passed to `poll_write` together, so that they can be sent in one segment instead
    /// of the data waiting for the peer to acknowledge the header.
    ///
    /// The task resolves to the length of the data without the header, which is what `poll_write`
    /// reports as written in order to follow the `AsyncWrite` contract. For example, writing a
    /// `16` byte message sends `24` bytes, but `AsyncWrite` operations like `write_all` expect
    /// `16`.
    write_task: Option<Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send>>>,
}

impl<T> TcpNetworkInterface<T> {
    pub fn new(stream: T) -> Self {
        Self { stream, read_avail_bytes: None, read_task: None, write_task: None }
    }
}

impl<T> fmt::Debug for TcpNetworkInterface<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpNetworkInterface")
            .field("read_avail_bytes", &self.read_avail_bytes)
            .finish()
    }
}

impl<T> AsyncRead for TcpNetworkInterface<T>
where
    T: AsyncRead + std::marker::Unpin + Clone + Send + 'static,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let buf_len = buf.len();
        let avail_bytes = self.read_avail_bytes;
        let mut stream = self.stream.clone();
        let task = self.read_task.get_or_insert_with(|| {
            Box::pin(async move {
                let mut avail_bytes = match avail_bytes {
                    Some(value) => value.into(),
                    None => {
                        let mut pkt_len = [0; 8];
                        let bytes_read = stream.read(&mut pkt_len).await?;
                        if bytes_read != pkt_len.len() {
                            return Err(std::io::Error::other(format!(
                                "Could not read packet header"
                            )));
                        }
                        u64::from_be_bytes(pkt_len)
                    }
                };

                // Mild TOCTOU issue but better safe than sorry.
                if avail_bytes > buf_len.try_into().unwrap() {
                    return Err(std::io::Error::other(format!(
                        "Expected too many bytes: would read {avail_bytes}, but buf size is {buf_len}"
                    )));
                }

                let mut data_buf = vec![0; avail_bytes.try_into().unwrap()].into_boxed_slice();
                let bytes_read: u64 = stream.read(&mut data_buf).await?.try_into().unwrap();
                avail_bytes -= bytes_read;

                Ok((avail_bytes, bytes_read.try_into().unwrap(), data_buf))
            })
        });

        match task.as_mut().poll(cx) {
            Poll::Ready(Ok((avail_bytes, bytes_read, data))) => {
                self.read_task = None;
                self.read_avail_bytes = NonZeroU64::new(avail_bytes);
                if bytes_read > buf_len && bytes_read > data.len() {
                    return Poll::Ready(Err(Error::new(
                        ErrorKind::InvalidData,
                        format!(
                            "Expected too many bytes: would read {bytes_read}, but buf size is {buf_len}",
                        ),
                    )));
                }
                buf[0..bytes_read].copy_from_slice(&data[0..bytes_read]);
                Poll::Ready(Ok(bytes_read))
            }
            Poll::Ready(Err(e)) => {
                self.read_task = None;
                Poll::Ready(Err(e))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T> AsyncWrite for TcpNetworkInterface<T>
where
    T: AsyncWrite + std::marker::Unpin + Clone + Send + 'static,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let mut stream = self.stream.clone();
        let task = self.write_task.get_or_insert_with(|| {
            let len = buf.len();
            let header = TryInto::<u64>::try_into(len).unwrap().to_be_bytes();
            let data = [&header[..], buf].concat().into_boxed_slice();
            Box::pin(async move {
                let mut start = 0;
                while start < data.len() {
                    // We won't always succeed in writing the entire buffer at once, so
                    // we try repeatedly until everything is written.
                    let written = stream.write(&data[start..]).await?;
                    if written == 0 {
                        return Err(std::io::Error::other(format!("Write made no progress")));
                    }

                    start += written;
                }
                Ok(len)
            })
        });
        match task.as_mut().poll(cx) {
            Poll::Ready(r) => {
                self.write_task = None;
                Poll::Ready(r)
            }
            Poll::Pending => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        unimplemented!();
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        unimplemented!();
    }
}

async fn handshake<T: AsyncWrite + AsyncRead + std::marker::Unpin>(
    stream: &mut T,
) -> Result<(), crate::FastbootTransportError> {
    stream.write_all(&FB_HANDSHAKE).await.map_err(crate::FastbootTransportError::SendError)?;
    let mut response = [0; 4];
    stream.read_exact(&mut response).await.map_err(crate::FastbootTransportError::RecvError)?;
    if response != FB_HANDSHAKE {
        return Err(crate::FastbootTransportError::InvalidHandshake);
    }
    Ok(())
}

/// Timeout in seconds waiting for a valid fastboot TCP handshake.
pub const HANDSHAKE_TIMEOUT: &str = "fastboot.tcp.handshake.timeout";

pub const RETRY_WAIT_SECONDS: u64 = 5;
const FASTBOOT_PORT: u16 = 5554;
pub const HANDSHAKE_TIMEOUT_MILLIS: u64 = 1000;

pub async fn open_once(
    target: &SocketAddr,
    handshake_timeout: Duration,
) -> Result<
    TcpNetworkInterface<netext::MultithreadedTokioAsyncWrapper<TcpStream>>,
    crate::FastbootTransportError,
> {
    let mut addr: SocketAddr = target.clone();
    if addr.port() == 0 {
        log::debug!("Address does not have port set ({addr:?}. Using default:  {FASTBOOT_PORT}");
        addr.set_port(FASTBOOT_PORT);
    }

    log::debug!("Trying to establish TCP Connection to address: {addr:?}");
    timeout(handshake_timeout, async {
        let stream =
            TcpStream::connect(addr).await.map_err(|e| crate::FastbootTransportError::Io(e))?;
        // Fastboot is request/response, so don't let Nagle's algorithm hold a message until the
        // device acknowledges the previous one, which devices may delay.
        if let Err(e) = stream.set_nodelay(true) {
            log::warn!("Could not set TCP_NODELAY on the connection to {addr:?}: {e}");
        }
        let mut stream = stream.into_multithreaded_futures_stream();
        handshake(&mut stream).await?;
        Ok(TcpNetworkInterface::new(stream))
    })
    .await
    .map_err(|_| crate::FastbootTransportError::Timeout)?
}

#[cfg(test)]
mod test {
    use super::*;
    use anyhow::Result;
    use pretty_assertions::assert_eq;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct TestAsyncIo {
        data: Box<[u8]>,
    }

    impl AsyncRead for TestAsyncIo {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<std::io::Result<usize>> {
            let len = std::cmp::min(buf.len(), self.data.len());
            buf[..len].copy_from_slice(&self.data[..len]);
            Poll::Ready(Ok(len))
        }
    }

    impl AsyncWrite for TestAsyncIo {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let len = std::cmp::min(buf.len(), self.data.len());
            self.data[..len].copy_from_slice(&buf[..len]);
            Poll::Ready(Ok(len))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            unimplemented!();
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            unimplemented!();
        }
    }

    #[derive(Clone)]
    struct TestInnerWriter {
        inner: Arc<Mutex<Vec<u8>>>,
    }

    impl AsyncWrite for TestInnerWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.inner.lock().unwrap().extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            unimplemented!();
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            unimplemented!();
        }
    }

    impl AsyncRead for TestInnerWriter {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut [u8],
        ) -> Poll<std::io::Result<usize>> {
            unimplemented!();
        }
    }

    /// Accepts at most `max_write` bytes per write and records the size of each write.
    #[derive(Clone)]
    struct TestChunkedWriter {
        inner: Arc<Mutex<Vec<u8>>>,
        writes: Arc<Mutex<Vec<usize>>>,
        max_write: usize,
    }

    impl AsyncWrite for TestChunkedWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let len = std::cmp::min(buf.len(), self.max_write);
            self.inner.lock().unwrap().extend_from_slice(&buf[..len]);
            self.writes.lock().unwrap().push(len);
            Poll::Ready(Ok(len))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            unimplemented!();
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            unimplemented!();
        }
    }

    #[fuchsia::test]
    async fn test_async_write_sends_header_with_data() -> std::io::Result<()> {
        let inner = Arc::new(Mutex::new(vec![]));
        let writes = Arc::new(Mutex::new(vec![]));
        let stream =
            TestChunkedWriter { inner: inner.clone(), writes: writes.clone(), max_write: 64 };
        let mut interface = TcpNetworkInterface::new(stream);

        assert_eq!(interface.write(&[0, 1, 2]).await?, 3, "reported length");
        assert_eq!(*writes.lock().unwrap(), vec![11], "one write for header and data");
        assert_eq!(
            *inner.lock().unwrap(),
            vec![0, 0, 0, 0, 0, 0, 0, 3, 0, 1, 2],
            "stream contents"
        );
        Ok(())
    }

    #[fuchsia::test]
    async fn test_async_write_partial_writes() -> std::io::Result<()> {
        let inner = Arc::new(Mutex::new(vec![]));
        let writes = Arc::new(Mutex::new(vec![]));
        let stream =
            TestChunkedWriter { inner: inner.clone(), writes: writes.clone(), max_write: 4 };
        let mut interface = TcpNetworkInterface::new(stream);

        assert_eq!(interface.write(&[0, 1, 2]).await?, 3, "reported length");
        assert_eq!(*writes.lock().unwrap(), vec![4, 4, 3], "writes");
        assert_eq!(
            *inner.lock().unwrap(),
            vec![0, 0, 0, 0, 0, 0, 0, 3, 0, 1, 2],
            "stream contents"
        );
        Ok(())
    }

    #[fuchsia::test]
    async fn test_async_write_includes_header() -> Result<()> {
        let inner = Arc::new(Mutex::new(vec![]));
        let stream = TestInnerWriter { inner: inner.clone() };
        let mut interface = TcpNetworkInterface::new(stream);

        let bytes = vec![0, 1, 2];
        interface.write_all(&bytes).await?;
        assert_eq!(
            *inner.lock().unwrap(),
            vec![0, 0, 0, 0, 0, 0, 0, 3, 0, 1, 2],
            "stream contents"
        );
        Ok(())
    }

    #[fuchsia::test]
    async fn test_read_wrapper() -> Result<()> {
        let msg = "O, that this too too solid flesh would melt";
        let mut data = (msg.as_bytes().len() as u64).to_be_bytes().to_vec();
        data.extend(msg.as_bytes());
        let data = data.into_boxed_slice();
        let stream = TestAsyncIo { data };
        let mut interface = TcpNetworkInterface::new(stream);

        let mut buf = [0u8; 64];
        let len = interface.read(&mut buf).await?;
        assert_eq!(interface.stream.data[0..8], (len as u64).to_be_bytes());
        assert_eq!(msg.as_bytes().len(), len);
        assert_eq!(&interface.stream.data[..len], &buf[..len]);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_read_too_much_data() {
        let stream = TestAsyncIo { data: 0x80u64.to_be_bytes().to_vec().into_boxed_slice() };
        let mut interface = TcpNetworkInterface::new(stream);

        let mut buf = [0u8; 64];
        let res = interface.read(&mut buf).await;
        assert!(res.is_err());
    }
}
