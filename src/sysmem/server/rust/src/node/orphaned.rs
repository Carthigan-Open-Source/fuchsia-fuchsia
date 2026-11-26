// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `OrphanedNode`: placeholder state for a cleanly `Close()`/`Release()`d node whose
//! `NodeProperties` must remain in the tree.

use crate::node_properties::{ConnectionVersion, NodeId, NodeTree};

/// Keeps the place of a former `Token`, `Collection`, or `TokenGroup` in the hierarchical failure
/// domain tree after the client sent `Close()`/`Release()` and closed its channel.
///
/// Preserves the node's `ErrorPropagationMode`, `LogicalNodeType`, `which_child`, and any
/// `BufferCollectionConstraints` set before closing. Always considered `ReadyForAllocation` and
/// weak (`is_weak = true`).
#[derive(Debug, Default)]
pub struct OrphanedNode;

impl OrphanedNode {
    pub fn ready_for_allocation(&self) -> bool {
        true
    }

    pub fn on_buffers_allocated(tree: &mut NodeTree, node_id: NodeId) {
        if let Some(props) = tree.get_mut(node_id) {
            props.set_buffers_logically_allocated();
        }
    }

    pub fn node_type_string(&self) -> &'static str {
        "orphaned"
    }

    pub fn connection_version(&self) -> ConnectionVersion {
        ConnectionVersion::NoConnection
    }
}
