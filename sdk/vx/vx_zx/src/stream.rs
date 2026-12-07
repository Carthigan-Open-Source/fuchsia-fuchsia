// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon Stream object (`ZX_OBJ_TYPE_STREAM`), mirroring upstream
//! `sdk/rust/zx/src/stream.rs`.

use vx_sys::{
    ZX_HANDLE_INVALID, ZX_STREAM_APPEND, ZX_STREAM_MODE_APPEND, ZX_STREAM_MODE_READ,
    ZX_STREAM_MODE_WRITE, ZX_STREAM_SEEK_ORIGIN_CURRENT, ZX_STREAM_SEEK_ORIGIN_END,
    ZX_STREAM_SEEK_ORIGIN_START, ZxHandle, ZxIovec, ZxOff, ZxStreamSeekOrigin, zx_stream_create,
    zx_stream_readv, zx_stream_readv_at, zx_stream_seek, zx_stream_writev, zx_stream_writev_at,
};

use crate::bitflags::impl_bitflags;
use crate::handle::impl_handle_based;
use crate::rights::Rights;
use crate::status::Status;
use crate::vmo::Vmo;

/// Stream creation options (`ZX_STREAM_MODE_*`), mirroring `zx::StreamOptions`.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct StreamOptions(u32);

impl StreamOptions {
    pub const EMPTY: Self = Self(0);
    pub const MODE_READ: Self = Self(ZX_STREAM_MODE_READ);
    pub const MODE_WRITE: Self = Self(ZX_STREAM_MODE_WRITE);
    pub const MODE_APPEND: Self = Self(ZX_STREAM_MODE_APPEND);

    const ALL_BITS: u32 = ZX_STREAM_MODE_READ | ZX_STREAM_MODE_WRITE | ZX_STREAM_MODE_APPEND;
}

impl_bitflags!(StreamOptions, u32, EMPTY, Self::ALL_BITS);

/// Stream write options (`ZX_STREAM_APPEND`), mirroring `zx::StreamWriteOptions`.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct StreamWriteOptions(u32);

impl StreamWriteOptions {
    pub const EMPTY: Self = Self(0);
    pub const APPEND: Self = Self(ZX_STREAM_APPEND);

    const ALL_BITS: u32 = ZX_STREAM_APPEND;
}

impl_bitflags!(StreamWriteOptions, u32, EMPTY, Self::ALL_BITS);

/// Seek origin and signed/unsigned offset for [`Stream::seek`].
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub enum SeekFrom {
    Start(u64),
    Current(i64),
    End(i64),
}

impl_handle_based!(
    /// Owned RAII handle to a Zircon Stream (`ZX_OBJ_TYPE_STREAM`).
    Stream
);

impl Stream {
    /// Create a new stream backed by `vmo` with `options` and initial `seek` offset
    /// via `zx_stream_create`.
    #[inline(always)]
    pub fn create(options: StreamOptions, vmo: &Vmo, seek: ZxOff) -> Result<Stream, Status> {
        let mut out: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `vmo` is a borrowed handle and `out` is a valid writable out-pointer.
        let st = unsafe {
            zx_stream_create(options.bits(), vmo.raw_handle(), seek, &mut out as *mut ZxHandle)
        };
        Status::ok(st)?;
        // SAFETY: `zx_stream_create` returned `ZX_OK`, transferring sole ownership of `out`.
        Ok(unsafe { Stream::from_raw(out) })
    }

    /// Read bytes into `vectors` from the current seek offset via `zx_stream_readv`,
    /// advancing the stream's seek offset by the number of bytes read.
    ///
    /// # Safety
    ///
    /// Every non-empty entry in `vectors` must point to a valid writable buffer of at least
    /// `capacity` bytes for the duration of the syscall.
    #[inline(always)]
    pub unsafe fn readv_raw(&self, vectors: &mut [ZxIovec]) -> Result<usize, Status> {
        let mut actual: usize = 0;
        // SAFETY: Caller guarantees each iovec buffer is writable; `vectors.as_mut_ptr()` is
        // non-null and `actual` is a valid writable out-pointer.
        let st = unsafe {
            zx_stream_readv(
                self.raw_handle(),
                0,
                vectors.as_mut_ptr(),
                vectors.len(),
                &mut actual as *mut usize,
            )
        };
        Status::ok(st)?;
        Ok(actual)
    }

    /// Read bytes into `vectors` at `offset` via `zx_stream_readv_at` without modifying
    /// the stream's seek offset.
    ///
    /// # Safety
    ///
    /// Every non-empty entry in `vectors` must point to a valid writable buffer of at least
    /// `capacity` bytes for the duration of the syscall.
    #[inline(always)]
    pub unsafe fn readv_at_raw(
        &self,
        offset: ZxOff,
        vectors: &mut [ZxIovec],
    ) -> Result<usize, Status> {
        let mut actual: usize = 0;
        // SAFETY: Caller guarantees each iovec buffer is writable; `vectors.as_mut_ptr()` is
        // non-null and `actual` is a valid writable out-pointer.
        let st = unsafe {
            zx_stream_readv_at(
                self.raw_handle(),
                0,
                offset,
                vectors.as_mut_ptr(),
                vectors.len(),
                &mut actual as *mut usize,
            )
        };
        Status::ok(st)?;
        Ok(actual)
    }

    /// Read bytes into `buf` from the current seek offset via `zx_stream_readv`.
    #[inline(always)]
    pub fn read(&self, buf: &mut [u8]) -> Result<usize, Status> {
        let mut iov = [ZxIovec { buffer: buf.as_mut_ptr() as *const u8, capacity: buf.len() }];
        // SAFETY: `buf` is uniquely borrowed and writable for `buf.len()` bytes.
        unsafe { self.readv_raw(&mut iov) }
    }

    /// Read bytes into `buf` at `offset` via `zx_stream_readv_at`.
    #[inline(always)]
    pub fn read_at(&self, offset: ZxOff, buf: &mut [u8]) -> Result<usize, Status> {
        let mut iov = [ZxIovec { buffer: buf.as_mut_ptr() as *const u8, capacity: buf.len() }];
        // SAFETY: `buf` is uniquely borrowed and writable for `buf.len()` bytes.
        unsafe { self.readv_at_raw(offset, &mut iov) }
    }

    /// Write bytes from `vectors` via `zx_stream_writev`.
    ///
    /// # Safety
    ///
    /// Every non-empty entry in `vectors` must point to a valid readable buffer of at least
    /// `capacity` bytes for the duration of the syscall.
    #[inline(always)]
    pub unsafe fn writev_raw(
        &self,
        options: StreamWriteOptions,
        vectors: &[ZxIovec],
    ) -> Result<usize, Status> {
        let mut actual: usize = 0;
        // SAFETY: Caller guarantees each iovec buffer is readable; `vectors.as_ptr()` is
        // non-null and `actual` is a valid writable out-pointer.
        let st = unsafe {
            zx_stream_writev(
                self.raw_handle(),
                options.bits(),
                vectors.as_ptr(),
                vectors.len(),
                &mut actual as *mut usize,
            )
        };
        Status::ok(st)?;
        Ok(actual)
    }

    /// Write bytes from `vectors` at `offset` via `zx_stream_writev_at`.
    ///
    /// # Safety
    ///
    /// Every non-empty entry in `vectors` must point to a valid readable buffer of at least
    /// `capacity` bytes for the duration of the syscall.
    #[inline(always)]
    pub unsafe fn writev_at_raw(
        &self,
        offset: ZxOff,
        vectors: &[ZxIovec],
    ) -> Result<usize, Status> {
        let mut actual: usize = 0;
        // SAFETY: Caller guarantees each iovec buffer is readable; `vectors.as_ptr()` is
        // non-null and `actual` is a valid writable out-pointer.
        let st = unsafe {
            zx_stream_writev_at(
                self.raw_handle(),
                0,
                offset,
                vectors.as_ptr(),
                vectors.len(),
                &mut actual as *mut usize,
            )
        };
        Status::ok(st)?;
        Ok(actual)
    }

    /// Write `data` to the stream at the current seek offset (or append if `options` has
    /// [`StreamWriteOptions::APPEND`]) via `zx_stream_writev`.
    #[inline(always)]
    pub fn write(&self, options: StreamWriteOptions, data: &[u8]) -> Result<usize, Status> {
        let iov = [ZxIovec { buffer: data.as_ptr(), capacity: data.len() }];
        // SAFETY: `data` is borrowed and readable for `data.len()` bytes.
        unsafe { self.writev_raw(options, &iov) }
    }

    /// Write `data` to the stream at `offset` via `zx_stream_writev_at`.
    #[inline(always)]
    pub fn write_at(&self, offset: ZxOff, data: &[u8]) -> Result<usize, Status> {
        let iov = [ZxIovec { buffer: data.as_ptr(), capacity: data.len() }];
        // SAFETY: `data` is borrowed and readable for `data.len()` bytes.
        unsafe { self.writev_at_raw(offset, &iov) }
    }

    /// Update the stream's seek offset via `zx_stream_seek`, returning the new offset.
    #[inline(always)]
    pub fn seek(&self, pos: SeekFrom) -> Result<ZxOff, Status> {
        let (whence, offset): (ZxStreamSeekOrigin, i64) = match pos {
            SeekFrom::Start(off) => {
                if off > i64::MAX as u64 {
                    return Err(Status::OUT_OF_RANGE);
                }
                (ZX_STREAM_SEEK_ORIGIN_START, off as i64)
            }
            SeekFrom::Current(off) => (ZX_STREAM_SEEK_ORIGIN_CURRENT, off),
            SeekFrom::End(off) => (ZX_STREAM_SEEK_ORIGIN_END, off),
        };
        let mut out_seek: ZxOff = 0;
        // SAFETY: `self` is a borrowed handle and `out_seek` is a valid writable out-pointer.
        let st = unsafe {
            zx_stream_seek(self.raw_handle(), whence, offset, &mut out_seek as *mut ZxOff)
        };
        Status::ok(st)?;
        Ok(out_seek)
    }

    /// Duplicate this stream handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Stream, Status> {
        self.0.duplicate(rights).map(Stream)
    }
}
