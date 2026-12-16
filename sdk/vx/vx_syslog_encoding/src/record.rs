// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zero-heap Fuchsia Structured Log (FXT) binary record encoder.
//!
//! Wire-exact implementation of Fuchsia's diagnostics log binary encoding
//! (`src/lib/diagnostics/log/encoding/rust`):
//! - 64-bit little-endian FXT record header (type `9`, 12-bit word count,
//!   8-bit severity in bits `[63:56]`)
//! - 64-bit little-endian boot timestamp (`i64` nanoseconds)
//! - Sequence of 8-byte-aligned key/value arguments (`i64`, `u64`, `bool`,
//!   `&str`) with inline string refs (`len | 0x8000`) and explicit zero padding.
#![forbid(unsafe_code)]

use fidl_fuchsia_logger::Severity;
use vx_core::slice::write_u64_le;
use vx_zx::Status;

/// FXT record type identifier for structured log records (`TRACING_FORMAT_LOG_RECORD_TYPE`).
pub(crate) const LOG_RECORD_TYPE: u8 = 9;

/// Size in bytes of an FXT record or argument header (`8`).
pub(crate) const FXT_HEADER_SIZE: usize = 8;

/// Size in bytes of the fixed log record prefix (8-byte header + 8-byte timestamp).
pub(crate) const LOG_RECORD_PREFIX_SIZE: usize = 16;

/// Maximum FXT `size_words` value encodable in 12 bits (`4095` words = `32760` bytes).
pub(crate) const MAX_RECORD_WORDS: usize = 4095;

/// Maximum byte length of a single inline FXT string (`0x7FFF` = `32767`).
pub(crate) const MAX_INLINE_STRING_LEN: usize = 0x7FFF;

/// Inline string reference marker bit (`1 << 15`).
pub(crate) const INLINE_STRING_REF_BIT: u16 = 0x8000;

/// Standard argument key for process KOID.
pub(crate) const ARG_PID: &str = "pid";
/// Standard argument key for thread KOID.
pub(crate) const ARG_TID: &str = "tid";
/// Standard argument key for log tags.
pub(crate) const ARG_TAG: &str = "tag";
/// Standard argument key for dropped log count.
pub(crate) const ARG_NUM_DROPPED: &str = "num_dropped";
/// Standard argument key for log message body.
pub(crate) const ARG_MESSAGE: &str = "message";
/// Standard argument key for source file name.
pub(crate) const ARG_FILE: &str = "file";
/// Standard argument key for source line number.
pub(crate) const ARG_LINE: &str = "line";

/// FXT argument type discriminants (`diagnostics/log/encoding`).
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum ArgType {
    Null = 0,
    I32 = 1,
    U32 = 2,
    I64 = 3,
    U64 = 4,
    F64 = 5,
    String = 6,
    Pointer = 7,
    Koid = 8,
    Bool = 9,
}

/// Round byte length `len` up to the next 8-byte word boundary, returning `None`
/// on overflow.
#[curry::verified]
pub(crate) fn align8(len: usize) -> Option<usize> {
    let sum = len.checked_add(7)?;
    Some(sum & !7usize)
}

/// Encode an inline FXT string reference (`0` for empty, `len | 0x8000` for
/// non-empty strings up to [`MAX_INLINE_STRING_LEN`]).
#[curry::verified]
pub(crate) fn encode_string_ref(len: usize) -> Option<u16> {
    if len == 0 {
        Some(0)
    } else if len <= MAX_INLINE_STRING_LEN {
        Some((len as u16) | INLINE_STRING_REF_BIT)
    } else {
        None
    }
}

/// Pack a 64-bit FXT log record header word (`type = 9`, `size_words`, `severity`).
#[inline(always)]
pub(crate) const fn pack_record_header(severity: Severity, size_words: u16) -> u64 {
    (LOG_RECORD_TYPE as u64)
        | (((size_words & (MAX_RECORD_WORDS as u16)) as u64) << 4)
        | ((severity.into_raw() as u64) << 56)
}

/// Pack a 64-bit FXT argument header word (`arg_type`, `size_words`, `name_ref`,
/// and type-specific 16-bit `value_bits` at bits `[47:32]`).
#[curry::verified]
pub(crate) fn pack_arg_header(
    arg_type: ArgType,
    size_words: u16,
    name_ref: u16,
    value_bits: u16,
) -> u64 {
    (arg_type as u64)
        | (((size_words & (MAX_RECORD_WORDS as u16)) as u64) << 4)
        | ((name_ref as u64) << 16)
        | ((value_bits as u64) << 32)
}

/// Write a little-endian `u64` at byte offset `off` in `buf`
/// (delegating to `vx_core::slice::write_u64_le`).
#[curry::verified]
pub(crate) fn put_u64_le(buf: &mut [u8], off: usize, val: u64) -> Result<(), Status> {
    if write_u64_le(buf, off, val) { Ok(()) } else { Err(Status::BUFFER_TOO_SMALL) }
}

/// Initialize the 16-byte record prefix (zero placeholder header + timestamp).
#[curry::verified]
pub(crate) fn init_record_prefix(buf: &mut [u8], timestamp_nanos: i64) -> Result<(), Status> {
    if buf.len() < LOG_RECORD_PREFIX_SIZE {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    put_u64_le(buf, 0, 0)?;
    put_u64_le(buf, FXT_HEADER_SIZE, timestamp_nanos as u64)
}

/// Write `src` bytes at `*pos` in `buf` and zero-pad up to an 8-byte boundary,
/// advancing `*pos`.
#[curry::verified]
pub(crate) fn write_padded_bytes(
    buf: &mut [u8],
    pos: &mut usize,
    src: &[u8],
) -> Result<(), Status> {
    let off = *pos;
    let Some(padded) = align8(src.len()) else {
        return Err(Status::OUT_OF_RANGE);
    };
    let Some(end) = off.checked_add(padded) else {
        return Err(Status::BUFFER_TOO_SMALL);
    };
    let Some(dst) = buf.get_mut(off..end) else {
        return Err(Status::BUFFER_TOO_SMALL);
    };
    let Some(head) = dst.get_mut(..src.len()) else {
        return Err(Status::BUFFER_TOO_SMALL);
    };
    head.copy_from_slice(src);
    let Some(pad) = dst.get_mut(src.len()..) else {
        return Err(Status::BUFFER_TOO_SMALL);
    };
    let mut i: usize = 0;
    while i < pad.len() {
        if let Some(slot) = pad.get_mut(i) {
            *slot = 0;
        }
        i += 1;
    }
    *pos = end;
    Ok(())
}

/// Write an argument header (`8` bytes) plus padded UTF-8 argument name at
/// `*pos`, advancing `*pos` to the value offset.
#[curry::verified]
fn write_arg_prefix(
    buf: &mut [u8],
    pos: &mut usize,
    arg_type: ArgType,
    name: &str,
    value_bits: u16,
    value_words: usize,
) -> Result<(), Status> {
    let off = *pos;
    let Some(name_ref) = encode_string_ref(name.len()) else {
        return Err(Status::OUT_OF_RANGE);
    };
    let Some(name_padded) = align8(name.len()) else {
        return Err(Status::OUT_OF_RANGE);
    };
    let Some(total_words) =
        (1usize).checked_add(name_padded >> 3).and_then(|w| w.checked_add(value_words))
    else {
        return Err(Status::OUT_OF_RANGE);
    };
    if total_words > MAX_RECORD_WORDS {
        return Err(Status::OUT_OF_RANGE);
    }
    let hdr = pack_arg_header(arg_type, total_words as u16, name_ref, value_bits);
    put_u64_le(buf, off, hdr)?;
    let mut next = off.checked_add(FXT_HEADER_SIZE).ok_or(Status::BUFFER_TOO_SMALL)?;
    write_padded_bytes(buf, &mut next, name.as_bytes())?;
    *pos = next;
    Ok(())
}

/// Encode a signed 64-bit integer argument (`ArgType::I64`) at `*pos`,
/// advancing `*pos`.
#[curry::verified]
pub(crate) fn encode_i64_arg(
    buf: &mut [u8],
    pos: &mut usize,
    name: &str,
    value: i64,
) -> Result<(), Status> {
    let mut cur = *pos;
    write_arg_prefix(buf, &mut cur, ArgType::I64, name, 0, 1)?;
    put_u64_le(buf, cur, value as u64)?;
    *pos = cur.checked_add(8).ok_or(Status::BUFFER_TOO_SMALL)?;
    Ok(())
}

/// Encode an unsigned 64-bit integer argument (`ArgType::U64`) at `*pos`,
/// advancing `*pos`.
#[curry::verified]
pub(crate) fn encode_u64_arg(
    buf: &mut [u8],
    pos: &mut usize,
    name: &str,
    value: u64,
) -> Result<(), Status> {
    let mut cur = *pos;
    write_arg_prefix(buf, &mut cur, ArgType::U64, name, 0, 1)?;
    put_u64_le(buf, cur, value)?;
    *pos = cur.checked_add(8).ok_or(Status::BUFFER_TOO_SMALL)?;
    Ok(())
}

/// Encode a boolean argument (`ArgType::Bool`, value packed in header bit 32)
/// at `*pos`, advancing `*pos`.
#[curry::verified]
pub(crate) fn encode_bool_arg(
    buf: &mut [u8],
    pos: &mut usize,
    name: &str,
    value: bool,
) -> Result<(), Status> {
    let val_bits = if value { 1u16 } else { 0u16 };
    write_arg_prefix(buf, pos, ArgType::Bool, name, val_bits, 0)
}

/// Encode a UTF-8 string argument (`ArgType::String`) at `*pos`, advancing `*pos`.
#[curry::verified]
pub(crate) fn encode_str_arg(
    buf: &mut [u8],
    pos: &mut usize,
    name: &str,
    value: &str,
) -> Result<(), Status> {
    let Some(val_ref) = encode_string_ref(value.len()) else {
        return Err(Status::OUT_OF_RANGE);
    };
    let Some(val_padded) = align8(value.len()) else {
        return Err(Status::OUT_OF_RANGE);
    };
    let mut cur = *pos;
    write_arg_prefix(buf, &mut cur, ArgType::String, name, val_ref, val_padded >> 3)?;
    write_padded_bytes(buf, &mut cur, value.as_bytes())?;
    *pos = cur;
    Ok(())
}

/// Finalize the 64-bit FXT record header at byte offset `0` of `buf` for a
/// record of `total_bytes` bytes.
#[curry::verified]
pub(crate) fn finalize_record_header(
    buf: &mut [u8],
    severity: Severity,
    total_bytes: usize,
) -> Result<(), Status> {
    if total_bytes < LOG_RECORD_PREFIX_SIZE || (total_bytes & 7) != 0 {
        return Err(Status::INVALID_ARGS);
    }
    let words = total_bytes >> 3;
    if words > MAX_RECORD_WORDS {
        return Err(Status::OUT_OF_RANGE);
    }
    let hdr = pack_record_header(severity, words as u16);
    put_u64_le(buf, 0, hdr)
}

/// Stateful, zero-heap FXT structured log record encoder over a caller-borrowed
/// byte slice.
#[curry::opaque]
#[repr(C)]
pub struct RecordEncoder<'a> {
    buf: &'a mut [u8],
    pos: usize,
    severity: Severity,
}

impl<'a> RecordEncoder<'a> {
    /// Start encoding a new FXT log record with `severity` and boot `timestamp`
    /// (nanoseconds) into `buf`.
    #[inline(always)]
    pub fn begin(
        buf: &'a mut [u8],
        severity: Severity,
        timestamp_nanos: i64,
    ) -> Result<Self, Status> {
        init_record_prefix(buf, timestamp_nanos)?;
        Ok(Self { buf, pos: LOG_RECORD_PREFIX_SIZE, severity })
    }

    /// Return the number of encoded bytes written so far.
    #[inline(always)]
    pub const fn len(&self) -> usize {
        self.pos
    }

    /// Return `true` iff no bytes have been written (never true after [`Self::begin`]).
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.pos == 0
    }

    /// Append a signed integer argument (`name = value`).
    #[inline(always)]
    pub fn arg_i64(&mut self, name: &str, value: i64) -> Result<(), Status> {
        encode_i64_arg(self.buf, &mut self.pos, name, value)
    }

    /// Append an unsigned integer argument (`name = value`).
    #[inline(always)]
    pub fn arg_u64(&mut self, name: &str, value: u64) -> Result<(), Status> {
        encode_u64_arg(self.buf, &mut self.pos, name, value)
    }

    /// Append a boolean argument (`name = value`).
    #[inline(always)]
    pub fn arg_bool(&mut self, name: &str, value: bool) -> Result<(), Status> {
        encode_bool_arg(self.buf, &mut self.pos, name, value)
    }

    /// Append a UTF-8 string argument (`name = value`).
    #[inline(always)]
    pub fn arg_str(&mut self, name: &str, value: &str) -> Result<(), Status> {
        encode_str_arg(self.buf, &mut self.pos, name, value)
    }

    /// Append standard `"pid"` (`u64`) argument.
    #[inline(always)]
    pub fn pid(&mut self, pid: u64) -> Result<(), Status> {
        self.arg_u64(ARG_PID, pid)
    }

    /// Append standard `"tid"` (`u64`) argument.
    #[inline(always)]
    pub fn tid(&mut self, tid: u64) -> Result<(), Status> {
        self.arg_u64(ARG_TID, tid)
    }

    /// Append standard `"num_dropped"` (`u64`) argument when `dropped > 0`.
    #[inline(always)]
    pub fn dropped(&mut self, dropped: u64) -> Result<(), Status> {
        if dropped > 0 {
            self.arg_u64(ARG_NUM_DROPPED, dropped)?;
        }
        Ok(())
    }

    /// Append standard `"tag"` (`&str`) argument.
    #[inline(always)]
    pub fn tag(&mut self, tag: &str) -> Result<(), Status> {
        self.arg_str(ARG_TAG, tag)
    }

    /// Append standard `"message"` (`&str`) argument.
    #[inline(always)]
    pub fn message(&mut self, msg: &str) -> Result<(), Status> {
        self.arg_str(ARG_MESSAGE, msg)
    }

    /// Append standard `"file"` and `"line"` arguments atomically (leaving the
    /// encoder position unchanged on error).
    #[inline(always)]
    pub fn file_line(&mut self, file: &str, line: u64) -> Result<(), Status> {
        let saved = self.pos;
        if let Err(err) = self.arg_str(ARG_FILE, file).and_then(|()| self.arg_u64(ARG_LINE, line)) {
            self.pos = saved;
            return Err(err);
        }
        Ok(())
    }

    /// Finalize the 64-bit FXT record header and return the encoded record slice.
    #[inline(always)]
    pub fn finish(self) -> Result<&'a [u8], Status> {
        finalize_record_header(self.buf, self.severity, self.pos)?;
        self.buf.get(..self.pos).ok_or(Status::BUFFER_TOO_SMALL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok<T>(r: Result<T, Status>) -> T {
        match r {
            Ok(v) => v,
            Err(st) => panic!("unexpected Status({})", st.into_raw()),
        }
    }

    #[derive(PartialEq)]
    enum ParsedVal {
        I64(i64),
        U64(u64),
        Bool(bool),
        Str(String),
    }

    #[derive(PartialEq)]
    struct ParsedRecord {
        severity: u8,
        timestamp: i64,
        args: Vec<(String, ParsedVal)>,
    }

    fn parse_fxt_record(bytes: &[u8]) -> ParsedRecord {
        assert!(bytes.len() >= 16 && bytes.len() % 8 == 0);
        let hdr = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let rec_type = (hdr & 0xF) as u8;
        let size_words = ((hdr >> 4) & 0xFFF) as usize;
        let severity = ((hdr >> 56) & 0xFF) as u8;
        assert_eq!(rec_type, LOG_RECORD_TYPE);
        assert_eq!(size_words * 8, bytes.len());
        assert_eq!((hdr >> 16) & 0xFF_FFFF_FFFF, 0);

        let timestamp = i64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let mut off = 16;
        let mut args = Vec::new();
        while off < bytes.len() {
            let ahdr = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
            let atype = (ahdr & 0xF) as u8;
            let awords = ((ahdr >> 4) & 0xFFF) as usize;
            let name_ref = ((ahdr >> 16) & 0xFFFF) as u16;
            let val_ref = ((ahdr >> 32) & 0xFFFF) as u16;
            assert_eq!(ahdr >> 48, 0);
            let arg_end = off + awords * 8;
            assert!(arg_end <= bytes.len());

            let name_len = if name_ref == 0 {
                0
            } else {
                assert_ne!(name_ref & 0x8000, 0);
                (name_ref & 0x7FFF) as usize
            };
            let name_padded = (name_len + 7) & !7;
            let name_start = off + 8;
            let name = core::str::from_utf8(&bytes[name_start..name_start + name_len])
                .unwrap()
                .to_string();
            for &b in &bytes[name_start + name_len..name_start + name_padded] {
                assert_eq!(b, 0, "non-zero name padding");
            }
            let val_off = name_start + name_padded;

            let val = match atype {
                x if x == ArgType::I64 as u8 => {
                    assert_eq!(val_ref, 0);
                    assert_eq!(val_off + 8, arg_end);
                    ParsedVal::I64(i64::from_le_bytes(
                        bytes[val_off..val_off + 8].try_into().unwrap(),
                    ))
                }
                x if x == ArgType::U64 as u8 => {
                    assert_eq!(val_ref, 0);
                    assert_eq!(val_off + 8, arg_end);
                    ParsedVal::U64(u64::from_le_bytes(
                        bytes[val_off..val_off + 8].try_into().unwrap(),
                    ))
                }
                x if x == ArgType::Bool as u8 => {
                    assert!(val_ref <= 1);
                    assert_eq!(val_off, arg_end);
                    ParsedVal::Bool(val_ref != 0)
                }
                x if x == ArgType::String as u8 => {
                    let vlen = if val_ref == 0 {
                        0
                    } else {
                        assert_ne!(val_ref & 0x8000, 0);
                        (val_ref & 0x7FFF) as usize
                    };
                    let vpadded = (vlen + 7) & !7;
                    assert_eq!(val_off + vpadded, arg_end);
                    let s =
                        core::str::from_utf8(&bytes[val_off..val_off + vlen]).unwrap().to_string();
                    for &b in &bytes[val_off + vlen..val_off + vpadded] {
                        assert_eq!(b, 0, "non-zero string value padding");
                    }
                    ParsedVal::Str(s)
                }
                other => panic!("unexpected arg type {other}"),
            };
            args.push((name, val));
            off = arg_end;
        }
        ParsedRecord { severity, timestamp, args }
    }

    #[test]
    fn test_minimal_log_record_matches_upstream_golden_bytes() {
        let mut buf = [0xAAu8; 64];
        let enc = ok(RecordEncoder::begin(&mut buf, Severity::INFO, 5_000_000));
        let rec = ok(enc.finish());
        assert_eq!(rec.len(), 16);
        assert_eq!(u64::from_le_bytes(rec[0..8].try_into().unwrap()), 0x3000_0000_0000_0029);
        assert_eq!(i64::from_le_bytes(rec[8..16].try_into().unwrap()), 5_000_000);
    }

    #[test]
    fn test_args_record_matches_upstream_golden_bytes() {
        // Golden FXT log record words derived independently from the upstream
        // `Header` / `ArgType` / `Encoder` layout in
        // `src/lib/diagnostics/log/encoding/rust/src/{lib,encode}.rs`:
        // INFO (0x30), 10 words, timestamp 5_000_000, followed by
        // `msg="hello"` (String=6), `count=42` (U64=4), `flag=true` (Bool=9).
        let expected_words: [u64; 10] = [
            0x3000_0000_0000_00A9, // record header: type=9, size=10, severity=0x30
            0x0000_0000_004C_4B40, // timestamp = 5_000_000
            0x0000_8005_8003_0036, // arg header: type=6 (String), size=3, name=0x8003, val=0x8005
            0x0000_0000_0067_736D, // b"msg\0\0\0\0\0"
            0x0000_006F_6C6C_6568, // b"hello\0\0\0"
            0x0000_0000_8005_0034, // arg header: type=4 (U64), size=3, name=0x8005
            0x0000_0074_6E75_6F63, // b"count\0\0\0"
            0x0000_0000_0000_002A, // 42u64
            0x0000_0001_8004_0029, // arg header: type=9 (Bool), size=2, name=0x8004, bool=1
            0x0000_0000_6761_6C66, // b"flag\0\0\0\0"
        ];
        let mut expected = Vec::with_capacity(expected_words.len() * 8);
        for w in expected_words {
            expected.extend_from_slice(&w.to_le_bytes());
        }

        let mut buf = [0xAAu8; 128];
        let mut enc = ok(RecordEncoder::begin(&mut buf, Severity::INFO, 5_000_000));
        ok(enc.arg_str("msg", "hello"));
        ok(enc.arg_u64("count", 42));
        ok(enc.arg_bool("flag", true));
        let rec = ok(enc.finish());
        assert_eq!(rec, expected.as_slice());
    }

    #[test]
    fn test_all_argument_types_and_zero_padding() {
        let mut buf = [0xCCu8; 512];
        let mut enc = ok(RecordEncoder::begin(&mut buf, Severity::WARN, 123_456_789));
        ok(enc.pid(42));
        ok(enc.tid(99));
        ok(enc.tag("vx_syslog"));
        ok(enc.message("hello structured world!"));
        ok(enc.arg_i64("signed", -1999));
        ok(enc.arg_u64("unsigned", 1000));
        ok(enc.arg_bool("flag_t", true));
        ok(enc.arg_bool("flag_f", false));
        ok(enc.arg_str("empty", ""));
        ok(enc.file_line("src/lib.rs", 77));
        let rec = ok(enc.finish());

        let parsed = parse_fxt_record(rec);
        assert_eq!(parsed.severity, Severity::WARN.into_raw());
        assert_eq!(parsed.timestamp, 123_456_789);
        assert!(
            parsed.args
                == vec![
                    ("pid".into(), ParsedVal::U64(42)),
                    ("tid".into(), ParsedVal::U64(99)),
                    ("tag".into(), ParsedVal::Str("vx_syslog".into())),
                    ("message".into(), ParsedVal::Str("hello structured world!".into())),
                    ("signed".into(), ParsedVal::I64(-1999)),
                    ("unsigned".into(), ParsedVal::U64(1000)),
                    ("flag_t".into(), ParsedVal::Bool(true)),
                    ("flag_f".into(), ParsedVal::Bool(false)),
                    ("empty".into(), ParsedVal::Str("".into())),
                    ("file".into(), ParsedVal::Str("src/lib.rs".into())),
                    ("line".into(), ParsedVal::U64(77)),
                ]
        );
    }

    #[test]
    fn test_record_encoder_buffer_too_small() {
        let mut tiny = [0u8; 15];
        assert!(
            RecordEncoder::begin(&mut tiny, Severity::INFO, 0).err()
                == Some(Status::BUFFER_TOO_SMALL)
        );

        let mut small = [0u8; 32];
        let mut enc = ok(RecordEncoder::begin(&mut small, Severity::ERROR, 1));
        assert!(enc.message("too long for 32 bytes") == Err(Status::BUFFER_TOO_SMALL));
    }
}
