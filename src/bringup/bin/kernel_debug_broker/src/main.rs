// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `kernel_debug_broker` serves `fuchsia.kernel.DebugBroker`, which passes
//! commands through to the kernel using the debug resource, and
//! `fuchsia.kernel.Counter`, which publishes the kernel counters as Inspect
//! data.

/// Like `std::eprintln!`, but ignores errors as `fprintf(stderr, ...)` does,
/// rather than panicking.
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

use fidl::endpoints::DiscoverableProtocolMarker;
use fidl_fuchsia_kernel::{CounterRequestStream, DebugBrokerRequestStream, DebugResourceMarker};
use fuchsia_async as fasync;
use fuchsia_component::server::ServiceFs;
use futures::StreamExt;
use kcounter_provider::Counter;
use std::process::ExitCode;

/// The protocols served from the outgoing directory.
enum IncomingService {
    DebugBroker(DebugBrokerRequestStream),
    Counter(CounterRequestStream),
}

async fn run() -> ExitCode {
    if let Err(err) = stdout_to_debuglog::init().await {
        eprintln!("kernel_debug_broker: unable to forward stdout to debuglog: {err}");
        return ExitCode::FAILURE;
    }

    // Get the debug resource.
    let debug_resource = {
        let client = match fuchsia_component::client::connect_to_protocol::<DebugResourceMarker>() {
            Ok(client) => client,
            Err(err) => {
                eprintln!(
                    "kernel_debug_broker: unable to connect to {}: {err}",
                    DebugResourceMarker::PROTOCOL_NAME
                );
                return ExitCode::FAILURE;
            }
        };

        match client.get().await {
            Ok(resource) => resource,
            Err(err) => {
                eprintln!("kernel_debug_broker: unable to get root resource: {err}");
                return ExitCode::FAILURE;
            }
        }
    };

    let mut fs = ServiceFs::new_local();
    fs.dir("svc")
        .add_fidl_service(IncomingService::DebugBroker)
        .add_fidl_service(IncomingService::Counter);
    if let Err(err) = fs.take_and_serve_directory_handle() {
        eprintln!("kernel_debug_broker: error: Failed to serve outgoing directory: {err}.");
        return ExitCode::FAILURE;
    }

    let scope = fasync::Scope::new_with_name("kernel_debug_broker");
    let counter = Counter::init(&scope);

    fs.for_each_concurrent(None, |service| async {
        let _ = match service {
            IncomingService::DebugBroker(stream) => {
                kernel_debug::serve(&debug_resource, stream).await
            }
            IncomingService::Counter(stream) => counter.serve_counter(stream).await,
        };
    })
    .await;
    scope.join().await;

    // The broker serves until the component is stopped.
    futures::future::pending::<ExitCode>().await
}

fn main() -> ExitCode {
    fasync::LocalExecutor::default().run_singlethreaded(run())
}
