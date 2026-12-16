// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-4 `#![no_std]` compact 4 KiB Fuchsia Inspect VMO SDK crate
//! (`//sdk/vx/vx_inspect`), mirroring `//src/lib/diagnostics/inspect/rust`.
//!
//! 100% `#![forbid(unsafe_code)]`, zero heap allocation, zero FIDL dependency:
//! - `format`: Inspect VMO Format v2 constants, bitfields, and sealed typed IDs.
//! - `alloc`: 4 KiB buddy block allocator, generation-counter lock/unlock/freeze
//!   protocol, and `STRING_REFERENCE` / `EXTENT` storage.
//! - `props`: `NODE_VALUE`, `INT_VALUE`, `UINT_VALUE`, `BOOL_VALUE`, and
//!   `BUFFER_VALUE` property operations.
//! - `vmo`: Generation-locked atomic [`sync_to_vmo`] and immutable `VMO_FROZEN`
//!   snapshot creation ([`create_frozen_vmo_from_buffer`]).
//! - `health`: Standardized `fuchsia.inspect.Health` helper (`STARTING_UP` /
//!   `OK` / `UNHEALTHY`).
//!
//! For `InspectSink` publishing and `Tree` / `TreeNameIterator` FIDL serving,
//! see `//sdk/vx/vx_inspect_runtime`.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod alloc;
mod format;
mod health;
mod props;
mod vmo;

pub use alloc::{InspectState, init_buffer, init_buffer_into};
pub use format::{
    BoolPropertyId, BufferPropertyId, INSPECT_VMO_SIZE, IntPropertyId, NodeId, PropertyFormat,
    UintPropertyId,
};
pub use health::{HealthNode, HealthStatus, build_health_vmo_with_buf, populate_health_ok_buf};
pub use props::{
    create_bool, create_buffer_property, create_bytes, create_int, create_node, create_string,
    create_uint, remove_buffer_property, set_bool, set_buffer_property, set_int, set_string,
    set_uint,
};
pub use vmo::{
    READONLY_VMO_RIGHTS, create_frozen_vmo_from_buffer, create_vmo_from_buffer, sync_to_vmo,
};
