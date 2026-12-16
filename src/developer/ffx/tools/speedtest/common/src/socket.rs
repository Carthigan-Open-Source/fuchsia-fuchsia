// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::num::{NonZeroU32, TryFromIntError};
use std::time::{Duration, Instant};

use flex_fuchsia_developer_ffx_speedtest as fspeedtest;
use futures::AsyncReadExt;
#[cfg(not(feature = "fdomain"))]
use futures::AsyncWriteExt;
#[cfg(feature = "fdomain")]
use futures::StreamExt;
use schemars::JsonSchema;
use serde::Serialize;
use thiserror::Error;

/// Matches FDomain container's `ASYNC_READ_BUFSIZE` so the alignment read in
/// streaming mode drains an entire first wire frame rather than leaving
/// already-received bytes queued in host memory for the steady-state loop.
const FDOMAIN_STREAMING_READ_BUFSIZE: usize = 256 * 1024;

pub struct Transfer {
    pub socket: flex_client::Socket,
    pub params: TransferParams,
}

#[derive(Debug, Clone)]
pub struct TransferParams {
    pub data_len: NonZeroU32,
    pub buffer_len: NonZeroU32,
    #[cfg(feature = "fdomain")]
    pub fdomain_params: FDomainTransferParams,
}

#[cfg(feature = "fdomain")]
#[derive(Debug, Clone)]
pub struct FDomainTransferParams {
    pub streaming_read: bool,
    pub writes_in_flight: NonZeroU32,
}

impl TryFrom<fspeedtest::TransferParams> for TransferParams {
    type Error = TryFromIntError;
    fn try_from(value: fspeedtest::TransferParams) -> Result<Self, Self::Error> {
        let fspeedtest::TransferParams { len_bytes, buffer_bytes, __source_breaking } = value;
        Ok(Self {
            data_len: len_bytes.unwrap_or(fspeedtest::DEFAULT_TRANSFER_SIZE).try_into()?,
            buffer_len: buffer_bytes.unwrap_or(fspeedtest::DEFAULT_BUFFER_SIZE).try_into()?,
            #[cfg(feature = "fdomain")]
            fdomain_params: FDomainTransferParams {
                streaming_read: false,
                writes_in_flight: NonZeroU32::new(1).unwrap(),
            },
        })
    }
}

impl TryFrom<TransferParams> for fspeedtest::TransferParams {
    type Error = TryFromIntError;
    fn try_from(value: TransferParams) -> Result<Self, Self::Error> {
        let TransferParams { data_len, buffer_len, .. } = value;
        Ok(Self {
            len_bytes: Some(data_len.try_into()?),
            buffer_bytes: Some(buffer_len.try_into()?),
            __source_breaking: fidl::marker::SourceBreaking,
        })
    }
}

#[derive(Debug)]
pub struct Report {
    pub duration: Duration,
}

/// Initial alignment chunk received before steady-state RX timing starts.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Serialize, JsonSchema)]
pub struct FirstChunkReport {
    /// Number of bytes received in the initial alignment chunk.
    pub bytes: NonZeroU32,
    /// Elapsed time from starting the receive until the alignment chunk
    /// arrived, including any cold-start round-trip latency.
    pub duration: Duration,
}

#[derive(Debug)]
pub struct ReceiveReport {
    /// Bytes timed for steady-state throughput (the remainder after the
    /// initial alignment chunk, or the full transfer when it arrived in a
    /// single read).
    pub transfer_len: NonZeroU32,
    /// Duration over `transfer_len` bytes.
    pub duration: Duration,
    /// Initial alignment chunk excluded from steady-state timing when the
    /// transfer spanned multiple reads.
    pub first_chunk: Option<FirstChunkReport>,
}

impl ReceiveReport {
    pub fn total_report(&self) -> Report {
        Report {
            duration: self.duration + self.first_chunk.map_or(Duration::ZERO, |fc| fc.duration),
        }
    }
}

impl From<Report> for fspeedtest::TransferReport {
    fn from(value: Report) -> Self {
        let Report { duration } = value;
        Self {
            duration_nsec: Some(duration.as_nanos().try_into().unwrap_or(u64::MAX)),
            __source_breaking: fidl::marker::SourceBreaking,
        }
    }
}

#[derive(Error, Debug)]
#[error("missing mandatory field")]
pub struct MissingFieldError;

impl TryFrom<fspeedtest::TransferReport> for Report {
    type Error = MissingFieldError;

    fn try_from(value: fspeedtest::TransferReport) -> Result<Self, Self::Error> {
        let fspeedtest::TransferReport { duration_nsec, __source_breaking } = value;
        Ok(Self { duration: Duration::from_nanos(duration_nsec.ok_or(MissingFieldError)?) })
    }
}

#[derive(Error, Debug)]
pub enum TransferError {
    #[error(transparent)]
    IntConversion(#[from] TryFromIntError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    FDomain(#[from] fdomain_client::Error),
    #[error("remote hung up before terminating transfer")]
    Hangup,
}

enum ReadSocket {
    Normal(flex_client::AsyncSocket),
    #[cfg(feature = "fdomain")]
    Stream(flex_client::SocketReadStream),
}

impl ReadSocket {
    fn from_socket(socket: flex_client::AsyncSocket, stream: bool) -> Result<Self, TransferError> {
        #[cfg(feature = "fdomain")]
        if stream {
            let (socket, _) = socket.stream()?;
            return Ok(ReadSocket::Stream(socket));
        }

        debug_assert!(!stream);
        Ok(ReadSocket::Normal(socket))
    }

    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, TransferError> {
        let bytes = match self {
            ReadSocket::Normal(s) => s.read(buf).await?,
            #[cfg(feature = "fdomain")]
            ReadSocket::Stream(s) => s.read(buf).await?,
        };
        Ok(bytes)
    }
}

impl Transfer {
    #[cfg(not(feature = "fdomain"))]
    pub async fn send(self) -> Result<Report, TransferError> {
        let Self { socket, params: TransferParams { data_len, buffer_len } } = self;
        let mut socket = flex_client::socket_to_async(socket);
        let buffer_len = usize::try_from(buffer_len.get())?;
        let mut data_len = usize::try_from(data_len.get())?;
        let buffer = vec![0xAA; buffer_len];
        let start = Instant::now();
        while data_len != 0 {
            let send = buffer_len.min(data_len);
            let written = socket.write(&buffer[..send]).await?;
            data_len -= written;
        }
        let end = Instant::now();
        Ok(Report { duration: end - start })
    }

    #[cfg(feature = "fdomain")]
    pub async fn send(self) -> Result<Report, TransferError> {
        let Self {
            socket,
            params:
                TransferParams {
                    data_len,
                    buffer_len,
                    fdomain_params: FDomainTransferParams { writes_in_flight, .. },
                },
        } = self;
        let buffer_len = usize::try_from(buffer_len.get())?;
        let mut data_len = usize::try_from(data_len.get())?;
        let buffer = vec![0xAA; buffer_len];
        let start = Instant::now();

        let mut stream = futures::stream::iter(std::iter::from_fn(|| {
            if data_len == 0 {
                return None;
            }

            let send = buffer_len.min(data_len);
            data_len -= send;
            Some(socket.fdomain_write_all(&buffer[..send]))
        }))
        .buffered(writes_in_flight.get() as usize);

        while let Some(res) = stream.next().await {
            let _: () = res?;
        }

        let end = Instant::now();
        Ok(Report { duration: end - start })
    }

    pub async fn receive(self) -> Result<ReceiveReport, TransferError> {
        let Self {
            socket,
            params:
                TransferParams {
                    data_len,
                    buffer_len,
                    #[cfg(feature = "fdomain")]
                        fdomain_params: FDomainTransferParams { streaming_read, .. },
                },
        } = self;
        #[cfg(not(feature = "fdomain"))]
        let streaming_read = false;
        let mut socket =
            ReadSocket::from_socket(flex_client::socket_to_async(socket), streaming_read)?;
        let buffer_len = usize::try_from(buffer_len.get())?;
        let mut remaining = usize::try_from(data_len.get())?;
        let first_read_max = if streaming_read {
            buffer_len.max(FDOMAIN_STREAMING_READ_BUFSIZE)
        } else {
            buffer_len
        }
        .min(remaining);
        let mut buffer = vec![0x00; first_read_max];
        let start = Instant::now();

        // Treat the first non-empty read as an alignment chunk so steady-state
        // receive timing starts once data is actually arriving on the wire,
        // avoiding cold-start RTT bias when the receiver begins before the
        // remote sender has received its start RPC.
        let Some(first_bytes) = NonZeroU32::new(u32::try_from(socket.read(&mut buffer).await?)?)
        else {
            return Err(TransferError::Hangup);
        };
        let first_chunk_end = Instant::now();
        remaining -= usize::try_from(first_bytes.get())?;

        let Some(measured_len) = NonZeroU32::new(u32::try_from(remaining)?) else {
            return Ok(ReceiveReport {
                transfer_len: data_len,
                duration: first_chunk_end.saturating_duration_since(start),
                first_chunk: None,
            });
        };

        while remaining != 0 {
            let recv = buffer_len.min(remaining);
            let recv = socket.read(&mut buffer[..recv]).await?;
            if recv == 0 {
                return Err(TransferError::Hangup);
            }
            remaining -= recv;
        }
        let end = Instant::now();
        let steady_duration = end.saturating_duration_since(first_chunk_end);
        // If the remainder drained synchronously from local buffers within a
        // single clock tick, steady-state throughput would divide by zero; fall
        // back to full-transfer timing instead.
        if steady_duration.is_zero() {
            return Ok(ReceiveReport {
                transfer_len: data_len,
                duration: end.saturating_duration_since(start),
                first_chunk: None,
            });
        }
        Ok(ReceiveReport {
            transfer_len: measured_len,
            duration: steady_duration,
            first_chunk: Some(FirstChunkReport {
                bytes: first_bytes,
                duration: first_chunk_end.saturating_duration_since(start),
            }),
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use assert_matches::assert_matches;
    use fuchsia_async as fasync;
    use test_case::test_case;

    fn test_params(
        data_len: u32,
        buffer_len: u32,
        #[cfg_attr(not(feature = "fdomain"), expect(unused))] streaming_read: bool,
    ) -> TransferParams {
        TransferParams {
            data_len: NonZeroU32::new(data_len).unwrap(),
            buffer_len: NonZeroU32::new(buffer_len).unwrap(),
            #[cfg(feature = "fdomain")]
            fdomain_params: FDomainTransferParams {
                streaming_read,
                writes_in_flight: NonZeroU32::new(1).unwrap(),
            },
        }
    }

    fn create_socket_pair() -> (impl Sized, flex_client::Socket, flex_client::Socket) {
        #[cfg(feature = "fdomain")]
        let client = fdomain_local::local_client_empty();
        #[cfg(not(feature = "fdomain"))]
        let client = fidl::endpoints::ZirconClient;
        let (a, b) = client.create_stream_socket();
        (client, a, b)
    }

    async fn write_chunk(socket: &mut flex_client::AsyncSocket, data: &[u8]) {
        #[cfg(feature = "fdomain")]
        socket.fdomain_write_all(data).await.expect("fdomain write failed");
        #[cfg(not(feature = "fdomain"))]
        socket.write_all(data).await.expect("socket write failed");
    }

    #[fuchsia::test]
    async fn receive_hangup() {
        let (_client, socket, _) = create_socket_pair();
        let result = Transfer { socket, params: test_params(10, 100, false) }.receive().await;

        assert_matches!(result, Err(TransferError::Hangup));
    }

    #[fuchsia::test]
    async fn receive_hangup_after_first_chunk() {
        let (_client, rx, tx) = create_socket_pair();
        let writer = async move {
            let mut tx = flex_client::socket_to_async(tx);
            write_chunk(&mut tx, &[0xAA; 50]).await;
            drop(tx);
        };
        let reader = Transfer { socket: rx, params: test_params(100, 50, false) }.receive();
        let ((), result) = futures::future::join(writer, reader).await;

        assert_matches!(result, Err(TransferError::Hangup));
    }

    #[fuchsia::test]
    async fn receive_single_chunk_fallback() {
        let (_client, rx, tx) = create_socket_pair();
        let writer = async move {
            let mut tx = flex_client::socket_to_async(tx);
            write_chunk(&mut tx, &[0xAA; 100]).await;
        };
        let reader = Transfer { socket: rx, params: test_params(100, 100, false) }.receive();
        let ((), result) = futures::future::join(writer, reader).await;
        let report = result.expect("receive should succeed");

        assert_eq!(report.first_chunk, None);
        assert_eq!(report.transfer_len.get(), 100);
        assert_eq!(report.duration, report.total_report().duration);
    }

    // In streaming mode, first_len (FDOMAIN_STREAMING_READ_BUFSIZE) is larger
    // than buffer_len (100) and strictly less than total data_len, so the two
    // writes cannot coalesce into a single read even under scheduling delays,
    // while still verifying the alignment read drains more than buffer_len.
    #[test_case(100, 200, 100, false; "normal")]
    #[cfg_attr(
        feature = "fdomain",
        test_case(FDOMAIN_STREAMING_READ_BUFSIZE as u32, 100, 100, true; "streaming")
    )]
    #[fuchsia::test]
    async fn receive_excludes_first_chunk_delay(
        first_len: u32,
        second_len: u32,
        buffer_len: u32,
        streaming_read: bool,
    ) {
        let data_len = first_len + second_len;
        let cold_start = Duration::from_millis(100);
        let steady_delay = Duration::from_millis(20);
        let (_client, rx, tx) = create_socket_pair();
        let writer = async move {
            let mut tx = flex_client::socket_to_async(tx);
            fasync::Timer::new(cold_start).await;
            write_chunk(&mut tx, &vec![0xAA; first_len as usize]).await;
            fasync::Timer::new(steady_delay).await;
            write_chunk(&mut tx, &vec![0xBB; second_len as usize]).await;
        };
        let before = Instant::now();
        let reader =
            Transfer { socket: rx, params: test_params(data_len, buffer_len, streaming_read) }
                .receive();
        // Poll `reader` before `writer` so `receive()` records its start time
        // strictly before `writer` starts the `cold_start` timer.
        let (result, ()) = futures::future::join(reader, writer).await;
        let elapsed = before.elapsed();
        let report = result.expect("receive should succeed");

        let first_chunk = report.first_chunk.expect("multi-chunk receive should set first_chunk");
        assert_eq!(first_chunk.bytes.get() + report.transfer_len.get(), data_len);
        if streaming_read {
            assert!(first_chunk.bytes.get() > buffer_len);
        } else {
            assert_eq!(first_chunk.bytes.get(), first_len);
            assert_eq!(report.transfer_len.get(), second_len);
        }
        assert!(first_chunk.duration >= cold_start);
        assert!(report.duration > Duration::ZERO);
        assert!(elapsed.saturating_sub(report.duration) >= cold_start);
    }
}
