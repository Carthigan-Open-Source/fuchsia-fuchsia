// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared `#![no_std]`, `#![forbid(unsafe_code)]` FIDL v2 typed view and
//! wire-encoding codec (`//sdk/vx/vx_fidl:vx_fidl_codec`).
//!
//! Hoists the schema-independent wire-reading, zero-copy vector view, and
//! bounds-checked encoding primitives once into the SDK so
//! `//tools/fidl/fidlgen_curry`-generated crates become thin `#[inline(always)]`
//! wrappers over pre-verified SDK contracts.
//!
//! Acyclic module layering (`align` ← `view` ← `enc` ← `vec_views`):
//! - [`align`]: 8-byte FIDL alignment (`pad8`).
//! - [`view`]: Bounds-checked little-endian wire readers (`u8_at`..`u64_at`,
//!   `bool_at`, `str_at`, `bytes_at`), `table_envelope`, `union_tag`,
//!   `VecView`, `DecodeCursor`, `EncodedView`, and [`view::WireScalar`].
//! - [`enc`]: Bounds-checked FIDL v2 wire encoders (`write_header`,
//!   `write_u8`..`write_u64`, `write_bytes`, `write_str`, `write_vec`,
//!   `write_u8_vec`..`write_opt_str_vec`, `write_handle`, envelope/union
//!   writers, `pad8`, `pad8_zero`, and `EncodeCursor`).
//! - [`vec_views`]: Zero-copy typed vector views (`BoolVec`, `ScalarVec`,
//!   `StringVec`, `OptStringVec`) and `WireScalar` primitive impls.
#![no_std]
#![forbid(unsafe_code)]

pub mod align;
pub mod enc;
pub mod vec_views;
pub mod view;
