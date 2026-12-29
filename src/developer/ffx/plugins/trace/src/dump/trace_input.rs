// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Reads a whole trace from a file or stdin, decompressing zstd and gzip.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

/// The path that selects stdin.
const STDIN_PATH: &str = "-";

/// The first bytes of a zstd frame (RFC 8878, magic number 0xFD2FB528).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// A zstd skippable frame's magic number is 0x184D2A5? (RFC 8878 §3.1.2), so
/// these are its little-endian bytes 1 to 3; byte 0 is 0x50 to 0x5F.
const ZSTD_SKIPPABLE_MAGIC_HIGH: [u8; 3] = [0x2A, 0x4D, 0x18];

/// The first bytes of a gzip member (RFC 1952, ID1 and ID2).
const GZIP_MAGIC: [u8; 2] = [0x1F, 0x8B];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Compression {
    None,
    Zstd,
    Gzip,
}

impl Compression {
    /// Detects compression strictly from the leading magic bytes.
    /// An FXT trace starts with 0x10, which matches neither zstd nor gzip.
    fn sniff(data: &[u8]) -> Self {
        if starts_zstd_stream(data) {
            Compression::Zstd
        } else if data.starts_with(&GZIP_MAGIC) {
            Compression::Gzip
        } else {
            Compression::None
        }
    }

    /// Picks the decoder for `ffx trace dump`. A `.zst` or `.gz` path always
    /// selects that decoder, so a corrupt compressed file is reported as such
    /// instead of being checked as raw FXT. Other paths are sniffed by their
    /// magic bytes.
    fn detect_for_dump(path: &Path, data: &[u8]) -> Self {
        match python_suffix(path) {
            ".zst" => Compression::Zstd,
            ".gz" => Compression::Gzip,
            _ => Self::sniff(data),
        }
    }

    fn decode(
        self,
        mut reader: impl BufRead,
        initial_cap: usize,
    ) -> Result<Vec<u8>, (Option<&'static str>, io::Error)> {
        match self {
            Compression::None => {
                let mut data = Vec::with_capacity(initial_cap);
                reader.read_to_end(&mut data).map(|_| data).map_err(|e| (None, e))
            }
            Compression::Zstd => {
                let mut decoded = Vec::with_capacity(initial_cap);
                zstd::Decoder::with_buffer(reader)
                    .and_then(|mut decoder| decoder.read_to_end(&mut decoded).map(|_| decoded))
                    .map_err(|e| (Some("zstd"), e))
            }
            Compression::Gzip => decode_gzip(reader, initial_cap).map_err(|e| (Some("gzip"), e)),
        }
    }

    /// Encodes `data` into `writer` using this compression format and flushes
    /// `writer`.
    pub(crate) fn encode_to(self, mut writer: impl Write, data: &[u8]) -> io::Result<()> {
        match self {
            Compression::None => {
                writer.write_all(data)?;
                writer.flush()
            }
            Compression::Zstd => {
                let size = u64::try_from(data.len())
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                zstd::compress_sized_into(
                    data,
                    &mut writer,
                    zstd::DEFAULT_COMPRESSION_LEVEL,
                    size,
                )?;
                writer.flush()
            }
            Compression::Gzip => {
                let mut encoder =
                    flate2::write::GzEncoder::new(writer, flate2::Compression::default());
                encoder.write_all(data)?;
                encoder.finish()?.flush()
            }
        }
    }
}

/// Whether `data` starts with a zstd frame or a skippable frame, either of
/// which may begin a zstd stream.
fn starts_zstd_stream(data: &[u8]) -> bool {
    match data {
        [first, rest @ ..] if (0x50..=0x5F).contains(first) => {
            rest.starts_with(&ZSTD_SKIPPABLE_MAGIC_HIGH)
        }
        _ => data.starts_with(&ZSTD_MAGIC),
    }
}

/// Returns the last suffix of the final component of `path`, including its
/// dot, or "" if there is none, as Python's `pathlib.PurePath.suffix` does.
///
/// Leading dots don't start a suffix, so `.gz` and `..gz` have none, unlike
/// with `Path::extension`, which gives "gz" for `..gz`.
fn python_suffix(path: &Path) -> &str {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
    let name = name.trim_start_matches('.');
    name.rfind('.').map_or("", |dot| &name[dot..])
}

/// A trace that can't be read or decompressed.
#[derive(Debug)]
pub struct TraceReadError {
    path: String,
    /// What was being decoded when `source` occurred, if anything.
    decoding: Option<&'static str>,
    source: io::Error,
}

impl std::fmt::Display for TraceReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.decoding {
            Some(format) => write!(f, "{}: bad {format} data: {}", self.path, self.source),
            None => write!(f, "{}: {}", self.path, self.source),
        }
    }
}

impl std::error::Error for TraceReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Wraps a `Read` and captures the first underlying I/O error so a
/// decompression failure caused by a read error is reported as a read error
/// rather than corrupt compressed data.
struct CaptureIoError<'a, R> {
    inner: R,
    io_error: &'a mut Option<io::Error>,
}

impl<R: Read> Read for CaptureIoError<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.inner.read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let kind = e.kind();
                    let msg = e.to_string();
                    if self.io_error.is_none() {
                        *self.io_error = Some(e);
                    }
                    return Err(io::Error::new(kind, msg));
                }
            }
        }
    }
}

/// Reads the trace at `path` (always treating `path` as a filesystem path,
/// never stdin), detecting compression strictly by magic bytes, and returns
/// its decompressed bytes along with the detected compression.
pub(crate) fn read_trace_file_sniffed(
    path: &Path,
) -> Result<(Vec<u8>, Compression), TraceReadError> {
    read_file_with(path, Compression::sniff)
}

/// Reads the trace at `path`, or from `stdin` if `path` is [`STDIN_PATH`],
/// and returns its decompressed bytes.
pub fn read_trace(path: &str, stdin: impl Read) -> Result<Vec<u8>, TraceReadError> {
    if path == STDIN_PATH {
        read_from_reader(None, stdin, None, Compression::sniff).map(|(bytes, _)| bytes)
    } else {
        let path = Path::new(path);
        read_file_with(path, |prefix| Compression::detect_for_dump(path, prefix))
            .map(|(bytes, _)| bytes)
    }
}

fn read_file_with(
    path: &Path,
    detect: impl FnOnce(&[u8]) -> Compression,
) -> Result<(Vec<u8>, Compression), TraceReadError> {
    let file = std::fs::File::open(path).map_err(|source| TraceReadError {
        path: path.display().to_string(),
        decoding: None,
        source,
    })?;
    let size_hint =
        file.metadata().ok().filter(|m| m.is_file()).and_then(|m| usize::try_from(m.len()).ok());
    read_from_reader(Some(path), file, size_hint, detect)
}

fn read_from_reader(
    path: Option<&Path>,
    mut reader: impl Read,
    size_hint: Option<usize>,
    detect: impl FnOnce(&[u8]) -> Compression,
) -> Result<(Vec<u8>, Compression), TraceReadError> {
    let format_path = || match path {
        Some(path) => path.display().to_string(),
        None => STDIN_PATH.to_owned(),
    };
    let read_error = |source| TraceReadError { path: format_path(), decoding: None, source };
    let decode_error =
        |decoding, source| TraceReadError { path: format_path(), decoding: Some(decoding), source };

    // Read up to 4 bytes upfront to sniff zstd/gzip magic without buffering
    // the whole compressed stream in memory.
    let mut prefix = [0u8; 4];
    let mut prefix_len = 0;
    while prefix_len < prefix.len() {
        match reader.read(&mut prefix[prefix_len..]) {
            Ok(0) => break,
            Ok(n) => prefix_len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(read_error(e)),
        }
    }

    let compression = detect(&prefix[..prefix_len]);
    // Add 1 byte of headroom (matching `std::fs::read`) so `read_to_end` does
    // not reallocate before observing EOF on uncompressed regular files.
    let initial_cap = size_hint.map_or(0, |n| n.saturating_add(1));
    let mut io_error = None;
    let result = {
        let chained = io::Cursor::new(&prefix[..prefix_len])
            .chain(CaptureIoError { inner: reader, io_error: &mut io_error });
        compression.decode(BufReader::new(chained), initial_cap)
    };
    result.map(|data| (data, compression)).map_err(|(decoding, err)| {
        if let Some(source) = io_error {
            read_error(source)
        } else if let Some(decoding) = decoding {
            decode_error(decoding, err)
        } else {
            read_error(err)
        }
    })
}

/// Decodes every gzip member from `reader`, skipping zero-byte padding between
/// or after members; any other trailing bytes must start another member.
fn decode_gzip(mut reader: impl BufRead, initial_cap: usize) -> io::Result<Vec<u8>> {
    let mut decoded = Vec::with_capacity(initial_cap);
    loop {
        if reader.fill_buf()?.is_empty() {
            break;
        }
        // `bufread::GzDecoder` consumes exactly one member from `reader`.
        flate2::bufread::GzDecoder::new(&mut reader).read_to_end(&mut decoded)?;
        loop {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                break;
            }
            let zeros = buf.iter().take_while(|&&byte| byte == 0).count();
            if zeros == 0 {
                break;
            }
            reader.consume(zeros);
        }
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dump::test_helpers::{gzip, write_temp, zstd};

    /// Starts like an FXT trace: the magic number record.
    const FXT_BYTES: &[u8] = &[0x10, 0x00, 0x04, 0x46, 0x78, 0x54, 0x16, 0x00, 1, 2, 3, 4];

    fn read_file(path: &std::path::Path) -> Result<Vec<u8>, TraceReadError> {
        read_trace(path.to_str().unwrap(), io::empty())
    }

    #[test]
    fn raw_file_is_read_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt", FXT_BYTES);
        assert_eq!(read_file(&path).unwrap(), FXT_BYTES);
    }

    #[test]
    fn zst_file_is_decompressed() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt.zst", &zstd(FXT_BYTES));
        assert_eq!(read_file(&path).unwrap(), FXT_BYTES);
    }

    #[test]
    fn concatenated_zstd_frames_are_all_decompressed() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = FXT_BYTES.split_at(5);
        let mut compressed = zstd(first);
        compressed.extend(zstd(second));
        let path = write_temp(&dir, "trace.fxt.zst", &compressed);
        assert_eq!(read_file(&path).unwrap(), FXT_BYTES);
    }

    #[test]
    fn gz_file_is_decompressed() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt.gz", &gzip(FXT_BYTES));
        assert_eq!(read_file(&path).unwrap(), FXT_BYTES);
    }

    #[test]
    fn concatenated_gzip_members_are_all_decompressed() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = FXT_BYTES.split_at(5);
        let mut compressed = gzip(first);
        compressed.extend(gzip(second));
        let path = write_temp(&dir, "trace.fxt.gz", &compressed);
        assert_eq!(read_file(&path).unwrap(), FXT_BYTES);
    }

    #[test]
    fn zero_padding_after_gzip_members_is_skipped() {
        // Python's gzip module and GNU gzip accept zero padding after a member,
        // including between members.
        let (first, second) = FXT_BYTES.split_at(5);
        for padding in [1, 16] {
            let mut compressed = gzip(FXT_BYTES);
            compressed.resize(compressed.len() + padding, 0);
            assert_eq!(read_trace("-", compressed.as_slice()).unwrap(), FXT_BYTES);

            let mut compressed = gzip(first);
            compressed.resize(compressed.len() + padding, 0);
            compressed.extend(gzip(second));
            compressed.resize(compressed.len() + padding, 0);
            assert_eq!(read_trace("-", compressed.as_slice()).unwrap(), FXT_BYTES);
        }
    }

    #[test]
    fn nonzero_bytes_after_gzip_member_are_an_error() {
        // As in Python, bytes after a member (and its zero padding) that don't
        // start another member make the file invalid.
        for trailer in [&[1][..], &[0, 0, 1], &[0x1F], &[0x1F, 0x8B]] {
            let mut compressed = gzip(FXT_BYTES);
            compressed.extend_from_slice(trailer);
            let message = read_trace("-", compressed.as_slice()).unwrap_err().to_string();
            assert!(message.starts_with("-: bad gzip data: "), "{trailer:?}: {message}");
        }
    }

    #[test]
    fn zero_bytes_before_gzip_member_are_an_error() {
        // Padding is only skipped after a member, so the input must start with one.
        let mut compressed = vec![0, 0];
        compressed.extend(gzip(FXT_BYTES));
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt.gz", &compressed);
        assert!(read_file(&path).unwrap_err().to_string().contains("bad gzip data"));
    }

    #[test]
    fn empty_gz_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt.gz", b"");
        assert_eq!(read_file(&path).unwrap(), b"");
    }

    #[test]
    fn compressed_file_without_extension_is_sniffed() {
        let dir = tempfile::tempdir().unwrap();
        let zst = write_temp(&dir, "zstd.fxt", &zstd(FXT_BYTES));
        assert_eq!(read_file(&zst).unwrap(), FXT_BYTES);
        let gz = write_temp(&dir, "gzip.bin", &gzip(FXT_BYTES));
        assert_eq!(read_file(&gz).unwrap(), FXT_BYTES);
    }

    #[test]
    fn invalid_zst_file_is_an_error_naming_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt.zst", b"not zstd");
        let message = read_file(&path).unwrap_err().to_string();
        assert!(message.starts_with(&format!("{}: bad zstd data: ", path.display())), "{message}");
    }

    #[test]
    fn raw_fxt_named_zst_is_not_read_as_raw() {
        // The extension wins over sniffing: the bytes are not zstd.
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt.zst", FXT_BYTES);
        assert!(read_file(&path).is_err());
    }

    #[test]
    fn truncated_zst_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut compressed = zstd(FXT_BYTES);
        compressed.truncate(compressed.len() - 2);
        let path = write_temp(&dir, "trace.fxt.zst", &compressed);
        assert!(read_file(&path).unwrap_err().to_string().contains("bad zstd data"));
    }

    #[test]
    fn invalid_gz_file_is_an_error_naming_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt.gz", b"not gzip");
        let message = read_file(&path).unwrap_err().to_string();
        assert!(message.starts_with(&format!("{}: bad gzip data: ", path.display())), "{message}");
    }

    #[test]
    fn truncated_gz_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut compressed = gzip(FXT_BYTES);
        compressed.truncate(compressed.len() - 4);
        let path = write_temp(&dir, "trace.fxt.gz", &compressed);
        assert!(read_file(&path).unwrap_err().to_string().contains("bad gzip data"));
    }

    #[test]
    fn missing_file_is_an_error_naming_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("-missing.fxt");
        let message = read_file(&path).unwrap_err().to_string();
        assert!(message.starts_with(&format!("{}: ", path.display())), "{message}");
        assert!(!message.contains("bad "), "{message}");
    }

    #[test]
    fn directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_file(dir.path()).is_err());
    }

    #[test]
    fn stdin_is_read_raw_or_sniffed() {
        assert_eq!(read_trace("-", FXT_BYTES).unwrap(), FXT_BYTES);
        assert_eq!(read_trace("-", zstd(FXT_BYTES).as_slice()).unwrap(), FXT_BYTES);
        assert_eq!(read_trace("-", gzip(FXT_BYTES).as_slice()).unwrap(), FXT_BYTES);
        assert_eq!(read_trace("-", io::empty()).unwrap(), b"");
    }

    #[test]
    fn stdin_with_bad_zstd_data_is_an_error_naming_stdin() {
        let mut bad = ZSTD_MAGIC.to_vec();
        bad.extend_from_slice(b"garbage");
        let message = read_trace("-", bad.as_slice()).unwrap_err().to_string();
        assert!(message.starts_with("-: bad zstd data: "), "{message}");
    }

    #[test]
    fn stdin_read_error_is_reported() {
        struct FailingReader;
        impl Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("boom"))
            }
        }
        assert_eq!(read_trace("-", FailingReader).unwrap_err().to_string(), "-: boom");
    }

    #[test]
    fn mid_stream_read_error_is_not_reported_as_corrupt_compression() {
        struct FailAfterPrefix {
            prefix: Vec<u8>,
            pos: usize,
        }
        impl Read for FailAfterPrefix {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.pos < self.prefix.len() {
                    let n = (self.prefix.len() - self.pos).min(buf.len());
                    buf[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
                    self.pos += n;
                    return Ok(n);
                }
                Err(io::Error::other("mid-stream boom"))
            }
        }
        for compressed in [zstd(FXT_BYTES), gzip(FXT_BYTES)] {
            let reader = FailAfterPrefix { prefix: compressed[..4].to_vec(), pos: 0 };
            let message = read_trace("-", reader).unwrap_err().to_string();
            assert_eq!(message, "-: mid-stream boom");
        }
    }

    #[test]
    fn transient_interrupted_does_not_mask_decode_error() {
        struct InterruptThenCorrupt {
            data: Vec<u8>,
            pos: usize,
            interrupted: bool,
        }
        impl Read for InterruptThenCorrupt {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                // Deliver the 4-byte magic prefix first so the interrupt fires inside
                // `CaptureIoError` during decompression.
                if self.pos < 4 {
                    let n = (4 - self.pos).min(buf.len());
                    buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                    self.pos += n;
                    return Ok(n);
                }
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "transient eintr"));
                }
                let n = (self.data.len() - self.pos).min(buf.len());
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }
        for (magic, expected_prefix) in
            [(&ZSTD_MAGIC[..], "-: bad zstd data: "), (&GZIP_MAGIC[..], "-: bad gzip data: ")]
        {
            let mut data = magic.to_vec();
            data.extend_from_slice(b"corrupt payload");
            let reader = InterruptThenCorrupt { data, pos: 0, interrupted: false };
            let message = read_trace("-", reader).unwrap_err().to_string();
            assert!(message.starts_with(expected_prefix), "{message}");
        }
    }

    #[test]
    fn file_paths_do_not_read_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "trace.fxt", FXT_BYTES);
        let stdin: &[u8] = b"stdin bytes";
        assert_eq!(read_trace(path.to_str().unwrap(), stdin).unwrap(), FXT_BYTES);
    }

    /// A zstd skippable frame with magic byte `first` and `payload`.
    fn skippable_frame(first: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![first];
        frame.extend_from_slice(&ZSTD_SKIPPABLE_MAGIC_HIGH);
        frame.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    #[test]
    fn zstd_stream_starting_with_skippable_frame_is_sniffed() {
        // RFC 8878 lets a zstd stream start with a skippable frame, so stdin
        // and unsuffixed paths must decode it just like a `.zst` path does.
        let dir = tempfile::tempdir().unwrap();
        for (first, payload) in [(0x50, &b""[..]), (0x5F, &b"metadata"[..]), (0x5A, &[0; 300][..])]
        {
            let mut compressed = skippable_frame(first, payload);
            compressed.extend(zstd(FXT_BYTES));
            assert_eq!(read_trace("-", compressed.as_slice()).unwrap(), FXT_BYTES, "{first:#x}");
            let zst = write_temp(&dir, "trace.fxt.zst", &compressed);
            assert_eq!(read_file(&zst).unwrap(), FXT_BYTES, "{first:#x}");
            let bin = write_temp(&dir, "trace.bin", &compressed);
            assert_eq!(read_file(&bin).unwrap(), FXT_BYTES, "{first:#x}");
        }
    }

    #[test]
    fn bad_zstd_after_skippable_frame_is_a_zstd_error() {
        let mut bad = skippable_frame(0x50, b"");
        bad.extend_from_slice(b"garbage");
        let message = read_trace("-", bad.as_slice()).unwrap_err().to_string();
        assert!(message.starts_with("-: bad zstd data: "), "{message}");
    }

    #[test]
    fn only_skippable_magic_numbers_are_sniffed_as_zstd() {
        assert!(starts_zstd_stream(&ZSTD_MAGIC));
        for first in 0x50..=0x5F {
            assert!(starts_zstd_stream(&[first, 0x2A, 0x4D, 0x18]), "{first:#x}");
        }
        assert!(!starts_zstd_stream(&[0x4F, 0x2A, 0x4D, 0x18]));
        assert!(!starts_zstd_stream(&[0x60, 0x2A, 0x4D, 0x18]));
        assert!(!starts_zstd_stream(&[0x50, 0x2A, 0x4D]));
        assert!(!starts_zstd_stream(FXT_BYTES));
        assert!(!starts_zstd_stream(b""));
    }

    #[test]
    fn suffix_matches_python_pathlib() {
        // Expected values are Python 3.14's `pathlib.PurePosixPath(path).suffix`.
        for (path, suffix) in [
            ("trace.fxt.gz", ".gz"),
            ("a.tar.gz", ".gz"),
            ("dir/trace.fxt.zst", ".zst"),
            ("trace.gz/", ".gz"),
            ("trace.gz/.", ".gz"),
            (".gz", ""),
            ("dir/.zst", ""),
            ("..gz", ""),
            ("dir.gz/trace", ""),
            ("trace.gz.", "."),
            ("trace", ""),
            ("..", ""),
            ("", ""),
        ] {
            assert_eq!(python_suffix(Path::new(path)), suffix, "{path:?}");
        }
    }

    #[test]
    fn dotfile_named_like_a_suffix_is_sniffed() {
        // A file named `.gz` or `.zst` has no suffix, so, as in Python, raw
        // FXT in it is read as raw.
        let dir = tempfile::tempdir().unwrap();
        for name in [".gz", ".zst", "..gz"] {
            let path = write_temp(&dir, name, FXT_BYTES);
            assert_eq!(read_file(&path).unwrap(), FXT_BYTES, "{name}");
        }
        let path = write_temp(&dir, "trace.tar.gz", FXT_BYTES);
        assert!(read_file(&path).unwrap_err().to_string().contains("bad gzip data"));
    }

    #[test]
    fn read_trace_file_sniffed_uses_magic_bytes_and_not_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let raw = write_temp(&dir, "trace.fxt", FXT_BYTES);
        assert_eq!(read_trace_file_sniffed(&raw).unwrap(), (FXT_BYTES.to_vec(), Compression::None));

        // Raw FXT named .zst is read as uncompressed when sniffing strictly by magic bytes.
        let raw_named_zst = write_temp(&dir, "raw.fxt.zst", FXT_BYTES);
        assert_eq!(
            read_trace_file_sniffed(&raw_named_zst).unwrap(),
            (FXT_BYTES.to_vec(), Compression::None)
        );

        let compressed = write_temp(&dir, "trace.fxt.zst", &zstd(FXT_BYTES));
        assert_eq!(
            read_trace_file_sniffed(&compressed).unwrap(),
            (FXT_BYTES.to_vec(), Compression::Zstd)
        );

        let sniffed = write_temp(&dir, "sniffed.fxt", &zstd(FXT_BYTES));
        assert_eq!(
            read_trace_file_sniffed(&sniffed).unwrap(),
            (FXT_BYTES.to_vec(), Compression::Zstd)
        );

        let gz = write_temp(&dir, "trace.fxt.gz", &gzip(FXT_BYTES));
        assert_eq!(read_trace_file_sniffed(&gz).unwrap(), (FXT_BYTES.to_vec(), Compression::Gzip));

        // `read_trace_file_sniffed` treats "-" as a normal filesystem path, not stdin.
        assert!(read_trace_file_sniffed(Path::new("-")).is_err());
    }
}
