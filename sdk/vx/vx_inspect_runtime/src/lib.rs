// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-4 `#![no_std]` `#![deny(unsafe_code)]` Fuchsia Inspect publishing
//! and FIDL `Tree` runtime (`//sdk/vx/vx_inspect_runtime`), mirroring
//! `//src/lib/diagnostics/inspect/runtime/rust`.
//!
//! Pairs generated `fidl_fuchsia_inspect::{InspectSinkAsyncProxy, TreeMarker,
//! TreeNameIteratorMarker}` bindings with `vx_component_client`, `vx_fidl`,
//! `vx_async`, and pure VMO helpers from `vx_inspect`.
#![cfg_attr(not(test), no_std)]
#![deny(unsafe_code)]

mod component;
mod service;

use fidl_fuchsia_inspect::{INSPECT_SINK_PUBLISH_REQUEST_INLINE_BYTES, InspectSinkPublishRequest};
use vx_component_client::{IncomingSvc, connect_to_protocol};
use vx_fidl::AlignedBuf;
use vx_fidl::endpoints::ClientEnd;
use vx_fidl_wire::{FIDL_ENVELOPE_SIZE, FIDL_VECTOR_HEADER_SIZE};
use vx_zx::{Channel, Status};

pub use component::{HealthPublisher, MAX_PENDING_TREE_ITERATORS};
pub use fidl_fuchsia_inspect::{InspectSinkAsyncProxy, InspectSinkMarker};
pub use service::{
    serve_empty_tree_name_iterator_once, serve_tree_once, serve_tree_once_or_defer,
    serve_tree_snapshot_once,
};

/// Maximum optional tree name byte length supported by [`publish`] (`128` bytes).
const MAX_PUBLISH_NAME_LEN: usize = 128;

/// 8-byte-aligned stack buffer size for `InspectSink.Publish` (`tree` + `name`
/// table envelopes, string header, and up to `MAX_PUBLISH_NAME_LEN` UTF-8 bytes).
const PUBLISH_BUF_BYTES: usize = INSPECT_SINK_PUBLISH_REQUEST_INLINE_BYTES
    + 2 * FIDL_ENVELOPE_SIZE
    + FIDL_VECTOR_HEADER_SIZE
    + MAX_PUBLISH_NAME_LEN;

/// Open `fuchsia.inspect.InspectSink` on borrowed `svc` without consuming `/svc`.
#[curry::verified]
pub fn connect_inspect_sink_at(svc: &IncomingSvc) -> Result<InspectSinkAsyncProxy, Status> {
    svc.connect_to_protocol::<InspectSinkMarker>()
}

/// Take `/svc` from startup state, open `fuchsia.inspect.InspectSink`, and
/// immediately drop `/svc`.
#[curry::verified]
pub fn connect_inspect_sink_from_startup() -> Result<InspectSinkAsyncProxy, Status> {
    connect_to_protocol::<InspectSinkMarker>()
}

/// Publish `tree_client` (an owned `fuchsia.inspect/Tree` client channel) with
/// optional tree `name` via non-blocking one-way `InspectSink.Publish`.
///
/// Consumes `tree_client` cleanly on both success and error (zero leaks).
#[curry::verified]
pub fn publish(
    sink: &InspectSinkAsyncProxy,
    tree_client: Channel,
    name: Option<&str>,
) -> Result<(), Status> {
    if let Some(n) = name
        && n.len() > MAX_PUBLISH_NAME_LEN
    {
        return Err(Status::OUT_OF_RANGE);
    }
    let mut msg_buf = AlignedBuf::<PUBLISH_BUF_BYTES>::uninit();
    sink.publish(
        InspectSinkPublishRequest { tree: Some(ClientEnd::new(tree_client)), name },
        msg_buf.as_zeroed_mut(),
    )
}

/// Create a connected `(client, server)` `fuchsia.inspect/Tree` channel pair,
/// publish the client end to `sink`, and return the server [`Channel`].
#[curry::verified]
pub fn publish_new_tree(
    sink: &InspectSinkAsyncProxy,
    name: Option<&str>,
) -> Result<Channel, Status> {
    let (client, server) = Channel::create()?;
    publish(sink, client, name)?;
    Ok(server)
}
