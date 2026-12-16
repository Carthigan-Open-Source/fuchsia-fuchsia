// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Safe `#![forbid(unsafe_code)]` verified `ZxStreamOps` helpers wired directly
//! over [`vx_zx::Stream`] (`zx_stream_{readv,readv_at,writev,writev_at,seek}`).

use fidl_fuchsia_io::SeekOrigin;
use vx_zx::{SeekFrom, Status, Stream, StreamWriteOptions};

/// Internal verified wrappers over [`vx_zx::Stream`] (`zx_stream_*`).
pub(crate) struct ZxStreamOps;

impl ZxStreamOps {
    #[curry::verified]
    pub(crate) fn read_stream_into(
        stream: &Stream,
        buf: &mut [u8],
        out_actual: &mut usize,
    ) -> Result<(), Status> {
        *out_actual = 0;
        if buf.is_empty() {
            return Ok(());
        }
        *out_actual = stream.read(buf)?;
        Ok(())
    }

    #[curry::verified]
    pub(crate) fn read_stream_at_into(
        stream: &Stream,
        offset: u64,
        buf: &mut [u8],
        out_actual: &mut usize,
    ) -> Result<(), Status> {
        *out_actual = 0;
        if buf.is_empty() {
            return Ok(());
        }
        *out_actual = stream.read_at(offset, buf)?;
        Ok(())
    }

    #[curry::verified]
    pub(crate) fn write_stream_into(
        stream: &Stream,
        data: &[u8],
        out_actual: &mut usize,
    ) -> Result<(), Status> {
        *out_actual = 0;
        if data.is_empty() {
            return Ok(());
        }
        *out_actual = stream.write(StreamWriteOptions::EMPTY, data)?;
        Ok(())
    }

    #[curry::verified]
    pub(crate) fn write_stream_at_into(
        stream: &Stream,
        offset: u64,
        data: &[u8],
        out_actual: &mut usize,
    ) -> Result<(), Status> {
        *out_actual = 0;
        if data.is_empty() {
            return Ok(());
        }
        *out_actual = stream.write_at(offset, data)?;
        Ok(())
    }

    #[curry::verified]
    pub(crate) fn seek_stream_into(
        stream: &Stream,
        origin: SeekOrigin,
        offset: i64,
        out_offset: &mut u64,
    ) -> Result<(), Status> {
        *out_offset = 0;
        let pos = match origin {
            SeekOrigin::Start => {
                let Ok(off) = u64::try_from(offset) else {
                    return Err(Status::INVALID_ARGS);
                };
                SeekFrom::Start(off)
            }
            SeekOrigin::Current => SeekFrom::Current(offset),
            SeekOrigin::End => SeekFrom::End(offset),
        };
        *out_offset = stream.seek(pos)?;
        Ok(())
    }
}
