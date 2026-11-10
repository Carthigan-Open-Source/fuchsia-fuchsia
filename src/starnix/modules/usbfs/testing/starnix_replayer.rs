// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! In-process Starnix `usbfs` golden-trace replayer for `starnix-usbfs-tests`.

use usbfs_trace_schema::{DivergenceManifest, RecordedTrace};

/// Replays a single golden trace JSON against Starnix `UsbDevice` and `MockUsbServer`.
pub(crate) fn replay_trace(_name: &str, trace_json: &str) {
    let trace: RecordedTrace = serde_json::from_str(trace_json).expect("valid RecordedTrace JSON");
    let divergences: DivergenceManifest =
        serde_json::from_str(usbfs_trace_schema::scenarios::DIVERGENCES_JSON)
            .expect("valid DivergenceManifest JSON");
    let _ = (trace, divergences);
    todo!("b/579597237: implement in-process Starnix usbfs trace replayer")
}

usbfs_trace_schema::usbfs_trace_tests!(replay_trace);
