// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::LogSink;
use crate::metadata::{
    ANDROID_SPARSE_HEADER_MIN_BYTES, ArtifactSpec, MetadataError, encode_lower_hex,
};
use sha2::{Digest, Sha256};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::thread;
use std::time::Duration;
use thiserror::Error;

pub const DEFAULT_METADATA_ADDR: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(169, 254, 169, 254), 80));
pub const METADATA_ATTRIBUTE_PATH: &str = "/computeMetadata/v1/instance/attributes/fuchsia-boot";
pub const METADATA_HOST_HEADER: &str = "metadata.google.internal";

pub const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_HEADER_COUNT: usize = 64;
pub const MAX_METADATA_BODY_BYTES: u64 = 64 * 1024;
pub const STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 10,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(2),
            connect_timeout: Duration::from_secs(3),
            io_timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Error)]
pub enum HttpError {
    #[error("HTTP transport I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("malformed HTTP response: {0}")]
    MalformedResponse(String),

    #[error("HTTP request failed with status {status}")]
    HttpStatus { status: u16, retryable: bool },

    #[error("metadata response missing or invalid Metadata-Flavor header")]
    InvalidMetadataFlavor,

    #[error("HTTP response exceeded maximum allowed size of {limit} bytes")]
    BodyTooLarge { limit: u64 },

    #[error("truncated HTTP response body (received {received} of {expected} bytes)")]
    TruncatedBody { received: u64, expected: u64 },

    #[error("artifact size mismatch for {target}: expected {expected} bytes, got {actual}")]
    SizeMismatch { target: String, expected: u64, actual: u64 },

    #[error("SHA-256 mismatch for {target}: expected {expected}, got {actual}")]
    Sha256Mismatch { target: String, expected: String, actual: String },

    #[error("storage sink error: {0}")]
    Storage(String),

    #[error("invalid metadata encoding: {0}")]
    InvalidUtf8(#[from] std::string::FromUtf8Error),

    #[error(transparent)]
    Metadata(#[from] MetadataError),
}

impl HttpError {
    pub fn is_retryable(&self) -> bool {
        match self {
            HttpError::Io(err) => {
                // Retry transient connect/socket errors cleanly; Interrupted is handled per-read.
                !matches!(err.kind(), io::ErrorKind::InvalidInput)
            }
            HttpError::HttpStatus { retryable, .. } => *retryable,
            HttpError::TruncatedBody { .. } => true,
            _ => false,
        }
    }
}

pub trait StreamConnector: Send + Sync {
    type Stream: Read + Write + Send;

    fn connect(
        &self,
        addr: SocketAddr,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> io::Result<Self::Stream>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TcpConnector;

impl StreamConnector for TcpConnector {
    type Stream = TcpStream;

    fn connect(
        &self,
        addr: SocketAddr,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> io::Result<Self::Stream> {
        let stream = TcpStream::connect_timeout(&addr, connect_timeout)?;
        stream.set_read_timeout(Some(io_timeout))?;
        stream.set_write_timeout(Some(io_timeout))?;
        Ok(stream)
    }
}

pub trait ArtifactStorage: Send + Sync {
    type Buffer: Send;
    type Writer: ArtifactWriter<Output = Self::Buffer>;

    fn allocate(&self, expected_size: u64) -> Result<Self::Writer, HttpError>;
}

pub trait ArtifactWriter: Send {
    type Output: Send;

    fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), HttpError>;
    fn finish(self) -> Result<Self::Output, HttpError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct VecStorage;

pub struct VecWriter {
    buf: Vec<u8>,
}

impl ArtifactStorage for VecStorage {
    type Buffer = Vec<u8>;
    type Writer = VecWriter;

    fn allocate(&self, expected_size: u64) -> Result<Self::Writer, HttpError> {
        let cap = usize::try_from(expected_size).map_err(|_| {
            HttpError::Storage(format!("artifact size {expected_size} exceeds address space"))
        })?;
        Ok(VecWriter { buf: Vec::with_capacity(cap) })
    }
}

impl ArtifactWriter for VecWriter {
    type Output = Vec<u8>;

    fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), HttpError> {
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(self) -> Result<Self::Output, HttpError> {
        Ok(self.buf)
    }
}

#[derive(Debug)]
pub struct DownloadedArtifact<B> {
    pub buffer: B,
    pub size: u64,
    pub sha256: [u8; 32],
    pub header_prefix: [u8; ANDROID_SPARSE_HEADER_MIN_BYTES],
    pub header_prefix_len: usize,
}

#[derive(Debug)]
struct ParsedHeaders {
    status: u16,
    content_length: Option<u64>,
    chunked: bool,
    metadata_flavor: Option<String>,
}

fn read_http_headers<R: Read>(reader: &mut R) -> Result<(ParsedHeaders, Vec<u8>), HttpError> {
    let mut raw = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let header_end;

    loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
        if raw.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(HttpError::MalformedResponse(format!(
                "response headers exceeded {MAX_HTTP_HEADER_BYTES} bytes"
            )));
        }
        let n = loop {
            match reader.read(&mut chunk) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(HttpError::Io(e)),
            }
        };
        if n == 0 {
            return Err(HttpError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF while reading HTTP response headers",
            )));
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            if pos > MAX_HTTP_HEADER_BYTES {
                return Err(HttpError::MalformedResponse(format!(
                    "response headers exceeded {MAX_HTTP_HEADER_BYTES} bytes"
                )));
            }
            header_end = pos;
            break;
        }
        if raw.len() > MAX_HTTP_HEADER_BYTES {
            return Err(HttpError::MalformedResponse(format!(
                "response headers exceeded {MAX_HTTP_HEADER_BYTES} bytes"
            )));
        }
    }

    let header_bytes = &raw[..header_end];
    let leftover = raw[header_end + 4..].to_vec();

    let header_text = std::str::from_utf8(header_bytes).map_err(|_| {
        HttpError::MalformedResponse("HTTP headers contain non-UTF-8 bytes".to_owned())
    })?;

    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| HttpError::MalformedResponse("empty HTTP status line".to_owned()))?;

    let status = parse_status_line(status_line)?;

    let mut content_length: Option<u64> = None;
    let mut chunked = false;
    let mut metadata_flavor: Option<String> = None;
    let mut header_count = 0usize;

    for line in lines {
        header_count += 1;
        if header_count > MAX_HEADER_COUNT {
            return Err(HttpError::MalformedResponse(format!(
                "too many response headers (> {MAX_HEADER_COUNT})"
            )));
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(HttpError::MalformedResponse(
                "obsolete folded HTTP header rejected".to_owned(),
            ));
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(HttpError::MalformedResponse("HTTP header missing colon".to_owned()));
        };
        let name = name.trim();
        if name.is_empty() {
            return Err(HttpError::MalformedResponse("empty HTTP header name".to_owned()));
        }
        let val = val.trim();

        if name.eq_ignore_ascii_case("content-length") {
            let parsed: u64 = val.parse().map_err(|_| {
                HttpError::MalformedResponse("invalid Content-Length header".to_owned())
            })?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err(HttpError::MalformedResponse(
                        "conflicting Content-Length headers".to_owned(),
                    ));
                }
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if val.eq_ignore_ascii_case("chunked") {
                chunked = true;
            } else {
                return Err(HttpError::MalformedResponse(format!(
                    "unsupported Transfer-Encoding value: {val}"
                )));
            }
        } else if name.eq_ignore_ascii_case("metadata-flavor") {
            metadata_flavor = Some(val.to_owned());
        }
    }

    if chunked && content_length.is_some() {
        return Err(HttpError::MalformedResponse(
            "response contains both Transfer-Encoding: chunked and Content-Length".to_owned(),
        ));
    }

    Ok((ParsedHeaders { status, content_length, chunked, metadata_flavor }, leftover))
}

fn parse_status_line(line: &str) -> Result<u16, HttpError> {
    let rest = line
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| line.strip_prefix("HTTP/1.0 "))
        .ok_or_else(|| {
            HttpError::MalformedResponse("response status line does not start with HTTP/1.x".into())
        })?;
    if rest.len() < 3 || !rest.as_bytes()[..3].iter().all(|b| b.is_ascii_digit()) {
        return Err(HttpError::MalformedResponse("invalid HTTP status code".to_owned()));
    }
    if rest.len() > 3 && rest.as_bytes()[3] != b' ' {
        return Err(HttpError::MalformedResponse("malformed HTTP status line".to_owned()));
    }
    let code: u16 = rest[..3]
        .parse()
        .map_err(|_| HttpError::MalformedResponse("unparseable HTTP status code".to_owned()))?;
    Ok(code)
}

fn read_crlf_line<R: BufRead>(reader: &mut R, max_len: usize) -> Result<String, HttpError> {
    let mut buf = Vec::with_capacity(64);
    loop {
        let available = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(HttpError::Io(e)),
        };
        if available.is_empty() {
            return Err(HttpError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF in chunked HTTP stream",
            )));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + pos + 1 > max_len {
                return Err(HttpError::MalformedResponse(
                    "HTTP chunk line exceeded length limit".to_owned(),
                ));
            }
            buf.extend_from_slice(&available[..=pos]);
            reader.consume(pos + 1);
            break;
        }
        let len = available.len();
        if buf.len() + len > max_len {
            return Err(HttpError::MalformedResponse(
                "HTTP chunk line exceeded length limit".to_owned(),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }

    if !buf.ends_with(b"\r\n") {
        return Err(HttpError::MalformedResponse(
            "HTTP chunk line missing CRLF terminator".to_owned(),
        ));
    }
    buf.truncate(buf.len() - 2);
    String::from_utf8(buf)
        .map_err(|_| HttpError::MalformedResponse("non-UTF-8 HTTP chunk line".to_owned()))
}

struct ChainedStream<R> {
    prefix: Vec<u8>,
    offset: usize,
    inner: R,
}

impl<R: Read> ChainedStream<R> {
    fn new(prefix: Vec<u8>, inner: R) -> Self {
        Self { prefix, offset: 0, inner }
    }
}

impl<R: Read> Read for ChainedStream<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.offset < self.prefix.len() {
            let avail = &self.prefix[self.offset..];
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            self.offset += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

fn stream_chunked<R: Read, F>(
    reader: R,
    max_bytes: u64,
    target_for_err: &str,
    mut on_chunk: F,
) -> Result<u64, HttpError>
where
    F: FnMut(&[u8]) -> Result<(), HttpError>,
{
    let mut br = BufReader::new(reader);
    let mut total: u64 = 0;
    let mut scratch = vec![0u8; STREAM_CHUNK_BYTES];

    loop {
        let size_line = read_crlf_line(&mut br, 256)?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(HttpError::MalformedResponse("invalid HTTP chunk size".to_owned()));
        }
        let chunk_len = u64::from_str_radix(size_hex, 16)
            .map_err(|_| HttpError::MalformedResponse("HTTP chunk size overflow".to_owned()))?;
        if chunk_len == 0 {
            // Drain trailer headers up to empty CRLF line.
            for _ in 0..=MAX_HEADER_COUNT {
                let trailer = read_crlf_line(&mut br, MAX_HTTP_HEADER_BYTES)?;
                if trailer.is_empty() {
                    return Ok(total);
                }
            }
            return Err(HttpError::MalformedResponse("too many HTTP chunked trailers".to_owned()));
        }

        let new_total =
            total.checked_add(chunk_len).ok_or(HttpError::BodyTooLarge { limit: max_bytes })?;
        if new_total > max_bytes {
            return Err(HttpError::SizeMismatch {
                target: target_for_err.to_owned(),
                expected: max_bytes,
                actual: new_total,
            });
        }

        let mut remaining = chunk_len;
        while remaining > 0 {
            let want = (remaining as usize).min(scratch.len());
            let n = loop {
                match br.read(&mut scratch[..want]) {
                    Ok(n) => break n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(HttpError::Io(e)),
                }
            };
            if n == 0 {
                return Err(HttpError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF mid-chunk in chunked HTTP response",
                )));
            }
            on_chunk(&scratch[..n])?;
            total += n as u64;
            remaining -= n as u64;
        }

        let crlf = read_crlf_line(&mut br, 8)?;
        if !crlf.is_empty() {
            return Err(HttpError::MalformedResponse(
                "missing CRLF after HTTP chunk payload".to_owned(),
            ));
        }
    }
}

fn stream_exact_length<R: Read, F>(
    mut reader: R,
    expected_len: u64,
    mut on_chunk: F,
) -> Result<u64, HttpError>
where
    F: FnMut(&[u8]) -> Result<(), HttpError>,
{
    let mut total: u64 = 0;
    let mut scratch = vec![0u8; STREAM_CHUNK_BYTES];
    while total < expected_len {
        let want = ((expected_len - total) as usize).min(scratch.len());
        let n = loop {
            match reader.read(&mut scratch[..want]) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(HttpError::Io(e)),
            }
        };
        if n == 0 {
            return Err(HttpError::TruncatedBody { received: total, expected: expected_len });
        }
        on_chunk(&scratch[..n])?;
        total += n as u64;
    }
    Ok(total)
}

fn stream_until_eof<R: Read, F>(
    mut reader: R,
    max_len: u64,
    target_for_err: &str,
    mut on_chunk: F,
) -> Result<u64, HttpError>
where
    F: FnMut(&[u8]) -> Result<(), HttpError>,
{
    let mut total: u64 = 0;
    let mut scratch = vec![0u8; STREAM_CHUNK_BYTES];
    loop {
        let n = loop {
            match reader.read(&mut scratch) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(HttpError::Io(e)),
            }
        };
        if n == 0 {
            return Ok(total);
        }
        let next = total.saturating_add(n as u64);
        if next > max_len {
            return Err(HttpError::SizeMismatch {
                target: target_for_err.to_owned(),
                expected: max_len,
                actual: next,
            });
        }
        on_chunk(&scratch[..n])?;
        total = next;
    }
}

fn backoff_for_attempt(policy: &RetryPolicy, attempt_index: u32) -> Duration {
    let shift = attempt_index.min(16);
    let mult = 1u32 << shift;
    policy.initial_backoff.saturating_mul(mult).min(policy.max_backoff)
}

fn is_retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || (500..=599).contains(&status)
}

pub fn fetch_metadata_json<C: StreamConnector>(
    connector: &C,
    metadata_addr: SocketAddr,
    retry: &RetryPolicy,
    log: &dyn LogSink,
) -> Result<String, HttpError> {
    let attempts = retry.max_attempts.max(1);
    for attempt in 0..attempts {
        match fetch_metadata_once(connector, metadata_addr, retry) {
            Ok(body) => return Ok(body),
            Err(err) => {
                let last_attempt = attempt + 1 >= attempts;
                if !err.is_retryable() || last_attempt {
                    return Err(err);
                }
                let delay = backoff_for_attempt(retry, attempt);
                log.info(&format!(
                    "[gce-netboot] metadata fetch attempt {}/{} failed ({}); retrying in {}ms",
                    attempt + 1,
                    attempts,
                    err,
                    delay.as_millis()
                ));
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
            }
        }
    }
    unreachable!("loop always returns on last attempt")
}

fn fetch_metadata_once<C: StreamConnector>(
    connector: &C,
    metadata_addr: SocketAddr,
    retry: &RetryPolicy,
) -> Result<String, HttpError> {
    let mut stream = connector.connect(metadata_addr, retry.connect_timeout, retry.io_timeout)?;
    let req = format!(
        "GET {METADATA_ATTRIBUTE_PATH} HTTP/1.1\r\n\
         Host: {METADATA_HOST_HEADER}\r\n\
         Metadata-Flavor: Google\r\n\
         Connection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let (headers, leftover) = read_http_headers(&mut stream)?;
    if headers.status != 200 {
        return Err(HttpError::HttpStatus {
            status: headers.status,
            retryable: is_retryable_status(headers.status),
        });
    }

    match headers.metadata_flavor.as_deref() {
        Some(val) if val.eq_ignore_ascii_case("google") => {}
        _ => return Err(HttpError::InvalidMetadataFlavor),
    }

    if let Some(len) = headers.content_length {
        if len > MAX_METADATA_BODY_BYTES {
            return Err(HttpError::BodyTooLarge { limit: MAX_METADATA_BODY_BYTES });
        }
    }

    let mut body = Vec::new();
    let chained = ChainedStream::new(leftover, stream);
    if headers.chunked {
        stream_chunked(chained, MAX_METADATA_BODY_BYTES, "metadata", |chunk| {
            body.extend_from_slice(chunk);
            Ok(())
        })
        .map_err(|e| map_metadata_limit_err(e))?;
    } else if let Some(len) = headers.content_length {
        stream_exact_length(chained, len, |chunk| {
            body.extend_from_slice(chunk);
            Ok(())
        })?;
    } else {
        stream_until_eof(chained, MAX_METADATA_BODY_BYTES, "metadata", |chunk| {
            body.extend_from_slice(chunk);
            Ok(())
        })
        .map_err(|e| map_metadata_limit_err(e))?;
    }

    Ok(String::from_utf8(body)?)
}

fn map_metadata_limit_err(err: HttpError) -> HttpError {
    match err {
        HttpError::SizeMismatch { .. } => {
            HttpError::BodyTooLarge { limit: MAX_METADATA_BODY_BYTES }
        }
        other => other,
    }
}

pub fn download_verified_artifact<C: StreamConnector, S: ArtifactStorage>(
    connector: &C,
    storage: &S,
    spec: &ArtifactSpec,
    kind: &'static str,
    retry: &RetryPolicy,
    log: &dyn LogSink,
) -> Result<DownloadedArtifact<S::Buffer>, HttpError> {
    let attempts = retry.max_attempts.max(1);
    for attempt in 0..attempts {
        match download_artifact_once(connector, storage, spec, retry) {
            Ok(artifact) => return Ok(artifact),
            Err(err) => {
                let last_attempt = attempt + 1 >= attempts;
                if !err.is_retryable() || last_attempt {
                    return Err(err);
                }
                let delay = backoff_for_attempt(retry, attempt);
                log.info(&format!(
                    "[gce-netboot] {kind} download from {} attempt {}/{} failed ({}); retrying in {}ms",
                    spec.url,
                    attempt + 1,
                    attempts,
                    err,
                    delay.as_millis()
                ));
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
            }
        }
    }
    unreachable!("loop always returns on last attempt")
}

fn download_artifact_once<C: StreamConnector, S: ArtifactStorage>(
    connector: &C,
    storage: &S,
    spec: &ArtifactSpec,
    retry: &RetryPolicy,
) -> Result<DownloadedArtifact<S::Buffer>, HttpError> {
    let mut stream = connector.connect(
        SocketAddr::V4(spec.url.addr),
        retry.connect_timeout,
        retry.io_timeout,
    )?;

    let req = format!(
        "GET {} HTTP/1.1\r\n\
         Host: {}\r\n\
         Connection: close\r\n\r\n",
        spec.url.request_target, spec.url.host_header
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let (headers, leftover) = read_http_headers(&mut stream)?;
    if headers.status != 200 {
        return Err(HttpError::HttpStatus {
            status: headers.status,
            retryable: is_retryable_status(headers.status),
        });
    }

    if let Some(len) = headers.content_length {
        if len != spec.size {
            return Err(HttpError::SizeMismatch {
                target: spec.url.redacted.clone(),
                expected: spec.size,
                actual: len,
            });
        }
    }

    let mut writer = storage.allocate(spec.size)?;
    let mut hasher = Sha256::new();
    let mut header_prefix = [0u8; ANDROID_SPARSE_HEADER_MIN_BYTES];
    let mut header_prefix_len = 0usize;

    let mut consume = |chunk: &[u8]| -> Result<(), HttpError> {
        if header_prefix_len < ANDROID_SPARSE_HEADER_MIN_BYTES {
            let need = ANDROID_SPARSE_HEADER_MIN_BYTES - header_prefix_len;
            let take = need.min(chunk.len());
            header_prefix[header_prefix_len..header_prefix_len + take]
                .copy_from_slice(&chunk[..take]);
            header_prefix_len += take;
        }
        hasher.update(chunk);
        writer.write_chunk(chunk)
    };

    let chained = ChainedStream::new(leftover, stream);
    let actual_size = if headers.chunked {
        let written = stream_chunked(chained, spec.size, &spec.url.redacted, &mut consume)?;
        if written < spec.size {
            return Err(HttpError::SizeMismatch {
                target: spec.url.redacted.clone(),
                expected: spec.size,
                actual: written,
            });
        }
        written
    } else if let Some(len) = headers.content_length {
        stream_exact_length(chained, len, &mut consume)?
    } else {
        let written = stream_until_eof(chained, spec.size, &spec.url.redacted, &mut consume)?;
        if written < spec.size {
            return Err(HttpError::TruncatedBody { received: written, expected: spec.size });
        }
        written
    };

    if actual_size != spec.size {
        return Err(HttpError::SizeMismatch {
            target: spec.url.redacted.clone(),
            expected: spec.size,
            actual: actual_size,
        });
    }

    let digest: [u8; 32] = hasher.finalize().into();
    if digest != spec.sha256 {
        return Err(HttpError::Sha256Mismatch {
            target: spec.url.redacted.clone(),
            expected: spec.sha256_hex.clone(),
            actual: encode_lower_hex(&digest),
        });
    }

    let buffer = writer.finish()?;
    Ok(DownloadedArtifact {
        buffer,
        size: actual_size,
        sha256: digest,
        header_prefix,
        header_prefix_len,
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::StreamConnector;
    use std::collections::VecDeque;
    #[cfg(target_os = "fuchsia")]
    use std::collections::{HashMap, HashSet};
    use std::io::{self, Read, Write};
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;
    use std::time::Duration;

    struct HalfState {
        buf: VecDeque<u8>,
        closed: bool,
    }

    struct PipeHalf {
        state: Mutex<HalfState>,
        cv: Condvar,
    }

    impl PipeHalf {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(HalfState { buf: VecDeque::new(), closed: false }),
                cv: Condvar::new(),
            })
        }
    }

    pub struct PipeStream {
        rx: Arc<PipeHalf>,
        tx: Arc<PipeHalf>,
    }

    impl PipeStream {
        pub fn pair() -> (Self, Self) {
            let a_to_b = PipeHalf::new();
            let b_to_a = PipeHalf::new();
            (Self { rx: b_to_a.clone(), tx: a_to_b.clone() }, Self { rx: a_to_b, tx: b_to_a })
        }
    }

    impl Drop for PipeStream {
        fn drop(&mut self) {
            let mut st = self.tx.state.lock().unwrap();
            st.closed = true;
            self.tx.cv.notify_all();
        }
    }

    impl Read for PipeStream {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if out.is_empty() {
                return Ok(0);
            }
            let mut st = self.rx.state.lock().unwrap();
            while st.buf.is_empty() && !st.closed {
                st = self.rx.cv.wait(st).unwrap();
            }
            if st.buf.is_empty() && st.closed {
                return Ok(0);
            }
            let n = st.buf.len().min(out.len());
            for (dst, src) in out[..n].iter_mut().zip(st.buf.drain(..n)) {
                *dst = src;
            }
            Ok(n)
        }
    }

    impl Write for PipeStream {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let mut st = self.tx.state.lock().unwrap();
            if st.closed {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
            }
            st.buf.extend(data);
            self.tx.cv.notify_all();
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub struct MockServerJoinHandle {
        threads: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
    }

    impl MockServerJoinHandle {
        pub fn join(self) {
            let handles: Vec<_> = std::mem::take(&mut *self.threads.lock().unwrap());
            for handle in handles {
                handle.join().expect("mock http server worker thread panicked");
            }
        }
    }

    fn read_http_request_path(stream: &mut PipeStream) -> String {
        let mut req_buf = Vec::new();
        let mut tmp = [0u8; 1024];
        while !req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = match stream.read(&mut tmp) {
                Ok(n) => n,
                Err(_) => 0,
            };
            if n == 0 {
                break;
            }
            req_buf.extend_from_slice(&tmp[..n]);
        }
        let req_str = String::from_utf8_lossy(&req_buf);
        req_str.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_owned()
    }

    pub type ScriptedHandler = Box<dyn FnOnce(&str, PipeStream) + Send>;

    #[derive(Clone)]
    pub struct ScriptedHttpConnector {
        handlers: Arc<Mutex<VecDeque<ScriptedHandler>>>,
        threads: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
    }

    pub fn spawn_scripted_http(
        handlers: Vec<ScriptedHandler>,
    ) -> (ScriptedHttpConnector, MockServerJoinHandle) {
        let threads = Arc::new(Mutex::new(Vec::new()));
        let connector = ScriptedHttpConnector {
            handlers: Arc::new(Mutex::new(VecDeque::from(handlers))),
            threads: threads.clone(),
        };
        (connector, MockServerJoinHandle { threads })
    }

    impl StreamConnector for ScriptedHttpConnector {
        type Stream = PipeStream;

        fn connect(
            &self,
            _addr: SocketAddr,
            _connect_timeout: Duration,
            _io_timeout: Duration,
        ) -> io::Result<Self::Stream> {
            let handler = self.handlers.lock().unwrap().pop_front().ok_or_else(|| {
                io::Error::new(io::ErrorKind::ConnectionRefused, "no remaining scripted handlers")
            })?;
            let (client_stream, mut server_stream) = PipeStream::pair();
            let handle = thread::spawn(move || {
                let path = read_http_request_path(&mut server_stream);
                handler(&path, server_stream);
            });
            self.threads.lock().unwrap().push(handle);
            Ok(client_stream)
        }
    }

    #[cfg(target_os = "fuchsia")]
    pub type HttpRouteMap = HashMap<String, (u16, Vec<(&'static str, &'static str)>, Vec<u8>)>;

    #[cfg(target_os = "fuchsia")]
    #[derive(Clone)]
    pub struct RoutedHttpConnector {
        allowed_addrs: Arc<HashSet<SocketAddr>>,
        routes: Arc<HttpRouteMap>,
        threads: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
    }

    #[cfg(target_os = "fuchsia")]
    pub fn spawn_routed_http(
        allowed_addrs: impl IntoIterator<Item = SocketAddr>,
        routes: HttpRouteMap,
    ) -> (RoutedHttpConnector, MockServerJoinHandle) {
        let threads = Arc::new(Mutex::new(Vec::new()));
        let connector = RoutedHttpConnector {
            allowed_addrs: Arc::new(allowed_addrs.into_iter().collect()),
            routes: Arc::new(routes),
            threads: threads.clone(),
        };
        (connector, MockServerJoinHandle { threads })
    }

    #[cfg(target_os = "fuchsia")]
    impl StreamConnector for RoutedHttpConnector {
        type Stream = PipeStream;

        fn connect(
            &self,
            addr: SocketAddr,
            _connect_timeout: Duration,
            _io_timeout: Duration,
        ) -> io::Result<Self::Stream> {
            if !self.allowed_addrs.contains(&addr) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "unexpected virtual server address",
                ));
            }
            let (client_stream, mut server_stream) = PipeStream::pair();
            let routes = self.routes.clone();
            let handle = thread::spawn(move || {
                let path = read_http_request_path(&mut server_stream);
                if let Some((status, hdrs, body)) = routes.get(&path) {
                    let mut resp = format!("HTTP/1.1 {status} OK\r\n");
                    for (k, v) in hdrs {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
                    let _ = server_stream.write_all(resp.as_bytes());
                    let _ = server_stream.write_all(body);
                } else {
                    let resp = "HTTP/1.1 404 Not Found\r\nMetadata-Flavor: Google\r\nContent-Length: 0\r\n\r\n";
                    let _ = server_stream.write_all(resp.as_bytes());
                }
            });
            self.threads.lock().unwrap().push(handle);
            Ok(client_stream)
        }
    }

    #[derive(Clone, Default)]
    pub struct CountingRejectConnector {
        calls: Arc<AtomicUsize>,
    }

    impl CountingRejectConnector {
        pub fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl StreamConnector for CountingRejectConnector {
        type Stream = PipeStream;

        fn connect(
            &self,
            _addr: SocketAddr,
            _connect_timeout: Duration,
            _io_timeout: Duration,
        ) -> io::Result<Self::Stream> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::new(io::ErrorKind::ConnectionRefused, "network disabled in test"))
        }
    }
}
