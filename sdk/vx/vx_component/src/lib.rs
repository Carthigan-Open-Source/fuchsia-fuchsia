// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Thin `#![no_std]` `#![forbid(unsafe_code)]` Fuchsia component facade
//! (`//sdk/vx/vx_component`), mirroring `//src/lib/fuchsia-component`:
//! - [`client`]: re-export of `vx_component_client` (`/svc` connections).
//! - [`server`]: re-export of `vx_component_server` (`OutgoingDir`, `ServiceFs`).
//! - [`main`]: `#[vx_component::main]` entry-point macro (`curry::component_main`).
//! - [`ComponentContext`]: RAII bundle pairing startup `/svc` and `OutgoingDir`.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use core::mem::ManuallyDrop;

use vx_zx::{Channel, Status};

pub use client::SVC_DIR;
pub use curry::component_main as main;
pub use server::OutgoingDir;
pub use vx_component_client as client;
pub use vx_component_server as server;

/// Owned RAII bundle of a component's startup [`client::IncomingSvc`] (`/svc`)
/// and [`OutgoingDir`] (`PA_DIRECTORY_REQUEST`) channels.
///
/// `#[curry::opaque]` wraps both `#[owned]` fields and wires [`Drop`] directly
/// to a non-inlined teardown path, closing any unconsumed handle automatically.
#[curry::opaque(align = 4)]
#[repr(C)]
pub struct ComponentContext {
    #[owned]
    incoming: client::IncomingSvc,
    #[owned]
    outgoing: OutgoingDir,
}

const _: () = assert!(core::mem::size_of::<ComponentContext>() == 8);
const _: () = assert!(core::mem::align_of::<ComponentContext>() == 4);
const _: () = assert!(core::mem::offset_of!(ComponentContext, incoming) == 0);
const _: () = assert!(core::mem::offset_of!(ComponentContext, outgoing) == 4);

impl Default for ComponentContext {
    #[inline(always)]
    fn default() -> Self {
        Self::invalid()
    }
}

impl ComponentContext {
    /// Construct an invalid sentinel `ComponentContext` whose `Drop` is a no-op.
    #[inline(always)]
    pub const fn invalid() -> Self {
        Self {
            incoming: ManuallyDrop::new(client::IncomingSvc::invalid()),
            outgoing: ManuallyDrop::new(OutgoingDir::from_channel(Channel::invalid())),
        }
    }

    /// Borrow the incoming `/svc` directory handle.
    #[inline(always)]
    pub fn incoming(&self) -> &client::IncomingSvc {
        &self.incoming
    }

    /// Borrow the outgoing `PA_DIRECTORY_REQUEST` directory handle.
    #[inline(always)]
    pub fn outgoing(&self) -> &OutgoingDir {
        &self.outgoing
    }

    /// Verified out-parameter core of [`Self::from_startup`]: takes
    /// `PA_DIRECTORY_REQUEST` first (leaving `/svc` intact when no outgoing
    /// directory is present) and then `/svc`, closing `outgoing` via RAII if
    /// `/svc` is absent.
    #[curry::verified]
    pub fn from_startup_into(out: &mut Self) -> Result<(), Status> {
        let outgoing = server::take_outgoing_dir()?;
        let incoming = client::IncomingSvc::from_startup()?;
        *out =
            Self { incoming: ManuallyDrop::new(incoming), outgoing: ManuallyDrop::new(outgoing) };
        Ok(())
    }

    /// Take both `/svc` and `PA_DIRECTORY_REQUEST` from the component's startup
    /// namespace and handles.
    #[inline(always)]
    pub fn from_startup() -> Result<Self, Status> {
        let mut ctx = Self::invalid();
        Self::from_startup_into(&mut ctx)?;
        Ok(ctx)
    }

    /// Take ownership of [`Self::incoming`], replacing it with
    /// [`client::IncomingSvc::invalid()`].
    #[inline(always)]
    pub fn take_incoming(&mut self) -> client::IncomingSvc {
        core::mem::take(&mut *self.incoming)
    }

    /// Consume `self` and return `(incoming, outgoing)` without closing either.
    #[inline(always)]
    pub fn into_parts(mut self) -> (client::IncomingSvc, OutgoingDir) {
        let incoming = core::mem::take(&mut *self.incoming);
        let outgoing = core::mem::take(&mut *self.outgoing);
        core::mem::forget(self);
        (incoming, outgoing)
    }

    /// Consume `self`, dropping `incoming` if still valid, and return
    /// [`OutgoingDir`].
    #[inline(always)]
    pub fn into_outgoing(mut self) -> OutgoingDir {
        let outgoing = core::mem::take(&mut *self.outgoing);
        drop(self);
        outgoing
    }

    /// Consume `self` and return `(incoming, outgoing_channel)`.
    #[inline(always)]
    pub fn into_channels(self) -> (client::IncomingSvc, Channel) {
        let (incoming, outgoing) = self.into_parts();
        (incoming, outgoing.into_channel())
    }
}

/// Internal runtime re-exports used by `#[vx_component::main]` expansion.
#[doc(hidden)]
pub mod __vx {
    pub use vx_async::PacketAction;
    pub use vx_fidl::FidlProtocol;
    pub use vx_zx::sys::ZxHandle;
    pub use vx_zx::{AsHandleRef, Channel, HandleInfo, Signals, Unowned};

    /// Terminate the component process cleanly via `vx_zx::Process::exit`.
    #[inline(always)]
    pub fn exit(code: i64) -> ! {
        vx_zx::Process::exit(code)
    }
}
