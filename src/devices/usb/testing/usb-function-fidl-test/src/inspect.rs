// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use diagnostics_reader::{ArchiveReader, DiagnosticsHierarchy, Property};

pub fn inspect_bool(node: &DiagnosticsHierarchy, name: &str) -> Option<bool> {
    node.properties.iter().find_map(|p| match p {
        Property::Bool(k, v) if k == name => Some(*v),
        _ => None,
    })
}

pub fn inspect_uint(node: &DiagnosticsHierarchy, name: &str) -> Option<u64> {
    node.properties.iter().find_map(|p| match p {
        Property::Uint(k, v) if k == name => Some(*v),
        Property::Int(k, v) if k == name && *v >= 0 => Some(*v as u64),
        _ => None,
    })
}

pub fn inspect_string(node: &DiagnosticsHierarchy, name: &str) -> Option<String> {
    node.properties.iter().find_map(|p| match p {
        Property::String(k, v) if k == name => Some(v.clone()),
        _ => None,
    })
}

pub fn inspect_event_entries(node: &DiagnosticsHierarchy) -> Vec<(u32, String)> {
    let Some(history) = node.children.iter().find(|c| c.name == "event_history") else {
        return Vec::new();
    };
    let mut entries: Vec<(i64, u32, String)> = history
        .children
        .iter()
        .filter_map(|child| {
            let idx = child.name.parse::<u32>().unwrap_or(0);
            let ts = child
                .properties
                .iter()
                .find_map(|p| match p {
                    Property::Int(k, v) if k == "@time" => Some(*v),
                    Property::Uint(k, v) if k == "@time" => Some(*v as i64),
                    _ => None,
                })
                .unwrap_or(0);
            let ev = child.properties.iter().find_map(|p| match p {
                Property::String(k, v) if k == "event" => Some(v.clone()),
                _ => None,
            })?;
            Some((ts, idx, ev))
        })
        .collect();
    entries.sort_by_key(|(ts, idx, _)| (*ts, *idx));
    entries.into_iter().map(|(_, idx, ev)| (idx, ev)).collect()
}

pub fn find_function_inspect_node(
    hierarchy: &DiagnosticsHierarchy,
) -> Option<&DiagnosticsHierarchy> {
    let has_configured = hierarchy.properties.iter().any(|p| p.name() == "configured");
    let has_unconfiguring = hierarchy.properties.iter().any(|p| p.name() == "unconfiguring");
    if has_configured && has_unconfiguring {
        return Some(hierarchy);
    }
    hierarchy.children.iter().find_map(find_function_inspect_node)
}

pub async fn snapshot_function_inspect_node() -> Option<DiagnosticsHierarchy> {
    let snapshots = ArchiveReader::inspect().snapshot().await.ok()?;
    for data in snapshots {
        if let Some(payload) = &data.payload {
            if let Some(node) = find_function_inspect_node(payload) {
                return Some(node.clone());
            }
        }
    }
    None
}

pub fn find_endpoint_inspect_nodes<'a>(
    hierarchy: &'a DiagnosticsHierarchy,
    out: &mut Vec<&'a DiagnosticsHierarchy>,
) {
    let has_tx_pending = hierarchy.properties.iter().any(|p| p.name() == "tx_pending_requests");
    let has_rx_pending = hierarchy.properties.iter().any(|p| p.name() == "rx_pending_requests");
    let has_cancelled = hierarchy.properties.iter().any(|p| p.name() == "cancelled");
    if has_tx_pending && has_rx_pending && has_cancelled {
        out.push(hierarchy);
    }
    for child in &hierarchy.children {
        find_endpoint_inspect_nodes(child, out);
    }
}

pub async fn snapshot_endpoint_inspect_nodes() -> Vec<DiagnosticsHierarchy> {
    let Ok(snapshots) = ArchiveReader::inspect().snapshot().await else {
        return Vec::new();
    };
    let mut nodes = Vec::new();
    for data in snapshots {
        if let Some(payload) = &data.payload {
            let mut found = Vec::new();
            find_endpoint_inspect_nodes(payload, &mut found);
            for n in found {
                nodes.push(n.clone());
            }
        }
    }
    nodes
}

pub async fn snapshot_bulk_out_inspect_node() -> Option<DiagnosticsHierarchy> {
    snapshot_endpoint_inspect_nodes().await.into_iter().find(|n| n.name == "bulk_out")
}
