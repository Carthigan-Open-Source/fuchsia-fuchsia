// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Guest CLI binary invoked inside QEMU (`debian_guest`) to record `usbfs` scenarios into
//! golden JSON traces.

use serde_json as _;
use usbfs_linux_trace_exec as _;
use usbfs_trace_schema::{DEFAULT_CONTROL_ADDR, Scenario};

fn main() {
    let _ = DEFAULT_CONTROL_ADDR;
    let _ = std::marker::PhantomData::<Scenario>;
    todo!("b/579597237: implement usbfs_trace_recorder guest CLI")
}
