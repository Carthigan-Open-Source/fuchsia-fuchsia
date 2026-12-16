// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-4 `#![no_std]` `#![forbid(unsafe_code)]` Fuchsia incoming service
//! client (`//sdk/vx/vx_component_client`), mirroring
//! `//src/lib/fuchsia-component/client`.
//!
//! Opens protocols in `/svc` via [`vx_fs::directory::open_entry`] (non-blocking
//! one-way `fuchsia.io/Directory.Open` with [`Flags::PROTOCOL_SERVICE`], zero
//! `zx_channel_call`, zero handle duplication) and retrieves `/svc` from
//! [`vx_runtime::take_namespace_dir`].
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use fidl_fuchsia_io::Flags;
use vx_fidl::endpoints::DiscoverableProtocolMarker;
use vx_fidl_async_client::{AsyncProtocolMarker, AsyncProxy};
use vx_fs::directory::open_entry;
use vx_runtime::take_namespace_dir;

pub use vx_fidl_async_client::{AsyncClient, create_async_proxy, into_async_proxy};
pub use vx_runtime::{HandleInfo, HandleType};
pub use vx_zx::sys::ZxHandle;
pub use vx_zx::{Channel, Handle, NullableHandle, Rights, Status};

/// Canonical incoming service namespace path retrieved from startup state.
pub const SVC_DIR: &str = "/svc";

/// Maximum protocol name byte length accepted by [`IncomingSvc::open_service`].
pub const OPEN_MAX_PROTO_LEN: usize = 128;

/// Owned RAII handle to a component's startup `/svc` incoming directory.
///
/// Opening a protocol via [`Self::open_service`], [`Self::connect_to_protocol`],
/// or [`Self::connect_to_named_protocol`] borrows `&self` so callers can open
/// multiple protocols before dropping `/svc`.
#[curry::stable(handle_leaf)]
#[repr(transparent)]
pub struct IncomingSvc(Channel);

impl Default for IncomingSvc {
    #[inline(always)]
    fn default() -> Self {
        Self::invalid()
    }
}

impl IncomingSvc {
    /// Construct an invalid sentinel `IncomingSvc` whose `Drop` is a no-op.
    #[inline(always)]
    pub const fn invalid() -> Self {
        Self(Channel::invalid())
    }

    /// Return `true` iff this handle is `ZX_HANDLE_INVALID`.
    #[inline(always)]
    pub fn is_invalid(&self) -> bool {
        self.0.is_invalid()
    }

    /// Borrow the underlying raw Zircon handle without transferring ownership.
    #[inline(always)]
    pub fn raw_handle(&self) -> ZxHandle {
        self.0.raw_handle()
    }

    /// Wrap an owned [`Channel`] representing the `/svc` directory.
    #[inline(always)]
    pub const fn from_channel(channel: Channel) -> Self {
        Self(channel)
    }

    /// Unwrap into the underlying owned [`Channel`].
    #[inline(always)]
    pub fn into_channel(self) -> Channel {
        self.0
    }

    /// Borrow the underlying [`Channel`].
    #[inline(always)]
    pub const fn as_channel(&self) -> &Channel {
        &self.0
    }

    /// Take ownership of the component's `/svc` directory channel from the
    /// startup namespace (`vx_runtime::take_namespace_dir("/svc")`).
    ///
    /// Returns `Err(Status::NOT_FOUND)` if `/svc` is absent or already taken.
    #[curry::verified]
    pub fn from_startup() -> Result<Self, Status> {
        let Some(chan) = take_namespace_dir(SVC_DIR) else {
            return Err(Status::NOT_FOUND);
        };
        Ok(Self::from_channel(chan))
    }

    /// Connect to protocol service `proto_name` inside `/svc` via non-blocking
    /// one-way `fuchsia.io/Directory.Open` (`Flags::PROTOCOL_SERVICE`).
    #[curry::verified]
    pub fn open_service(&self, proto_name: &str) -> Result<Channel, Status> {
        if proto_name.len() > OPEN_MAX_PROTO_LEN {
            return Err(Status::INVALID_ARGS);
        }
        open_entry(&self.0, proto_name, Flags::PROTOCOL_SERVICE)
    }

    /// Open discoverable FIDL protocol `P` inside `/svc` and wrap the resulting
    /// client [`Channel`] in its non-blocking `P::AsyncProxy`.
    #[inline(always)]
    pub fn connect_to_protocol<P: DiscoverableProtocolMarker + AsyncProtocolMarker>(
        &self,
    ) -> Result<P::AsyncProxy, Status> {
        let chan = self.open_service(P::PROTOCOL_NAME)?;
        Ok(P::AsyncProxy::from_channel(chan))
    }

    /// Open FIDL protocol `P` at explicit service name `proto_name` inside `/svc`
    /// and wrap the resulting client [`Channel`] in its non-blocking `P::AsyncProxy`.
    #[inline(always)]
    pub fn connect_to_named_protocol<P: AsyncProtocolMarker>(
        &self,
        proto_name: &str,
    ) -> Result<P::AsyncProxy, Status> {
        let chan = self.open_service(proto_name)?;
        Ok(P::AsyncProxy::from_channel(chan))
    }
}

/// One-shot helper: take `/svc` from startup state, open `proto_name` via
/// non-blocking `Directory.Open`, drop `/svc` immediately, and return the
/// client [`Channel`].
#[curry::verified]
pub fn open_service_from_startup(proto_name: &str) -> Result<Channel, Status> {
    let svc = IncomingSvc::from_startup()?;
    svc.open_service(proto_name)
}

/// One-shot helper: take `/svc` from startup state, connect to discoverable
/// FIDL protocol `P`, drop `/svc` immediately, and return `P::AsyncProxy`.
#[inline(always)]
pub fn connect_to_protocol<P: DiscoverableProtocolMarker + AsyncProtocolMarker>()
-> Result<P::AsyncProxy, Status> {
    let chan = open_service_from_startup(P::PROTOCOL_NAME)?;
    Ok(P::AsyncProxy::from_channel(chan))
}

/// One-shot helper: take `/svc` from startup state, connect to `proto_name`,
/// drop `/svc` immediately, and return `P::AsyncProxy`.
#[inline(always)]
pub fn connect_to_named_protocol<P: AsyncProtocolMarker>(
    proto_name: &str,
) -> Result<P::AsyncProxy, Status> {
    let chan = open_service_from_startup(proto_name)?;
    Ok(P::AsyncProxy::from_channel(chan))
}

/// Borrowed-directory helper: connect to discoverable FIDL protocol `P` on an
/// existing [`IncomingSvc`] without consuming `/svc`.
#[inline(always)]
pub fn connect_to_protocol_at<P: DiscoverableProtocolMarker + AsyncProtocolMarker>(
    svc: &IncomingSvc,
) -> Result<P::AsyncProxy, Status> {
    svc.connect_to_protocol::<P>()
}

/// Borrowed-directory helper: connect to `proto_name` on an existing
/// [`IncomingSvc`] without consuming `/svc`.
#[inline(always)]
pub fn connect_to_named_protocol_at<P: AsyncProtocolMarker>(
    svc: &IncomingSvc,
    proto_name: &str,
) -> Result<P::AsyncProxy, Status> {
    svc.connect_to_named_protocol::<P>(proto_name)
}
