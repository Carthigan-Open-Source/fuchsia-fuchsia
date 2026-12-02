// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `#![no_std]` table-driven FIDL v2 wire-format validator (`vx_fidl_walk`).
//!
//! Validates FIDL v2 payloads and transactional messages against a compact,
//! relocation-free `&[u32]` coding table (emitted in `.rodata` per FIDL library)
//! matching the FIDL wire specifications in `//sdk/vx/specs/fidl/wire/`:
//! - Transactional headers (magic, v2 flag, strict/flexible dynamic flags, ordinal,
//!   one-way vs two-way `txid`, empty or non-empty body)
//! - Primitives (`bool`, integer/float scalars), strict enums (1/2/4/8B), strict bits
//! - Structs with gap and tail zero-padding checks
//! - Bounded optional/required UTF-8 strings, trivial and non-trivial vectors, arrays
//! - Tables (sparse zero-envelope skipping, known inline/OOL envelopes, unknown envelopes)
//! - Strict and flexible unions (required and optional, inline/OOL/unknown envelopes)
//! - Boxes (`box<T>` / optional out-of-line structs)
//! - Handles (presence, subtype, rights, count, and depth-first order) over `&[vx_zx::HandleInfo]`
//! - Bounded recursion depth (FIDL max out-of-line depth = 32) with an explicit
//!   fixed-size frame stack (zero recursion, zero dynamic allocation, zero `memset`/`memcpy`).
//!
//! `#![deny(unsafe_code)]` is enforced crate-wide; the only `#[allow(unsafe_code)]`
//! island is `WalkStack` (`stack.rs`) for `MaybeUninit<Frame>` storage.
//!
//! Every `#[curry::verified]` helper is shaped to ≤ 80 AArch64 instructions
//! (`HOT = 0`, `WARN = 0`, `GENERIC = 0`, `SRET(x8) = 0`) and 100% Tier A under `curry lift`.
#![no_std]
#![deny(unsafe_code)]

mod compound;
mod driver;
mod envelope;
mod format;
mod leaf;
mod stack;

pub use driver::{validate, validate_transactional};
pub use format::{
    FLAG_FLEXIBLE, FLAG_NULLABLE, MAX_OOL_DEPTH, OP_ARRAY, OP_BOOL, OP_BOX, OP_HANDLE,
    OP_STRICT_BITS, OP_STRICT_ENUM32, OP_STRICT_ENUM64, OP_STRING, OP_STRUCT, OP_TABLE, OP_TRIVIAL,
    OP_TRIVIAL_VECTOR, OP_UNION, OP_VECTOR, STRUCT_OP_PAD_BIT, TYPE_UNKNOWN, ZX_RIGHT_SAME_RIGHTS,
    struct_pad_op, type_header,
};
