// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Rust implementation of the Fuchsia `sysmem` server (`//src/sysmem/server`).

pub(crate) mod allocator;
pub(crate) mod arena;
pub(crate) mod contiguous_pooled_memory_allocator;
pub(crate) mod external_memory_allocator;
pub(crate) mod koid_util;
pub(crate) mod logging;
pub(crate) mod logical_buffer_collection;
pub(crate) mod memory_allocator;
pub(crate) mod metrics;
pub(crate) mod node;
pub(crate) mod node_properties;
pub(crate) mod oplock;
pub(crate) mod pad_for_block_size;
pub(crate) mod protected_ranges;
pub(crate) mod region_bookkeeper;
pub(crate) mod sanitized_constraints;
pub(crate) mod snapshot_annotation;
pub(crate) mod sysmem;
pub(crate) mod table_diff;
pub(crate) mod usage_pixel_format_cost;
pub(crate) mod utils;
pub(crate) mod vmo_zeroing_pool;

use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

use crate::logical_buffer_collection::SysmemHost;

pub use crate::sysmem::CreateArgs;

/// Public RAII handle to a running `sysmem` server instance.
///
/// FIDL handling and collection state run single-threaded on the calling thread's
/// `fuchsia_async::LocalExecutor`. Offloaded eager VMO commits use a lazily-spawned background
/// worker pool (`VmoZeroingPool`); [`SysmemServer::shutdown`] and `Drop` block synchronously to
/// join any spawned worker threads before tearing down active collections, tasks, and allocators.
pub struct SysmemServer {
    inner: Rc<RefCell<sysmem::Sysmem>>,
}

impl fmt::Debug for SysmemServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SysmemServer").finish_non_exhaustive()
    }
}

impl SysmemServer {
    /// Creates and initializes a `SysmemServer` according to `args`.
    ///
    /// Requires an active thread-local `fuchsia_async::LocalExecutor` on the calling thread;
    /// calling this on a multithreaded `SendExecutor` (or without a local executor) panics.
    pub fn create(args: CreateArgs) -> Result<Self, zx::Status> {
        let inner = sysmem::Sysmem::create(args)?;
        Ok(Self { inner })
    }

    /// Serves the component's outgoing directory (`fuchsia.sysmem.Allocator`,
    /// `fuchsia.sysmem2.Allocator`, and `fuchsia.hardware.sysmem.Sysmem`).
    pub async fn serve_outgoing(&self) -> Result<(), zx::Status> {
        sysmem::Sysmem::serve_outgoing(Rc::clone(&self.inner)).await
    }

    /// Connects a V1 `fuchsia.sysmem.Allocator` server endpoint to this server's local scope.
    #[allow(deprecated)]
    pub fn connect_allocator_v1(
        &self,
        server_end: fidl::endpoints::ServerEnd<fidl_fuchsia_sysmem::AllocatorMarker>,
    ) {
        allocator::create_owned_v1(
            Rc::clone(&self.inner) as Rc<RefCell<dyn SysmemHost>>,
            server_end,
        );
    }

    /// Connects a V2 `fuchsia.sysmem2.Allocator` server endpoint to this server's local scope.
    pub fn connect_allocator_v2(
        &self,
        server_end: fidl::endpoints::ServerEnd<fidl_fuchsia_sysmem2::AllocatorMarker>,
    ) {
        allocator::create_owned_v2(
            Rc::clone(&self.inner) as Rc<RefCell<dyn SysmemHost>>,
            server_end,
            None,
        );
    }

    /// Idempotently tears down all active collections, tasks, and allocators owned by this server.
    ///
    /// Blocks synchronously to stop and join any spawned background VMO-zeroing worker threads
    /// before aborting the server's async scope and releasing allocators.
    pub fn shutdown(&self) {
        sysmem::Sysmem::shutdown(&self.inner);
    }
}

impl Drop for SysmemServer {
    fn drop(&mut self) {
        sysmem::Sysmem::shutdown(&self.inner);
    }
}
