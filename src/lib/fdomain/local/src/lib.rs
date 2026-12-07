// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fdomain_client::{Channel, Client, FDomainTransport};
use fdomain_container::FDomain;
pub use fdomain_container::RawChannel;
use fdomain_container::wire::FDomainCodec;
#[cfg(target_os = "fuchsia")]
use fidl::endpoints::ClientEnd;
#[cfg(target_os = "fuchsia")]
use fidl_fuchsia_io as fio;
use futures::stream::Stream;
use futures::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, FutureExt, StreamExt, select};
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Context, Poll};

/// An FDomain that is designed to be used in the same process it was created
/// in. I.e. no networking, just a bucket of handles right here where you can
/// use them.
struct LocalFDomain(FDomainCodec);

impl LocalFDomain {
    /// Create a new FDomain client that points to a new local FDomain.
    #[cfg(target_os = "fuchsia")]
    fn new_client(
        namespace: impl Fn() -> Result<ClientEnd<fio::DirectoryMarker>, fidl::Status> + Send + 'static,
    ) -> Arc<Client> {
        let (client, fut) = Client::new(LocalFDomain(FDomainCodec::new(FDomain::new(namespace))));
        fuchsia_async::Task::spawn(fut).detach();
        client
    }

    /// Create a new empty FDomain client.
    fn new_client_empty() -> Arc<Client> {
        let (client, fut) = Client::new(LocalFDomain(FDomainCodec::new(FDomain::new_empty())));
        fuchsia_async::Task::spawn(fut).detach();
        client
    }

    /// Create a new FDomain client with an FDomain channel callback for the namespace
    /// and an optional pre-inserted external channel.
    fn new_client_fdomain_inner(
        raw_channel: Option<RawChannel>,
        namespace: impl Fn(Channel) + Send + 'static,
    ) -> (Arc<Client>, Option<Channel>) {
        let (sender, mut receiver) = futures::channel::mpsc::unbounded();
        let client_holder = Arc::new(OnceLock::<Weak<Client>>::new());
        let client_holder_clone = Arc::clone(&client_holder);
        let mut fdomain = FDomain::new_with_namespace_channel(move |server_hid| {
            if let Some(client_weak) = client_holder_clone.get() {
                if let Some(client) = client_weak.upgrade() {
                    let channel = client.channel_from_handle_id(server_hid);
                    let _ = sender.unbounded_send(channel);
                }
            }
        });
        let hid = raw_channel.map(|raw| fdomain.insert_channel(raw));
        let (client, fut) = Client::new(LocalFDomain(FDomainCodec::new(fdomain)));
        let _ = client_holder.set(Arc::downgrade(&client));
        fuchsia_async::Task::spawn(fut).detach();
        fuchsia_async::Task::spawn(async move {
            while let Some(channel) = receiver.next().await {
                namespace(channel);
            }
        })
        .detach();
        let channel = hid.map(|hid| client.channel_from_handle_id(hid));
        (client, channel)
    }

    /// Create a new FDomain client that points to a new local FDomain with an
    /// FDomain channel callback for the namespace.
    fn new_client_fdomain(namespace: impl Fn(Channel) + Send + 'static) -> Arc<Client> {
        Self::new_client_fdomain_inner(None, namespace).0
    }
}

impl FDomainTransport for LocalFDomain {
    fn poll_send_message(
        mut self: Pin<&mut Self>,
        msg: &[u8],
        _ctx: &mut Context<'_>,
    ) -> Poll<Result<(), Option<std::io::Error>>> {
        Poll::Ready(self.0.message(msg).map_err(|x| Some(std::io::Error::other(x))))
    }
}

impl Stream for LocalFDomain {
    type Item = Result<Box<[u8]>, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.0).poll_next(cx).map_err(std::io::Error::other)
    }
}

/// Create a new FDomain client that points to a new local FDomain.
#[cfg(target_os = "fuchsia")]
pub fn local_client(
    namespace: impl Fn() -> Result<ClientEnd<fio::DirectoryMarker>, fidl::Status> + Send + 'static,
) -> Arc<Client> {
    LocalFDomain::new_client(namespace)
}

/// Create a new FDomain client that points to a new local FDomain using a pure
/// FDomain channel callback to serve the namespace.
#[cfg(not(target_os = "fuchsia"))]
pub fn local_client(namespace: impl Fn(Channel) + Send + 'static) -> Arc<Client> {
    LocalFDomain::new_client_fdomain(namespace)
}

/// Create a new FDomain client that points to a new local FDomain using a pure
/// FDomain channel callback to serve the namespace.
pub fn local_client_fdomain(namespace: impl Fn(Channel) + Send + 'static) -> Arc<Client> {
    LocalFDomain::new_client_fdomain(namespace)
}

pub fn local_client_empty() -> Arc<Client> {
    LocalFDomain::new_client_empty()
}

/// Create a new FDomain client that imports `raw_channel` and uses a pure
/// FDomain channel callback to serve the namespace.
pub fn local_client_with_channel(
    raw_channel: RawChannel,
    namespace: impl Fn(Channel) + Send + 'static,
) -> (Arc<Client>, Channel) {
    let (client, channel) = LocalFDomain::new_client_fdomain_inner(Some(raw_channel), namespace);
    (client, channel.expect("channel was inserted"))
}

/// Create a new empty FDomain client that imports `raw_channel`.
pub fn local_client_from_channel(raw_channel: RawChannel) -> (Arc<Client>, Channel) {
    let mut fdomain = FDomain::new_empty();
    let hid = fdomain.insert_channel(raw_channel);
    let (client, fut) = Client::new(LocalFDomain(FDomainCodec::new(fdomain)));
    fuchsia_async::Task::spawn(fut).detach();
    let channel = client.channel_from_handle_id(hid);
    (client, channel)
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    let mut read = 0;
    while read < len_buf.len() {
        let n = reader.read(&mut len_buf[read..]).await?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading FDomain frame length",
            ));
        }
        read += n;
    }
    let len = usize::try_from(u32::from_le_bytes(len_buf))
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too large"))?;
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &[u8]) -> std::io::Result<()> {
    let len: u32 = frame.len().try_into().map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "FDomain frame exceeded u32 capacity")
    })?;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(frame).await?;
    writer.flush().await?;
    Ok(())
}

async fn serve_stream_inner<R, W>(
    fdomain: FDomain,
    mut reader: R,
    mut writer: W,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (inbound_tx, mut inbound_rx) = futures::channel::mpsc::unbounded::<Vec<u8>>();
    let (outbound_tx, mut outbound_rx) = futures::channel::mpsc::unbounded::<Box<[u8]>>();

    let read_fut = async move {
        while let Some(frame) = read_frame(&mut reader).await? {
            if inbound_tx.unbounded_send(frame).is_err() {
                break;
            }
        }
        Ok::<(), std::io::Error>(())
    };

    let write_fut = async move {
        while let Some(frame) = outbound_rx.next().await {
            write_frame(&mut writer, &frame).await?;
        }
        Ok::<(), std::io::Error>(())
    };

    let codec_fut = async move {
        let mut codec = FDomainCodec::new(fdomain);
        loop {
            select! {
                inbound = inbound_rx.next() => {
                    match inbound {
                        Some(frame) => {
                            codec.message(&frame).map_err(std::io::Error::other)?;
                        }
                        None => break,
                    }
                }
                outbound = codec.next().fuse() => {
                    match outbound {
                        Some(Ok(frame)) => {
                            if outbound_tx.unbounded_send(frame).is_err() {
                                break;
                            }
                        }
                        Some(Err(err)) => return Err(std::io::Error::other(err)),
                        None => break,
                    }
                }
            }
        }
        Ok::<(), std::io::Error>(())
    };

    futures::try_join!(read_fut, write_fut, codec_fut)?;
    Ok(())
}

/// Serves an in-process FDomain instance over a length-prefixed async byte stream.
///
/// Each message on `reader` and `writer` is framed with a 4-byte little-endian `u32` byte length
/// prefix, matching the framing expected by `ffx_target`'s FDomain stream transport.
#[cfg(target_os = "fuchsia")]
pub async fn serve_stream<R, W>(
    namespace: impl Fn() -> Result<ClientEnd<fio::DirectoryMarker>, fidl::Status> + Send + 'static,
    reader: R,
    writer: W,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_stream_inner(FDomain::new(namespace), reader, writer).await
}

/// Serves an in-process FDomain instance over a length-prefixed async byte stream using a pure
/// FDomain channel callback to serve the namespace.
///
/// Each message on `reader` and `writer` is framed with a 4-byte little-endian `u32` byte length
/// prefix, matching the framing expected by `ffx_target`'s FDomain stream transport.
#[cfg(not(target_os = "fuchsia"))]
pub async fn serve_stream<R, W>(
    namespace: impl Fn(Channel) + Send + 'static,
    reader: R,
    writer: W,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_stream_fdomain(namespace, reader, writer).await
}

/// Serves an in-process FDomain instance over a length-prefixed async byte stream using a pure
/// FDomain channel callback to serve the namespace.
pub async fn serve_stream_fdomain<R, W>(
    namespace: impl Fn(Channel) + Send + 'static,
    reader: R,
    writer: W,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (ns_tx, mut ns_rx) = futures::channel::mpsc::unbounded::<RawChannel>();
    let fdomain = FDomain::new_with_namespace_raw_channel(move |server_chan| {
        let _ = ns_tx.unbounded_send(server_chan);
    });
    let ns_fut = async move {
        // Keep each local FDomain client alive until the stream finishes.
        #[allow(clippy::collection_is_never_read)]
        let mut _clients = Vec::new();
        while let Some(raw_chan) = ns_rx.next().await {
            let (client, chan) = local_client_from_channel(raw_chan);
            _clients.push(client);
            namespace(chan);
        }
        Ok::<(), std::io::Error>(())
    };
    let stream_fut = serve_stream_inner(fdomain, reader, writer);
    futures::try_join!(stream_fut, ns_fut)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::task::Waker;

    #[derive(Default)]
    struct PipeShared {
        buf: VecDeque<u8>,
        closed: bool,
        read_waker: Option<Waker>,
    }

    struct PipeReader(Arc<Mutex<PipeShared>>);
    struct PipeWriter(Arc<Mutex<PipeShared>>);

    fn make_pipe() -> (PipeReader, PipeWriter) {
        let shared = Arc::new(Mutex::new(PipeShared::default()));
        (PipeReader(Arc::clone(&shared)), PipeWriter(shared))
    }

    impl Drop for PipeWriter {
        fn drop(&mut self) {
            let mut state = self.0.lock().unwrap();
            state.closed = true;
            if let Some(waker) = state.read_waker.take() {
                waker.wake();
            }
        }
    }

    impl AsyncRead for PipeReader {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<std::io::Result<usize>> {
            let mut state = self.0.lock().unwrap();
            if state.buf.is_empty() {
                if state.closed {
                    return Poll::Ready(Ok(0));
                }
                state.read_waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            let count = state.buf.len().min(buf.len());
            for slot in &mut buf[..count] {
                *slot = state.buf.pop_front().unwrap();
            }
            Poll::Ready(Ok(count))
        }
    }

    impl AsyncWrite for PipeWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let mut state = self.0.lock().unwrap();
            state.buf.extend(buf);
            if let Some(waker) = state.read_waker.take() {
                waker.wake();
            }
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            let mut state = self.0.lock().unwrap();
            state.closed = true;
            if let Some(waker) = state.read_waker.take() {
                waker.wake();
            }
            Poll::Ready(Ok(()))
        }
    }

    struct FramedPipeTransport {
        reader: PipeReader,
        writer: PipeWriter,
        pending_out: Vec<u8>,
        out_offset: usize,
        in_buf: Vec<u8>,
        in_offset: usize,
    }

    impl FramedPipeTransport {
        fn new(reader: PipeReader, writer: PipeWriter) -> Self {
            Self {
                reader,
                writer,
                pending_out: Vec::new(),
                out_offset: 0,
                in_buf: Vec::new(),
                in_offset: 0,
            }
        }
    }

    impl FDomainTransport for FramedPipeTransport {
        fn poll_send_message(
            mut self: Pin<&mut Self>,
            msg: &[u8],
            ctx: &mut Context<'_>,
        ) -> Poll<Result<(), Option<std::io::Error>>> {
            if self.pending_out.is_empty() {
                let len: u32 = msg.len().try_into().unwrap();
                self.pending_out.extend_from_slice(&len.to_le_bytes());
                self.pending_out.extend_from_slice(msg);
                self.out_offset = 0;
            }
            while self.out_offset < self.pending_out.len() {
                let offset = self.out_offset;
                let this = &mut *self;
                match Pin::new(&mut this.writer).poll_write(ctx, &this.pending_out[offset..]) {
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(None)),
                    Poll::Ready(Ok(n)) => this.out_offset += n,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(Some(e))),
                    Poll::Pending => return Poll::Pending,
                }
            }
            self.pending_out.clear();
            self.out_offset = 0;
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for FramedPipeTransport {
        type Item = Result<Box<[u8]>, std::io::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            loop {
                let unread = self.in_buf.len() - self.in_offset;
                if unread >= 4 {
                    let len = u32::from_le_bytes(
                        self.in_buf[self.in_offset..self.in_offset + 4].try_into().unwrap(),
                    ) as usize;
                    if unread >= 4 + len {
                        let start = self.in_offset + 4;
                        let end = start + len;
                        let frame = self.in_buf[start..end].to_vec().into_boxed_slice();
                        self.in_offset = end;
                        if self.in_offset == self.in_buf.len() {
                            self.in_buf.clear();
                            self.in_offset = 0;
                        }
                        return Poll::Ready(Some(Ok(frame)));
                    }
                }
                let mut tmp = [0u8; 4096];
                match Pin::new(&mut self.reader).poll_read(cx, &mut tmp) {
                    Poll::Ready(Ok(0)) => return Poll::Ready(None),
                    Poll::Ready(Ok(n)) => self.in_buf.extend_from_slice(&tmp[..n]),
                    Poll::Ready(Err(e)) => return Poll::Ready(Some(Err(e))),
                    Poll::Pending => return Poll::Pending,
                }
            }
        }
    }

    #[fuchsia::test]
    async fn test_local_client_empty() {
        let client = local_client_empty();
        assert!(client.namespace().await.is_err());
    }

    #[cfg(target_os = "fuchsia")]
    #[fuchsia::test]
    async fn test_local_client_native() {
        let client = local_client(|| {
            let (client_end, server_end) =
                fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
            fuchsia_async::Task::spawn(async move {
                let mut stream = server_end.into_stream();
                while let Some(Ok(_)) = stream.next().await {}
            })
            .detach();
            Ok(client_end)
        });

        let ns = client.namespace().await.unwrap();
        assert!(!ns.is_invalid());
    }

    #[fuchsia::test]
    async fn test_local_client_fdomain() {
        let (send_tx, mut send_rx) = futures::channel::mpsc::unbounded::<Vec<u8>>();
        let client = local_client_fdomain(move |channel| {
            let send_tx = send_tx.clone();
            fuchsia_async::Task::spawn(async move {
                let (mut stream, writer) = channel.stream().unwrap();
                while let Some(Ok(msg)) = stream.next().await {
                    let _ = send_tx.unbounded_send(msg.bytes.clone());
                    let _ = writer.write(b"pong", vec![]);
                }
            })
            .detach();
        });

        let ns = client.namespace().await.unwrap();
        ns.write(b"ping", vec![]).unwrap();
        assert_eq!(send_rx.next().await.unwrap(), b"ping");
        let (mut stream, _) = ns.stream().unwrap();
        let reply = stream.next().await.unwrap().unwrap();
        assert_eq!(&reply.bytes, b"pong");
    }

    #[fuchsia::test]
    async fn test_local_client_fdomain_sync_callback() {
        let client = local_client_fdomain(|channel| {
            channel.write(b"hello", vec![]).unwrap();
        });

        let ns = client.namespace().await.unwrap();
        let (mut stream, _) = ns.stream().unwrap();
        let reply = stream.next().await.unwrap().unwrap();
        assert_eq!(&reply.bytes, b"hello");
    }
    #[fuchsia::test]
    async fn test_serve_stream() {
        let scope = fuchsia_async::Scope::new();
        let (c2s_reader, c2s_writer) = make_pipe();
        let (s2c_reader, s2c_writer) = make_pipe();

        let ns_scope = scope.to_handle();
        let server_fut = serve_stream_fdomain(
            move |channel| {
                ns_scope.spawn(async move {
                    if let Ok((mut stream, writer)) = channel.stream() {
                        while let Some(Ok(msg)) = stream.next().await {
                            let _ = writer.write(&msg.bytes, vec![]);
                        }
                    }
                });
            },
            c2s_reader,
            s2c_writer,
        );

        let (client, client_fut) = Client::new(FramedPipeTransport::new(s2c_reader, c2s_writer));
        scope.spawn(client_fut);

        let (server_res, ()) = futures::future::join(server_fut, async move {
            let ns = client.namespace().await.unwrap();
            assert!(!ns.is_invalid());
            ns.write(b"ping", vec![]).unwrap();
            let (mut stream, _) = ns.stream().unwrap();
            let reply = stream.next().await.unwrap().unwrap();
            assert_eq!(&reply.bytes, b"ping");
            drop(stream);
            drop(client);
        })
        .await;
        server_res.unwrap();
        scope.join().await;
    }

    #[cfg(target_os = "fuchsia")]
    #[fuchsia::test]
    async fn test_serve_stream_native() {
        let scope = fuchsia_async::Scope::new();
        let (c2s_reader, c2s_writer) = make_pipe();
        let (s2c_reader, s2c_writer) = make_pipe();

        let ns_scope = scope.to_handle();
        let server_fut = serve_stream(
            move || {
                let (client_end, server_end) =
                    fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
                ns_scope.spawn(async move {
                    let mut stream = server_end.into_stream();
                    while let Some(Ok(_)) = stream.next().await {}
                });
                Ok(client_end)
            },
            c2s_reader,
            s2c_writer,
        );

        let (client, client_fut) = Client::new(FramedPipeTransport::new(s2c_reader, c2s_writer));
        scope.spawn(client_fut);

        let (server_res, ()) = futures::future::join(server_fut, async move {
            let ns = client.namespace().await.unwrap();
            assert!(!ns.is_invalid());
            drop(ns);
            drop(client);
        })
        .await;
        server_res.unwrap();
        scope.join().await;
    }

    #[fuchsia::test]
    async fn test_local_client_from_channel() {
        let (raw_a, raw_b) = RawChannel::create();
        let (_client_a, chan_a) = local_client_from_channel(raw_a);
        let (_client_b, chan_b) = local_client_from_channel(raw_b);

        chan_a.write(b"hello", vec![]).unwrap();
        let msg = chan_b.recv_msg().await.unwrap();
        assert_eq!(&msg.bytes, b"hello");

        chan_b.write(b"world", vec![]).unwrap();
        let reply = chan_a.recv_msg().await.unwrap();
        assert_eq!(&reply.bytes, b"world");
    }
}
