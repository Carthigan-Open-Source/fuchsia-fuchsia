// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Available versions of Memory Monitor
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryMonitorVersion {
    /// Use the default configuration for the given feature support level and build type.
    #[default]
    Default,
    /// Memory Monitor 1, as implemented in //src/memory/legacy/monitor/,
    /// which uses process-based memory attribution.
    V1,
    /// Memory Monitor 1, with memory profiling enabled.
    V1WithProfiling,
    /// Memory Monitor 2, as implemented in //src/memory/attribution/monitor,
    /// which uses component-based memory attribution.
    V2,
}

fn is_default_memory_monitor_versions(val: &[MemoryMonitorVersion]) -> bool {
    val == [MemoryMonitorVersion::Default]
}

/// Platform configuration options for the memory monitor area.
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PlatformMemoryMonitorConfig {
    #[serde(skip_serializing_if = "is_default_memory_monitor_versions")]
    pub memory_monitor_versions: Vec<MemoryMonitorVersion>,
}

impl Default for PlatformMemoryMonitorConfig {
    fn default() -> Self {
        Self { memory_monitor_versions: vec![MemoryMonitorVersion::Default] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_serialization() {
        crate::common::tests::assert_default_serializes_to_from_empty::<PlatformMemoryMonitorConfig>(
        );
    }
}
