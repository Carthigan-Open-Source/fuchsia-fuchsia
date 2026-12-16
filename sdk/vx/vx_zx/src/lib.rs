// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-1 `#![no_std]` RAII Zircon handle & status crate (`//sdk/vx/vx_zx`),
//! mirroring upstream Fuchsia's `sdk/vx/zx` and `sdk/vx/zx-status` crates.
//!
//! Encapsulates Zircon status codes ([`Status`]), rights ([`Rights`]), signals
//! ([`Signals`]), object types ([`ObjectType`]), handle ownership ([`Handle`],
//! [`NullableHandle`], [`Unowned`], [`HandleRef`], [`AsHandleRef`],
//! [`HandleBased`], [`Peered`]), channel transfer descriptors
//! ([`HandleOp`], [`HandleDisposition`], [`HandleInfo`]), and typed kernel
//! objects ([`Channel`], [`Port`], [`EventPair`], [`Vmo`], [`Vmar`],
//! [`ChildVmar`], [`Job`], [`Process`], [`Thread`]) so higher SDK layers
//! and production Fuchsia servers manage kernel objects with zero manual
//! `zx_handle_close` calls and zero `unsafe`.
//!
//! All operations are zero-heap, zero-panic, PIC-safe (zero dynamic
//! relocations), and preserve `x18` untouched. Niche optimizations give
//! `Result<(), Status>` and `Option<Handle>` / `NullableHandle` the exact
//! 4-byte raw Zircon ABI (`Ok(()) == 0`, `None == ZX_HANDLE_INVALID == 0`).
#![no_std]

mod bitflags;
pub mod channel;
pub mod event;
pub mod eventpair;
pub mod handle;
pub mod iob;
pub mod job;
pub mod object_type;
pub mod port;
pub mod process;
pub mod profile;
pub mod resource;
pub mod rights;
pub mod signals;
pub mod status;
pub mod stream;
pub mod system;
pub mod thread;
pub mod vmar;
pub mod vmo;

pub use channel::{Channel, ChannelReadResult, ZX_CHANNEL_READ_MAY_DISCARD};
pub use event::Event;
pub use eventpair::EventPair;
pub use handle::{
    AsHandleRef, Handle, HandleBased, HandleDisposition, HandleInfo, HandleOp, HandleRef,
    NullableHandle, Peered, Unowned, WaitResult,
};
pub use iob::Iob;
pub use job::Job;
pub use object_type::ObjectType;
pub use port::Port;
pub use process::Process;
pub use profile::{Profile, ProfileInfo};
pub use resource::{Resource, ResourceFlags, ResourceKind};
pub use rights::Rights;
pub use signals::Signals;
pub use status::{Status, ok};
pub use stream::{SeekFrom, Stream, StreamOptions, StreamWriteOptions};
pub use system::{
    BootInstant, SystemEventType, clock_get_boot, clock_get_monotonic, cprng_draw,
    system_get_event, system_get_page_size,
};
pub use thread::Thread;
pub use vmar::{ChildVmar, Vmar, VmarFlags, VmarFlagsExtended};
pub use vmo::{Vmo, VmoChildOptions};

/// Prelude containing common utility traits (`use vx_zx::prelude::*;`).
pub mod prelude {
    pub use crate::{AsHandleRef, Peered};
}

/// Raw Zircon ABI types, constants, and syscall FFI (`use vx_zx::sys;`).
pub mod sys {
    pub use vx_sys::*;
}

/// Terminate the current Zircon process with exit status `retcode` via
/// [`Process::exit`].
#[inline(always)]
pub fn process_exit(retcode: i64) -> ! {
    Process::exit(retcode)
}
