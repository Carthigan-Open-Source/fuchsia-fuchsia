// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// TODO(https://fxbug.dev/502205225): Remove once the control plane and datapath wire up `cdc`.
#[expect(dead_code, unused_imports)]
mod cdc;
mod mac;

use fdf_component::{Driver, DriverContext, DriverError, Node, NodeBuilder, driver_register};
use fuchsia_async::Scope;

use crate::mac::resolve_mac_address;

struct UsbNcmDriver {
    _node: Node,
    scope: Scope,
}

impl Driver for UsbNcmDriver {
    const NAME: &str = "usb-ncm-function";

    async fn start(mut context: DriverContext) -> Result<Self, DriverError> {
        let scope = Scope::new_with_name("usb-ncm-function-driver");
        let _base_mac = resolve_mac_address(&context.incoming, &scope).await?;
        let node = context.take_node()?;
        let child_args = NodeBuilder::new(Self::NAME).build();
        node.add_child(child_args).await?;

        Ok(Self { _node: node, scope })
    }

    async fn stop(self) {
        self.scope.cancel().await;
    }
}

driver_register!(UsbNcmDriver);
