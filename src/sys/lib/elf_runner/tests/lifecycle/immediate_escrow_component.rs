// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_async as fasync;
use fuchsia_component::escrow::EscrowOperation;
use fuchsia_runtime::{HandleType, take_startup_handle};
use log::error;
use std::{env, future, process};

/// This component immediately escrows its outgoing directory and then exits,
/// or waits for `Lifecycle.Stop` via [`EscrowOperation::watch_for_stop`] when
/// `--watch-for-stop` is passed.
#[fuchsia::main]
async fn main() {
    let escrow = EscrowOperation::new();
    let Some(outgoing_directory) = take_startup_handle(HandleType::DirectoryRequest.into()) else {
        error!("No outgoing directory server endpoint received, exiting.");
        process::abort();
    };

    if env::args().any(|arg| arg == "--watch-for-stop") {
        escrow.watch_for_stop().expect("failed to watch for stop");
        // Yield behind the spawned `watch_for_stop` task so `stream.next()` parks on the port
        // before closing `outgoing_directory` to signal readiness to the test.
        fasync::Task::local(async {}).await;
        drop(outgoing_directory);
        return future::pending().await;
    }

    escrow.run(outgoing_directory.into()).expect("failed to escrow outgoing dir");
}
