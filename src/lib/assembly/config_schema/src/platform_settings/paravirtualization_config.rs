// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::common::FeatureControl;

fn is_default_enabled(val: &FeatureControl) -> bool {
    *val == FeatureControl::Allowed
}

/// Platform configuration options for paravirtualization.
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PlatformParavirtualizationConfig {
    #[serde(skip_serializing_if = "is_default_enabled")]
    pub enabled: FeatureControl,
}

impl Default for PlatformParavirtualizationConfig {
    fn default() -> Self {
        Self { enabled: FeatureControl::Allowed }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_serialization() {
        crate::common::tests::assert_default_serializes_to_from_empty::<
            PlatformParavirtualizationConfig,
        >();
    }
}
