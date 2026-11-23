// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Non-generic Inspect publishing and property recording helpers shared across NVMe submodules.

use fdf_component::inspect_publisher::{PublishOptions, content_publisher_named};
use fidl::endpoints::ClientEnd;
use fidl_fuchsia_inspect::InspectSinkMarker;
use fuchsia_async::Scope;
use fuchsia_inspect::{Inspector, Node as InspectNode};
use futures::StreamExt as _;
use log::{error, warn};
use zx::Status;

/// Publishes `inspector` under `name` to `InspectSink` via `content_publisher_named`.
pub fn publish_inspect(
    client: ClientEnd<InspectSinkMarker>,
    name: &str,
    inspector: &Inspector,
    inspect_scope: &Scope,
) -> Result<(), Status> {
    let mut publisher =
        content_publisher_named(PublishOptions { inspect_sink_client: client }, name).map_err(
            |_| {
                error!("Failed to publish InspectSink tree {name:?}");
                Status::INTERNAL
            },
        )?;
    let inspector = inspector.clone();
    inspect_scope.spawn(async move {
        while let Some(responder) = publisher.next().await {
            if responder.send(inspector.clone()).is_err() {
                warn!("Failed to send Inspect VMO content");
            }
        }
    });
    Ok(())
}

/// Records signed integer properties onto `node` without repeating generic closure instantiations.
#[inline(never)]
pub fn record_ints(node: &InspectNode, items: &[(&str, i64)]) {
    for &(name, val) in items {
        node.record_int(name, val);
    }
}

/// Records unsigned integer properties onto `node` without repeating generic closure
/// instantiations.
#[inline(never)]
pub fn record_uints(node: &InspectNode, items: &[(&str, u64)]) {
    for &(name, val) in items {
        node.record_uint(name, val);
    }
}

/// Records boolean properties onto `node` without repeating generic closure instantiations.
#[inline(never)]
pub fn record_bools(node: &InspectNode, items: &[(&str, bool)]) {
    for &(name, val) in items {
        node.record_bool(name, val);
    }
}
