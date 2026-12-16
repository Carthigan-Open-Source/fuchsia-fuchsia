// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! RAII [`File`] combining an optional `vx_zx::Stream` fast path with generated
//! `fidl_fuchsia_io::FileAsyncProxy` RPCs and strict `stream`-before-`channel`
//! drop ordering per `sdk/fidl/fuchsia.io/file.fidl`.

use core::mem::{ManuallyDrop, align_of, offset_of, size_of};

use fidl_fuchsia_io::{
    FILE_READ_AT_RESPONSE_INLINE_BYTES, FILE_READ_RESPONSE_INLINE_BYTES,
    FILE_WRITE_AT_REQUEST_INLINE_BYTES, FILE_WRITE_REQUEST_INLINE_BYTES, FileAsyncProxy,
    SeekOrigin,
};
use vx_core::slice::copy_into;
use vx_fidl_async_client::AlignedBuf;
use vx_fidl_wire::FIDL_VECTOR_HEADER_SIZE;
use vx_zx::sys::{ZxHandle, ZxTime};
use vx_zx::{Channel, Status, Stream};

use crate::stream::ZxStreamOps;

/// Per-RPC fallback chunk cap (`512` bytes, strictly `<= MAX_TRANSFER_SIZE`)
/// so stack frames stay well below `1 KiB` on compact stacks.
const FIDL_IO_CHUNK_BYTES: usize = 512;

/// Response buffer for `File.Read` (header + result union + OOL vector header + chunk).
const FIDL_READ_RESP_BYTES: usize =
    FILE_READ_RESPONSE_INLINE_BYTES + FIDL_VECTOR_HEADER_SIZE + FIDL_IO_CHUNK_BYTES;

/// Response buffer for `File.ReadAt` (header + result union + OOL vector header + chunk).
const FIDL_READ_AT_RESP_BYTES: usize =
    FILE_READ_AT_RESPONSE_INLINE_BYTES + FIDL_VECTOR_HEADER_SIZE + FIDL_IO_CHUNK_BYTES;

/// Request buffer for `File.Write` (inline request + chunk bytes).
const FIDL_WRITE_REQ_BYTES: usize = FILE_WRITE_REQUEST_INLINE_BYTES + FIDL_IO_CHUNK_BYTES;

/// Request buffer for `File.WriteAt` (inline request + chunk bytes).
const FIDL_WRITE_AT_REQ_BYTES: usize = FILE_WRITE_AT_REQUEST_INLINE_BYTES + FIDL_IO_CHUNK_BYTES;

/// RAII opened Fuchsia file holding `(stream, channel: FileAsyncProxy)`.
///
/// Mirrors `sdk/lib/zxio/remote.cc`: append mode is enforced directly by the
/// kernel `zx::Stream` or remote `fuchsia.io/File` server rather than cached in
/// a client-side boolean.
///
/// # Drop Ordering Invariant (`sdk/fidl/fuchsia.io/file.fidl`)
///
/// Per `fuchsia.io/FileInfo.stream`, clients **must** close `stream` before
/// closing the underlying `File` `channel` so the server observes the stream
/// close before tearing down the connection. Field declaration order
/// (`stream` before `channel`) and `#[curry::opaque]`'s generated [`Drop`]
/// mechanically enforce `stream`-before-`channel` closing on every exit path.
#[curry::opaque(align = 4)]
#[repr(C)]
pub struct File {
    /// Declared FIRST so `#[curry::opaque]`'s generated [`Drop`] closes
    /// `stream` strictly BEFORE `channel` per `sdk/fidl/fuchsia.io/file.fidl`
    /// (`Stream::invalid()` when absent).
    #[owned]
    stream: Stream,
    /// Underlying `fuchsia.io/File` proxy kept alive for the lifetime of `stream`
    /// and used as fallback when `stream` is invalid.
    #[owned]
    channel: FileAsyncProxy,
}

const _: () = assert!(size_of::<File>() == 12);
const _: () = assert!(align_of::<File>() == 4);
const _: () = assert!(offset_of!(File, stream) == 0);
const _: () = assert!(offset_of!(File, channel) == 4);

impl Default for File {
    #[inline(always)]
    fn default() -> Self {
        Self::EMPTY
    }
}

impl File {
    /// Empty sentinel (`Stream::invalid()`, `Channel::invalid()`; dropping is a no-op).
    const EMPTY: Self =
        Self::from_parts(FileAsyncProxy::new(Channel::invalid()), Stream::invalid());

    /// Construct an empty closed [`File`] sentinel.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self::EMPTY
    }

    /// Reset `self` to the empty sentinel state in place, closing any
    /// previously held handles in strict `stream`-before-`channel` order via [`Drop`].
    #[curry::verified]
    pub fn init_empty(&mut self) {
        *self = Self::EMPTY;
    }

    /// Construct a [`File`] from its opened `channel` and optional fast-path
    /// `stream` (`Stream::invalid()` when absent).
    #[inline(always)]
    pub(crate) const fn from_parts(channel: FileAsyncProxy, stream: Stream) -> Self {
        Self { stream: ManuallyDrop::new(stream), channel: ManuallyDrop::new(channel) }
    }

    /// Return `true` iff this file has a kernel `zx::Stream` handle.
    #[curry::verified]
    pub fn has_stream(&self) -> bool {
        !self.stream.is_invalid()
    }

    /// Borrow the underlying `fuchsia.io/File` [`Channel`].
    #[curry::verified]
    pub fn channel(&self) -> &Channel {
        self.channel.channel()
    }

    /// Borrow the optional fast-path [`Stream`] handle.
    #[curry::verified]
    pub fn stream(&self) -> Option<&Stream> {
        if self.stream.is_invalid() { None } else { Some(&*self.stream) }
    }

    /// Return the raw Zircon handle of the underlying `fuchsia.io/File` channel
    /// by value without exposing an interior pointer into `self`.
    #[curry::verified]
    pub fn channel_handle(&self) -> Option<ZxHandle> {
        let ch = self.channel.channel();
        if ch.is_invalid() { None } else { Some(ch.raw_handle()) }
    }

    /// Return the raw Zircon handle of the optional fast-path `zx::Stream` by
    /// value without exposing an interior pointer into `self`.
    #[curry::verified]
    pub fn stream_handle(&self) -> Option<ZxHandle> {
        if self.stream.is_invalid() { None } else { Some(self.stream.raw_handle()) }
    }

    /// Read bytes at the current seek offset (`zx::Stream` fast path when
    /// `stream.is_some()`, falling back to generated `FileAsyncProxy`).
    ///
    /// Empty `dst` short-circuits immediately to `Ok(0)` without issuing a
    /// syscall or FIDL RPC (skipping handle validity and access-rights checks).
    #[inline(always)]
    pub fn read(&mut self, dst: &mut [u8], deadline: ZxTime) -> Result<usize, Status> {
        let mut n: usize = 0;
        self.read_fast_or_fidl_into(dst, deadline, &mut n)?;
        Ok(n)
    }

    /// Read bytes at explicit `offset` (`zx::Stream` fast path when
    /// `stream.is_some()`, falling back to generated `FileAsyncProxy`).
    ///
    /// Empty `dst` short-circuits immediately to `Ok(0)` without issuing a
    /// syscall or FIDL RPC (skipping handle validity and access-rights checks).
    #[inline(always)]
    pub fn read_at(
        &mut self,
        offset: u64,
        dst: &mut [u8],
        deadline: ZxTime,
    ) -> Result<usize, Status> {
        let mut n: usize = 0;
        self.read_at_fast_or_fidl_into(offset, dst, deadline, &mut n)?;
        Ok(n)
    }

    /// Write bytes at the current seek offset (`zx::Stream` fast path when
    /// `stream.is_some()`, falling back to generated `FileAsyncProxy`).
    ///
    /// Empty `data` short-circuits immediately to `Ok(0)` without issuing a
    /// syscall or FIDL RPC (skipping handle validity, access-rights, and append
    /// seek-offset updates).
    #[inline(always)]
    pub fn write(&mut self, data: &[u8], deadline: ZxTime) -> Result<usize, Status> {
        let mut n: usize = 0;
        self.write_fast_or_fidl_into(data, deadline, &mut n)?;
        Ok(n)
    }

    /// Write bytes at explicit `offset` (`zx::Stream` fast path when
    /// `stream.is_some()`, falling back to generated `FileAsyncProxy`).
    ///
    /// Empty `data` short-circuits immediately to `Ok(0)` without issuing a
    /// syscall or FIDL RPC (skipping handle validity and access-rights checks).
    #[inline(always)]
    pub fn write_at(
        &mut self,
        offset: u64,
        data: &[u8],
        deadline: ZxTime,
    ) -> Result<usize, Status> {
        let mut n: usize = 0;
        self.write_at_fast_or_fidl_into(offset, data, deadline, &mut n)?;
        Ok(n)
    }

    /// Update the file's seek offset (`zx::Stream` fast path when
    /// `stream.is_some()`, falling back to generated `FileAsyncProxy`).
    #[inline(always)]
    pub fn seek(
        &mut self,
        origin: SeekOrigin,
        offset: i64,
        deadline: ZxTime,
    ) -> Result<u64, Status> {
        let mut pos: u64 = 0;
        self.seek_fast_or_fidl_into(origin, offset, deadline, &mut pos)?;
        Ok(pos)
    }

    /// Bounded read loop: fills `dst` until EOF (`0`-byte read) or `dst` is full,
    /// returning total bytes read (`<= dst.len()`).
    #[inline(always)]
    pub fn read_to_buf(&mut self, dst: &mut [u8], deadline: ZxTime) -> Result<usize, Status> {
        let mut total: usize = 0;
        self.read_to_buf_into(dst, deadline, &mut total)?;
        Ok(total)
    }

    /// Exact-bounded read: reads the complete file into `dst`, returning
    /// `Err(Status::BUFFER_TOO_SMALL)` if the file contains more than `dst.len()`
    /// bytes (no silent truncation).
    #[inline(always)]
    pub fn read_bounded_to_buf(
        &mut self,
        dst: &mut [u8],
        deadline: ZxTime,
    ) -> Result<usize, Status> {
        let mut total: usize = 0;
        self.read_bounded_to_buf_into(dst, deadline, &mut total)?;
        Ok(total)
    }

    /// Write every byte of `data` in sequence until complete (returning
    /// `Err(Status::IO)` if the underlying stream/file makes 0-byte progress).
    #[inline(always)]
    pub fn write_all(&mut self, data: &[u8], deadline: ZxTime) -> Result<(), Status> {
        let mut written: usize = 0;
        self.write_all_into(data, deadline, &mut written)
    }

    #[curry::verified]
    fn read_fast_or_fidl_into(
        &mut self,
        dst: &mut [u8],
        deadline: ZxTime,
        out_len: &mut usize,
    ) -> Result<(), Status> {
        if !self.stream.is_invalid() {
            return ZxStreamOps::read_stream_into(&*self.stream, dst, out_len);
        }
        *out_len = 0;
        if dst.is_empty() {
            return Ok(());
        }
        let want = dst.len().min(FIDL_IO_CHUNK_BYTES);
        let mut resp_buf = AlignedBuf::<FIDL_READ_RESP_BYTES>::uninit();
        let data =
            self.channel.read_with_deadline(want as u64, resp_buf.as_zeroed_mut(), deadline)??;
        *out_len = copy_into(data, dst).ok_or(Status::BUFFER_TOO_SMALL)?;
        Ok(())
    }

    #[curry::verified]
    fn read_at_fast_or_fidl_into(
        &mut self,
        offset: u64,
        dst: &mut [u8],
        deadline: ZxTime,
        out_len: &mut usize,
    ) -> Result<(), Status> {
        if !self.stream.is_invalid() {
            return ZxStreamOps::read_stream_at_into(&*self.stream, offset, dst, out_len);
        }
        *out_len = 0;
        if dst.is_empty() {
            return Ok(());
        }
        let want = dst.len().min(FIDL_IO_CHUNK_BYTES);
        let mut resp_buf = AlignedBuf::<FIDL_READ_AT_RESP_BYTES>::uninit();
        let data = self.channel.read_at_with_deadline(
            want as u64,
            offset,
            resp_buf.as_zeroed_mut(),
            deadline,
        )??;
        *out_len = copy_into(data, dst).ok_or(Status::BUFFER_TOO_SMALL)?;
        Ok(())
    }

    #[curry::verified]
    fn write_fast_or_fidl_into(
        &mut self,
        data: &[u8],
        deadline: ZxTime,
        out_len: &mut usize,
    ) -> Result<(), Status> {
        if !self.stream.is_invalid() {
            return ZxStreamOps::write_stream_into(&*self.stream, data, out_len);
        }
        *out_len = 0;
        if data.is_empty() {
            return Ok(());
        }
        let chunk_len = data.len().min(FIDL_IO_CHUNK_BYTES);
        let chunk = data.get(..chunk_len).ok_or(Status::INVALID_ARGS)?;
        let mut req_buf = AlignedBuf::<FIDL_WRITE_REQ_BYTES>::uninit();
        let actual =
            self.channel.write_with_deadline(chunk, req_buf.as_zeroed_mut(), deadline)??;
        *out_len = (actual as usize).min(chunk_len);
        Ok(())
    }

    #[curry::verified]
    fn write_at_fast_or_fidl_into(
        &mut self,
        offset: u64,
        data: &[u8],
        deadline: ZxTime,
        out_len: &mut usize,
    ) -> Result<(), Status> {
        if !self.stream.is_invalid() {
            return ZxStreamOps::write_stream_at_into(&*self.stream, offset, data, out_len);
        }
        *out_len = 0;
        if data.is_empty() {
            return Ok(());
        }
        let chunk_len = data.len().min(FIDL_IO_CHUNK_BYTES);
        let chunk = data.get(..chunk_len).ok_or(Status::INVALID_ARGS)?;
        let mut req_buf = AlignedBuf::<FIDL_WRITE_AT_REQ_BYTES>::uninit();
        let actual = self.channel.write_at_with_deadline(
            chunk,
            offset,
            req_buf.as_zeroed_mut(),
            deadline,
        )??;
        *out_len = (actual as usize).min(chunk_len);
        Ok(())
    }

    #[curry::verified]
    fn seek_fast_or_fidl_into(
        &mut self,
        origin: SeekOrigin,
        offset: i64,
        deadline: ZxTime,
        out_offset: &mut u64,
    ) -> Result<(), Status> {
        if !self.stream.is_invalid() {
            return ZxStreamOps::seek_stream_into(&*self.stream, origin, offset, out_offset);
        }
        *out_offset = 0;
        *out_offset = self.channel.seek_with_deadline(origin, offset, deadline)??;
        Ok(())
    }

    #[curry::verified]
    pub(crate) fn read_to_buf_into(
        &mut self,
        dst: &mut [u8],
        deadline: ZxTime,
        out_len: &mut usize,
    ) -> Result<(), Status> {
        let mut total: usize = 0;
        while total < dst.len() {
            let Some(rem) = dst.get_mut(total..) else {
                break;
            };
            let mut n: usize = 0;
            self.read_fast_or_fidl_into(rem, deadline, &mut n)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n);
        }
        *out_len = total;
        Ok(())
    }

    #[curry::verified]
    pub(crate) fn read_bounded_to_buf_into(
        &mut self,
        dst: &mut [u8],
        deadline: ZxTime,
        out_len: &mut usize,
    ) -> Result<(), Status> {
        *out_len = 0;
        self.read_to_buf_into(dst, deadline, out_len)?;
        if *out_len == dst.len() {
            let mut extra = [0u8; 1];
            let mut extra_n: usize = 0;
            self.read_fast_or_fidl_into(&mut extra, deadline, &mut extra_n)?;
            if extra_n > 0 {
                *out_len = 0;
                return Err(Status::BUFFER_TOO_SMALL);
            }
        }
        Ok(())
    }

    #[curry::verified]
    pub(crate) fn write_all_into(
        &mut self,
        data: &[u8],
        deadline: ZxTime,
        out_written: &mut usize,
    ) -> Result<(), Status> {
        let mut total: usize = 0;
        while total < data.len() {
            let Some(rem) = data.get(total..) else {
                break;
            };
            let mut n: usize = 0;
            self.write_fast_or_fidl_into(rem, deadline, &mut n)?;
            if n == 0 {
                *out_written = total;
                return Err(Status::IO);
            }
            total = total.saturating_add(n);
        }
        *out_written = total;
        Ok(())
    }
}
