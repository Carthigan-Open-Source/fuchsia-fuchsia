// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Error};
use fidl_fuchsia_process::ResolverRequestStream;
use fuchsia_async as fasync;
use fuchsia_component::escrow::EscrowOperation;
use fuchsia_component::server::{Item, ServiceFs};
use futures::prelude::*;
use log::info;

mod resolve;

const IDLE_TIMEOUT: fasync::MonotonicDuration = fasync::MonotonicDuration::from_seconds(5);

enum IncomingRequest {
    Resolver(ResolverRequestStream),
}

#[fuchsia::main]
async fn main() -> Result<(), Error> {
    let escrow_operation = EscrowOperation::new();
    escrow_operation.watch_for_stop().context("Failed to watch for stop on lifecycle channel")?;

    let mut service_fs = ServiceFs::new_local();

    service_fs.dir("svc").add_fidl_service(IncomingRequest::Resolver);

    service_fs
        .take_and_serve_directory_handle()
        .context("failed to serve outgoing namespace")
        .unwrap();

    info!("ProcessResolver initialized");

    service_fs
        .until_stalled(IDLE_TIMEOUT)
        .for_each_concurrent(None, move |item| {
            let escrow_operation = escrow_operation.clone();
            async move {
                match item {
                    Item::Request(IncomingRequest::Resolver(stream), active_guard) => {
                        resolve::serve(stream, IDLE_TIMEOUT, active_guard).await;
                    }
                    Item::Stalled(outgoing_directory) => {
                        escrow_operation
                            .run(outgoing_directory.into())
                            .expect("Failed to run escrow operation");
                    }
                }
            }
        })
        .await;

    Ok(())
}
