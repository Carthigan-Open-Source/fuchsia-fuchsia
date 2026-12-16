// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Standardized `fuchsia.inspect.Health` node helper (`STARTING_UP` / `OK` /
//! `UNHEALTHY`), matching upstream `src/lib/diagnostics/inspect/rust/src/health.rs`.
#![forbid(unsafe_code)]

use core::mem::{align_of, offset_of, size_of};
use core::num::NonZeroU32;

use vx_zx::{Status, Vmo};

use crate::alloc::{InspectState, init_buffer_into};
use crate::format::{BufferPropertyId, NodeId};
use crate::props::{create_int, create_node, create_string, remove_buffer_property, set_string};
use crate::vmo::create_vmo_from_buffer;

/// Canonical node name under root for component health.
pub(crate) const FUCHSIA_INSPECT_HEALTH: &str = "fuchsia.inspect.Health";
/// Property key for current health status string.
pub(crate) const HEALTH_STATUS_KEY: &str = "status";
/// Property key for unhealthy diagnostic message string.
pub(crate) const HEALTH_MESSAGE_KEY: &str = "message";
/// Property key for start timestamp (`i64` nanoseconds).
pub(crate) const HEALTH_START_TIMESTAMP_KEY: &str = "start_timestamp_nanos";

/// Standardized Fuchsia Inspect health states.
#[curry::stable]
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub enum HealthStatus {
    StartingUp = 0,
    Ok = 1,
    Unhealthy = 2,
}

impl HealthStatus {
    /// Return the canonical Fuchsia Inspect string representation.
    #[inline(always)]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StartingUp => "STARTING_UP",
            Self::Ok => "OK",
            Self::Unhealthy => "UNHEALTHY",
        }
    }
}

/// Handle to a `fuchsia.inspect.Health` subtree inside a 4 KiB Inspect buffer.
#[curry::opaque(align = 4)]
#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub struct HealthNode {
    /// `NODE_VALUE` index for `"fuchsia.inspect.Health"`.
    node: NodeId,
    /// `BUFFER_VALUE` index for `"status"`.
    status: BufferPropertyId,
    /// Optional `BUFFER_VALUE` index for `"message"` (`None` when healthy/starting).
    message: Option<BufferPropertyId>,
}

const _: () = assert!(size_of::<HealthNode>() == 12);
const _: () = assert!(align_of::<HealthNode>() == 4);
const _: () = assert!(offset_of!(HealthNode, node) == 0);
const _: () = assert!(offset_of!(HealthNode, status) == 4);
const _: () = assert!(offset_of!(HealthNode, message) == 8);

impl HealthNode {
    /// Placeholder sentinel for crate-internal out-parameter construction.
    pub(crate) const PLACEHOLDER: Self =
        Self { node: NodeId::ROOT, status: BufferPropertyId(NonZeroU32::MIN), message: None };

    /// Return the [`NodeId`] of the `"fuchsia.inspect.Health"` node.
    #[curry::verified]
    pub const fn node(&self) -> NodeId {
        self.node
    }

    /// Install `"fuchsia.inspect.Health"` under `parent` initialized to
    /// `STARTING_UP` with `start_timestamp_nanos`.
    ///
    /// On error (e.g., `Status::NO_MEMORY` mid-creation), any already-created
    /// child blocks remain in `state`/`buf` (callers typically discard or
    /// reinitialize the 4 KiB buffer) and `out` is left unchanged.
    #[curry::verified]
    pub fn create_into(
        state: &mut InspectState,
        buf: &mut [u8],
        parent: NodeId,
        start_timestamp_nanos: i64,
        out: &mut Self,
    ) -> Result<(), Status> {
        let node = create_node(state, buf, parent, FUCHSIA_INSPECT_HEALTH)?;
        let _ = create_int(state, buf, node, HEALTH_START_TIMESTAMP_KEY, start_timestamp_nanos)?;
        let status =
            create_string(state, buf, node, HEALTH_STATUS_KEY, HealthStatus::StartingUp.as_str())?;
        *out = Self { node, status, message: None };
        Ok(())
    }

    /// Install `"fuchsia.inspect.Health"` under `parent` initialized to
    /// `STARTING_UP` with `start_timestamp_nanos` and return the [`HealthNode`].
    #[curry::verified]
    pub fn create(
        state: &mut InspectState,
        buf: &mut [u8],
        parent: NodeId,
        start_timestamp_nanos: i64,
    ) -> Result<Self, Status> {
        let mut h = Self::PLACEHOLDER;
        Self::create_into(state, buf, parent, start_timestamp_nanos, &mut h)?;
        Ok(h)
    }

    /// Transition health to `STARTING_UP` and remove any `"message"` property.
    #[curry::verified]
    pub fn set_starting_up(
        &mut self,
        state: &mut InspectState,
        buf: &mut [u8],
    ) -> Result<(), Status> {
        set_string(state, buf, self.status, HealthStatus::StartingUp.as_str())?;
        self.clear_message(state, buf)
    }

    /// Transition health to `OK` and remove any `"message"` property.
    #[curry::verified]
    pub fn set_ok(&mut self, state: &mut InspectState, buf: &mut [u8]) -> Result<(), Status> {
        set_string(state, buf, self.status, HealthStatus::Ok.as_str())?;
        self.clear_message(state, buf)
    }

    /// Transition health to `UNHEALTHY` with diagnostic `message`.
    ///
    /// Updates or creates `"message"` before switching `"status"` to
    /// `"UNHEALTHY"` so readers never observe `UNHEALTHY` without a message if
    /// allocation fails (rolling back a newly created `"message"` if writing
    /// `"status"` subsequently fails).
    #[curry::verified]
    pub fn set_unhealthy(
        &mut self,
        state: &mut InspectState,
        buf: &mut [u8],
        message: &str,
    ) -> Result<(), Status> {
        let created_prop = match self.message {
            Some(prop) => {
                set_string(state, buf, prop, message)?;
                None
            }
            None => Some(create_string(state, buf, self.node, HEALTH_MESSAGE_KEY, message)?),
        };
        if let Err(err) = set_string(state, buf, self.status, HealthStatus::Unhealthy.as_str()) {
            if let Some(prop) = created_prop {
                let _ = remove_buffer_property(state, buf, prop);
            }
            return Err(err);
        }
        if let Some(prop) = created_prop {
            self.message = Some(prop);
        }
        Ok(())
    }

    #[curry::verified]
    fn clear_message(&mut self, state: &mut InspectState, buf: &mut [u8]) -> Result<(), Status> {
        if let Some(prop) = self.message {
            remove_buffer_property(state, buf, prop)?;
            self.message = None;
        }
        Ok(())
    }
}

/// Populate caller-provided 4 KiB buffer `buf` with `fuchsia.inspect.Health`
/// initialized at `start_ns` and transitioned to `OK`.
#[curry::verified]
pub fn populate_health_ok_buf(buf: &mut [u8], start_ns: i64) -> Result<(), Status> {
    let mut state = InspectState::EMPTY;
    init_buffer_into(buf, &mut state)?;
    let mut health = HealthNode::PLACEHOLDER;
    HealthNode::create_into(&mut state, buf, NodeId::ROOT, start_ns, &mut health)?;
    health.set_ok(&mut state, buf)
}

/// Build a 4 KiB Inspect [`Vmo`] containing `fuchsia.inspect.Health = OK`
/// using caller-provided 4 KiB scratch buffer `buf`.
#[curry::verified]
pub fn build_health_vmo_with_buf(buf: &mut [u8], start_ns: i64) -> Result<Vmo, Status> {
    populate_health_ok_buf(buf, start_ns)?;
    create_vmo_from_buffer(buf)
}
