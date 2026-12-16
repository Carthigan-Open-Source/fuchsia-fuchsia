// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use async_trait::async_trait;
use fidl_fuchsia_driver_framework as fdf;

#[async_trait(?Send)]
pub trait CompositeManagerBridge {
    fn box_clone(&self) -> Box<dyn CompositeManagerBridge>;

    async fn bind_nodes_for_composite_node_spec(&self);

    async fn bind_nodes_for_parent_specs(&self, parent_specs: &[fdf::ParentSpec2]);

    async fn match_composite_node_spec(
        &self,
        name: &str,
        parent_properties: &[Vec<fdf::NodeProperty2>],
        driver_url_suffix: Option<&str>,
    ) -> Result<Option<fdf::CompositeDriverMatch>, zx::Status>;
}
