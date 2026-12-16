// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Generation-locked VMO synchronization and frozen-snapshot VMO creation for
//! 4 KiB Inspect buffers.
//!
//! Prevents torn reads by concurrent Inspect readers (`ffx inspect` /
//! Archivist) via two safe modes:
//! 1. [`sync_to_vmo`]: writes an **odd** generation count to VMO offset `8`
//!    first, updates bytes `[0..8)` and `[16..4096)` without touching offset `8`,
//!    and commits the strictly-next **even** generation count to offset `8` last.
//! 2. [`create_frozen_vmo_from_buffer`]: allocates a fresh immutable 4 KiB
//!    snapshot VMO with `generation_count = VMO_FROZEN` (`u64::MAX - 1`),
//!    matching upstream `TreeServerSendPreference::Frozen` / `DeepCopy`.
#![forbid(unsafe_code)]

use vx_zx::{Rights, Status, Vmo};

use crate::format::{
    HEADER_GENERATION_OFFSET, INSPECT_VMO_SIZE, VMO_FROZEN, read_u64_at, write_u64_at,
};

/// Read-only Zircon handle rights retained on Inspect VMOs exposed to readers
/// (such as Archivist via `fuchsia.inspect/Tree.GetContent`).
pub const READONLY_VMO_RIGHTS: Rights =
    Rights::BASIC.union(Rights::READ).union(Rights::MAP).union(Rights::GET_PROPERTY);

/// Atomically synchronize a consistent (even-generation) 4 KiB Inspect buffer
/// into a live shared Zircon [`Vmo`] using the Inspect generation-counter
/// protocol:
/// 1. Writes `odd = gen + 1` to VMO offset `8` (locks VMO against concurrent readers).
/// 2. Writes header word 0 (`buf[0..8]`) at offset `0` and body (`buf[16..4096]`)
///    at offset `16`, never overwriting VMO offset `8` mid-copy.
/// 3. Writes `next_even = gen + 2` to VMO offset `8` first and advances `buf`'s
///    generation to `next_even` only after that write succeeds.
///
/// Any reader racing with [`sync_to_vmo`] sees either an odd generation or
/// distinct even generations before and after its read, never a torn snapshot.
/// If a `vmo.write` fails mid-sync (after step 1), `vmo` retains the odd
/// generation until a subsequent [`sync_to_vmo`] succeeds.
#[curry::verified]
pub fn sync_to_vmo(buf: &mut [u8], vmo: &Vmo) -> Result<(), Status> {
    if buf.len() != INSPECT_VMO_SIZE {
        return Err(Status::INVALID_ARGS);
    }
    let gen0 = read_u64_at(buf, HEADER_GENERATION_OFFSET)?;
    if (gen0 & 1) != 0 {
        return Err(Status::BAD_STATE);
    }
    let odd = gen0.wrapping_add(1);
    let next_even = gen0.wrapping_add(2);
    let (Some(hdr0), Some(body)) = (buf.get(..8), buf.get(16..INSPECT_VMO_SIZE)) else {
        return Err(Status::INVALID_ARGS);
    };
    vmo.write(&odd.to_le_bytes(), HEADER_GENERATION_OFFSET as u64)?;
    vmo.write(hdr0, 0)?;
    vmo.write(body, 16)?;
    vmo.write(&next_even.to_le_bytes(), HEADER_GENERATION_OFFSET as u64)?;
    write_u64_at(buf, HEADER_GENERATION_OFFSET, next_even)
}

/// Allocate a fresh 4 KiB Zircon [`Vmo`], verify `buf` has an even generation
/// count, write `buf` into it, and set `ZX_PROP_VMO_CONTENT_SIZE = 4096`.
#[curry::verified]
pub fn create_vmo_from_buffer(buf: &[u8]) -> Result<Vmo, Status> {
    if buf.len() != INSPECT_VMO_SIZE {
        return Err(Status::INVALID_ARGS);
    }
    let gen0 = read_u64_at(buf, HEADER_GENERATION_OFFSET)?;
    if (gen0 & 1) != 0 {
        return Err(Status::BAD_STATE);
    }
    let vmo = Vmo::create(INSPECT_VMO_SIZE as u64)?;
    vmo.write(buf, 0)?;
    vmo.set_content_size(INSPECT_VMO_SIZE as u64)?;
    Ok(vmo)
}

/// Allocate a fresh read-only 4 KiB snapshot [`Vmo`] stamped with
/// `generation_count = VMO_FROZEN` and restricted to [`READONLY_VMO_RIGHTS`],
/// guaranteeing zero torn-read races and no write capability when served from
/// `fuchsia.inspect/Tree.GetContent`.
#[curry::verified]
pub fn create_frozen_vmo_from_buffer(buf: &[u8]) -> Result<Vmo, Status> {
    let vmo = create_vmo_from_buffer(buf)?;
    vmo.write(&VMO_FROZEN.to_le_bytes(), HEADER_GENERATION_OFFSET as u64)?;
    let ro = vmo.into_handle().replace(READONLY_VMO_RIGHTS)?;
    Ok(Vmo::from(ro))
}
