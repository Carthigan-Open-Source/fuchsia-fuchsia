// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Non-blocking `fuchsia.io/Directory` helpers (opening entries/files,
//! whole-file directory read/write helpers, `Directory.ReadDirents`, and packed
//! dirent parsing), mirroring `//src/lib/fuchsia-fs/src/directory.rs`.

use core::mem::{align_of, offset_of, size_of};

use fidl_fuchsia_io::{
    DIRECTORY_OPEN_REQUEST_INLINE_BYTES, DIRECTORY_READ_DIRENTS_ORDINAL,
    DIRECTORY_READ_DIRENTS_REQUEST_INLINE_BYTES, DIRECTORY_READ_DIRENTS_RESPONSE_INLINE_BYTES,
    DIRENT_HEADER_SIZE, DirectoryAsyncProxy, FileAsyncProxy, Flags, Options,
};
use vx_core::slice::{copy_into, read_u64_le};
use vx_core::str::from_utf8;
use vx_fidl_async_client::{
    AlignedBuf, PendingCall, ReplyLen, Txid, send_request, wait_for_reply_may_discard_into,
};
use vx_zx::sys::ZxTime;
use vx_zx::{Channel, HandleInfo, Port, Status, Stream};

pub use fidl_fuchsia_io::DirentType;

use crate::file::File;
use crate::node::{await_file_representation, await_file_representation_on_port};

/// Maximum path byte length accepted by [`open_entry`].
const OPEN_PATH_MAX_LEN: usize = 256;

/// Stack buffer capacity for `Directory.Open` (`64 + 256 = 320` bytes).
const OPEN_REQ_BUF_BYTES: usize = DIRECTORY_OPEN_REQUEST_INLINE_BYTES + OPEN_PATH_MAX_LEN;

/// Packed header byte size of a single `fuchsia.io` dirent (`ino: u64`, `size: u8`, `ty: u8`).
const DIRENT_HEADER_BYTES: usize = DIRENT_HEADER_SIZE as usize;

/// Maximum dirents payload requested per `Directory.ReadDirents` call (`512` B
/// keeps the stack reply buffer compact).
const READ_DIRENTS_CHUNK_BYTES: usize = 512;

/// Reply buffer for `Directory.ReadDirents` (inline response + dirents bytes).
const READ_DIRENTS_REPLY_BUF_BYTES: usize =
    DIRECTORY_READ_DIRENTS_RESPONSE_INLINE_BYTES + READ_DIRENTS_CHUNK_BYTES;

/// Decode a raw `u8` packed dirent type byte into generated [`DirentType`],
/// falling back to [`DirentType::UNKNOWN`] for unrecognized values.
#[inline(always)]
pub const fn dirent_type_from_u8(raw: u8) -> DirentType {
    match DirentType::from_raw(raw) {
        Some(ty) => ty,
        None => DirentType::UNKNOWN,
    }
}

/// One decoded directory entry from `fuchsia.io/Directory.ReadDirents`.
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub struct Dirent<'a> {
    pub ino: u64,
    pub ty: DirentType,
    pub name: &'a str,
}

const _: () = assert!(size_of::<Dirent<'_>>() == 32);
const _: () = assert!(align_of::<Dirent<'_>>() == 8);
const _: () = assert!(offset_of!(Dirent<'_>, ino) == 0);
const _: () = assert!(offset_of!(Dirent<'_>, ty) == 8);
const _: () = assert!(offset_of!(Dirent<'_>, name) == 16);

/// Zero-allocation cursor iterating packed `fuchsia.io` dirents returned by
/// `Directory.ReadDirents`.
#[curry::opaque]
#[repr(C)]
pub struct DirentIter<'a> {
    buf: &'a [u8],
    pos: usize,
}

const _: () = assert!(size_of::<DirentIter<'_>>() == 24);
const _: () = assert!(align_of::<DirentIter<'_>>() == 8);
const _: () = assert!(offset_of!(DirentIter<'_>, buf) == 0);
const _: () = assert!(offset_of!(DirentIter<'_>, pos) == 16);

impl<'a> DirentIter<'a> {
    /// Construct a cursor over packed `dirents` bytes.
    #[inline(always)]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Initialize `out` as a cursor at offset `0` of `buf`.
    #[curry::verified]
    pub fn init_into(buf: &'a [u8], out: &mut Self) {
        *out = Self { buf, pos: 0 };
    }

    /// Return the current byte offset into the packed dirent buffer.
    #[curry::verified]
    pub const fn pos(&self) -> usize {
        self.pos
    }

    /// Return the unconsumed tail of the packed dirent buffer.
    #[curry::verified]
    pub fn remaining(&self) -> &'a [u8] {
        self.buf.get(self.pos..).unwrap_or(&[])
    }

    /// Decode the next valid UTF-8 [`Dirent`] into `out`, returning `true` iff
    /// an entry was produced (stops cleanly at end-of-buffer or malformed tail).
    #[curry::verified]
    pub fn next_into(&mut self, out: &mut Dirent<'a>) -> bool {
        let Some(ino) = read_u64_le(self.buf, self.pos) else {
            self.pos = self.buf.len();
            return false;
        };
        let (Some(&size), Some(&raw_ty)) = (self.buf.get(self.pos + 8), self.buf.get(self.pos + 9))
        else {
            self.pos = self.buf.len();
            return false;
        };
        let name_start = self.pos + DIRENT_HEADER_BYTES;
        let name_end = name_start + (size as usize);
        let Some(name_bytes) = self.buf.get(name_start..name_end) else {
            self.pos = self.buf.len();
            return false;
        };
        self.pos = name_end;
        let Ok(name) = from_utf8(name_bytes) else {
            self.pos = self.buf.len();
            return false;
        };
        *out = Dirent { ino, ty: dirent_type_from_u8(raw_ty), name };
        true
    }

    /// Ergonomic wrapper returning `Option<Dirent<'a>>`.
    #[inline(always)]
    pub fn next_entry(&mut self) -> Option<Dirent<'a>> {
        let mut entry = Dirent { ino: 0, ty: DirentType::UNKNOWN, name: "" };
        if self.next_into(&mut entry) { Some(entry) } else { None }
    }
}

/// Send a non-blocking one-way `fuchsia.io/Directory.Open` request directly on
/// borrowed `dir` (**zero** `zx_handle_duplicate`, **zero** `zx_channel_call`)
/// with caller-supplied [`Flags`], returning the freshly created client [`Channel`].
#[curry::verified]
pub fn open_entry(dir: &Channel, path: &str, flags: Flags) -> Result<Channel, Status> {
    if dir.is_invalid() || path.is_empty() || path.len() > OPEN_PATH_MAX_LEN {
        return Err(Status::INVALID_ARGS);
    }
    let (client, server) = Channel::create()?;
    let mut req_buf = AlignedBuf::<OPEN_REQ_BUF_BYTES>::uninit();
    DirectoryAsyncProxy::send_open(
        dir,
        path,
        flags,
        &Options::EMPTY,
        server,
        req_buf.as_zeroed_mut(),
    )?;
    Ok(client)
}

#[curry::verified]
fn send_open_file(dir: &Channel, path: &str, flags: Flags) -> Result<Channel, Status> {
    open_entry(dir, path, flags | Flags::FLAG_SEND_REPRESENTATION | Flags::PROTOCOL_FILE)
}

/// Verified non-SRET core of [`open_file`]: opens `path` under `dir` with
/// `flags | FLAG_SEND_REPRESENTATION | PROTOCOL_FILE`, awaits
/// `Node.OnRepresentation`, and writes the RAII [`File`] into `out_file`.
#[curry::verified]
pub fn open_file_into(
    dir: &Channel,
    path: &str,
    flags: Flags,
    deadline: ZxTime,
    out_file: &mut File,
) -> Result<(), Status> {
    let chan = send_open_file(dir, path, flags)?;
    let mut stream = Stream::invalid();
    await_file_representation(&chan, deadline, &mut stream)?;
    *out_file = File::from_parts(FileAsyncProxy::new(chan), stream);
    Ok(())
}

/// Open `path` under `dir` with `flags | FLAG_SEND_REPRESENTATION | PROTOCOL_FILE`,
/// await `Node.OnRepresentation`, and return an RAII [`File`] holding `(stream, channel)`.
#[inline(always)]
pub fn open_file(
    dir: &Channel,
    path: &str,
    flags: Flags,
    deadline: ZxTime,
) -> Result<File, Status> {
    let mut file = File::empty();
    open_file_into(dir, path, flags, deadline, &mut file)?;
    Ok(file)
}

/// Open `path` under `dir` with `Flags::PERM_READ_BYTES` (read-only).
#[inline(always)]
pub fn open_file_read_only(dir: &Channel, path: &str, deadline: ZxTime) -> Result<File, Status> {
    open_file(dir, path, Flags::PERM_READ_BYTES, deadline)
}

/// Verified non-SRET core of [`open_file_on_port`]: opens `path` under `dir`
/// awaiting `Node.OnRepresentation` on a dedicated [`Port`], writing the RAII
/// [`File`] into `out_file`.
#[curry::verified]
pub fn open_file_on_port_into(
    dir: &Channel,
    path: &str,
    flags: Flags,
    port: &Port,
    key: u64,
    deadline: ZxTime,
    out_file: &mut File,
) -> Result<(), Status> {
    let chan = send_open_file(dir, path, flags)?;
    let mut stream = Stream::invalid();
    await_file_representation_on_port(&chan, port, key, deadline, &mut stream)?;
    *out_file = File::from_parts(FileAsyncProxy::new(chan), stream);
    Ok(())
}

/// Open `path` under `dir` awaiting `Node.OnRepresentation` on a dedicated
/// [`Port`] (`key`, `deadline`), returning an RAII [`File`].
#[inline(always)]
pub fn open_file_on_port(
    dir: &Channel,
    path: &str,
    flags: Flags,
    port: &Port,
    key: u64,
    deadline: ZxTime,
) -> Result<File, Status> {
    let mut file = File::empty();
    open_file_on_port_into(dir, path, flags, port, key, deadline, &mut file)?;
    Ok(file)
}

#[curry::verified]
fn read_file_into(
    dir: &Channel,
    path: &str,
    dst: &mut [u8],
    deadline: ZxTime,
    out_len: &mut usize,
) -> Result<(), Status> {
    *out_len = 0;
    let mut file = File::empty();
    open_file_into(dir, path, Flags::PERM_READ_BYTES, deadline, &mut file)?;
    file.read_to_buf_into(dst, deadline, out_len)
}

/// Open `path` read-only under `dir`, read up to `dst.len()` bytes, drop
/// `stream` before `channel` via RAII, and return total bytes read.
#[inline(always)]
pub fn read_file(
    dir: &Channel,
    path: &str,
    dst: &mut [u8],
    deadline: ZxTime,
) -> Result<usize, Status> {
    let mut len: usize = 0;
    read_file_into(dir, path, dst, deadline, &mut len)?;
    Ok(len)
}

#[curry::verified]
fn read_file_bounded_into(
    dir: &Channel,
    path: &str,
    dst: &mut [u8],
    deadline: ZxTime,
    out_len: &mut usize,
) -> Result<(), Status> {
    *out_len = 0;
    let mut file = File::empty();
    open_file_into(dir, path, Flags::PERM_READ_BYTES, deadline, &mut file)?;
    file.read_bounded_to_buf_into(dst, deadline, out_len)
}

/// Open `path` read-only under `dir` and read its complete contents into `dst`,
/// returning `Err(Status::BUFFER_TOO_SMALL)` if the file exceeds `dst.len()`
/// (no silent truncation). Drops `stream` strictly before `channel` via RAII.
#[inline(always)]
pub fn read_file_bounded(
    dir: &Channel,
    path: &str,
    dst: &mut [u8],
    deadline: ZxTime,
) -> Result<usize, Status> {
    let mut len: usize = 0;
    read_file_bounded_into(dir, path, dst, deadline, &mut len)?;
    Ok(len)
}

/// Open `path` under `dir` with `flags | FLAG_SEND_REPRESENTATION | PROTOCOL_FILE`
/// and write every byte of `data` in sequence (returning `Err(Status::IO)` on
/// 0-byte progress), dropping `stream` strictly before `channel` via RAII.
#[curry::verified]
pub fn write_file(
    dir: &Channel,
    path: &str,
    flags: Flags,
    data: &[u8],
    deadline: ZxTime,
) -> Result<(), Status> {
    let mut file = File::empty();
    open_file_into(dir, path, flags, deadline, &mut file)?;
    let mut written: usize = 0;
    file.write_all_into(data, deadline, &mut written)
}

#[curry::verified]
fn send_read_dirents_request(
    dir: &Channel,
    txid_counter: &mut u32,
    max_bytes: usize,
) -> Result<Txid, Status> {
    let mut req_buf = AlignedBuf::<DIRECTORY_READ_DIRENTS_REQUEST_INLINE_BYTES>::uninit();
    let req_slice = req_buf.as_zeroed_mut();
    let req_len =
        DirectoryAsyncProxy::encode_read_dirents_request_into(1, max_bytes as u64, req_slice)?;
    let req_msg = req_slice.get_mut(..req_len).ok_or(Status::BUFFER_TOO_SMALL)?;
    send_request(dir, txid_counter, DIRECTORY_READ_DIRENTS_ORDINAL, false, req_msg, &mut [])
}

#[curry::verified]
fn decode_dirents_reply_into(
    resp_slice: &[u8],
    len: ReplyLen,
    dst: &mut [u8],
    out_len: &mut usize,
) -> Result<(), Status> {
    let msg = resp_slice.get(..len.byte_len()).ok_or(Status::INVALID_ARGS)?;
    let (raw_status, dirents) = DirectoryAsyncProxy::decode_read_dirents_response(msg)?;
    Status::ok(raw_status)?;
    *out_len = copy_into(dirents, dst).ok_or(Status::BUFFER_TOO_SMALL)?;
    Ok(())
}

#[curry::verified]
fn read_dirents_chunk_into(
    dir: &Channel,
    txid_counter: &mut u32,
    deadline: ZxTime,
    dst: &mut [u8],
    out_len: &mut usize,
) -> Result<(), Status> {
    *out_len = 0;
    if dir.is_invalid() || dst.is_empty() {
        return Err(Status::INVALID_ARGS);
    }
    let want = dst.len().min(READ_DIRENTS_CHUNK_BYTES);
    let txid = send_read_dirents_request(dir, txid_counter, want)?;
    let pending = PendingCall::new(txid, DIRECTORY_READ_DIRENTS_ORDINAL, false);
    let mut resp_buf = AlignedBuf::<READ_DIRENTS_REPLY_BUF_BYTES>::uninit();
    let resp_slice = resp_buf.as_zeroed_mut();
    let mut handles: [HandleInfo; 0] = [];
    let mut len = ReplyLen::ZERO;
    wait_for_reply_may_discard_into(dir, &pending, deadline, resp_slice, &mut handles, &mut len)?;
    decode_dirents_reply_into(resp_slice, len, dst, out_len)
}

/// Issue one non-blocking `fuchsia.io/Directory.ReadDirents` RPC on borrowed
/// `dir` (allocating a monotonic userspace `txid` via `txid_counter`, zero
/// `zx_channel_call`, zero handle duplication), discarding oversized or
/// handle-carrying replies so `dir` cannot be wedged, copying up to
/// `min(dst.len(), 512)` packed dirent bytes into `dst`, and returning the byte
/// count (`0` indicates end-of-directory).
#[inline(always)]
pub fn read_dirents_chunk(
    dir: &Channel,
    txid_counter: &mut u32,
    deadline: ZxTime,
    dst: &mut [u8],
) -> Result<usize, Status> {
    let mut n: usize = 0;
    read_dirents_chunk_into(dir, txid_counter, deadline, dst, &mut n)?;
    Ok(n)
}
