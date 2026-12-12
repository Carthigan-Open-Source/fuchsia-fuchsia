// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Platform configuration options for KeyMint.
///
/// KeyMint binds every key it creates to these versions, and requires a key
/// upgrade whenever they increase.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct KeymintConfig {
    /// The OS version, as `major[.minor[.subminor]]` with one or two digits
    /// per component, e.g. "17" or "17.1".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,

    /// The OS security patch level, as "YYYY-MM-DD".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security_patch: Option<String>,

    /// The vendor security patch level, as "YYYY-MM-DD".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_security_patch: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_serialization() {
        crate::common::tests::assert_default_serializes_to_from_empty::<KeymintConfig>();
    }
}
