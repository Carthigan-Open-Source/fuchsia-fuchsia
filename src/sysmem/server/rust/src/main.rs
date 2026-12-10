// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Entrypoint for the Rust `sysmem` server component (`bin/sysmem`).

use sysmem_server::{CreateArgs, SysmemServer};

#[fuchsia::main(logging_tags = ["sysmem"])]
async fn main() {
    fuchsia_trace_provider::trace_provider_create_with_fdio();

    let create_args = CreateArgs {
        create_bti: true,
        expect_structured_config: true,
        connect_ambient_services: true,
        set_scheduler_profile: true,
        disable_inspect_and_config: false,
        fail_secure_required_immediately: false,
        max_allocation_size: None,
        eager_commit_non_cpu_gfx: None,
        vmo_zeroing_worker_count: None,
    };

    let server = SysmemServer::create(create_args)
        .unwrap_or_else(|status| panic!("sysmem_server::SysmemServer::create() failed: {status}"));

    if let Err(status) = server.serve_outgoing().await {
        log::error!("SysmemServer::serve_outgoing() exited with error: {status}");
    }

    // sysmem should never exit (it should continue serving its outgoing directory forever) unless it
    // aborts or crashes; exit non-zero to trigger the component's `on_terminate: "reboot"` policy.
    std::process::exit(1);
}
