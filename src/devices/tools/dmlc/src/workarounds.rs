// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use serde_json::Value;
use std::collections::HashSet;

/// Returns the hardcoded dictionary key used for `ProviderId` types.
///
/// TODO(https://fxbug.dev/536123161): Remove this workaround when schema-defined
/// keys are supported for provider IDs.
pub fn provider_id_key() -> &'static str {
    "provider"
}

/// Returns the C++ expression (as a string literal) for the provider ID key.
pub fn provider_id_key_cpp_expr() -> &'static str {
    "\"provider\""
}

/// Deduplicates resources for specific metadata types that require unique entries.
///
/// Currently, this only supports `fuchsia.hardware.pinimpl.Metadata` by deduplicating
/// entries by their `pin` field.
///
/// TODO(https://fxbug.dev/536122353): Make deduplication generic (e.g. via schema annotations).
pub fn deduplicate_metadata_resources(metadata_id: &str, resources: &mut Vec<Value>) {
    if metadata_id == "fuchsia.hardware.pinimpl.Metadata" {
        let mut seen_pins = HashSet::new();
        resources.retain(|val| {
            if let Some(obj) = val.as_object() {
                if let Some(pin_num) = obj.get("pin").and_then(|v| v.as_i64()) {
                    return seen_pins.insert(pin_num);
                }
            }
            true
        });
    }
}
