// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![forbid(unsafe_code)]

use anyhow::Context as _;
use fidl_fuchsia_feedback as ffeedback;
use fidl_fuchsia_kernel as fkernel;
use fidl_fuchsia_memory_debug as fdebug;
use fidl_fuchsia_memorypressure as fmp;
use fuchsia_component::client::connect_to_protocol;
use fuchsia_component::server::ServiceFs;
use futures::{FutureExt as _, StreamExt as _};
use log::{debug, warn};
use pressure_signaler::{
    Level, SEND_CRITICAL_PRESSURE_CRASH_REPORTS_PATH, start_pressure_signaler,
};
use std::path::Path;

enum IncomingRequest {
    Provider(fmp::ProviderRequestStream),
    Debug(fdebug::MemoryPressureRequestStream),
}

/// Fetches the root job handle from `fuchsia.kernel.RootJobForInspect`, returning `None` if the
/// protocol is unavailable so debug pressure signaling can still run in test environments.
async fn fetch_root_job() -> Option<zx::Job> {
    let root_job_proxy = match connect_to_protocol::<fkernel::RootJobForInspectMarker>() {
        Ok(proxy) => proxy,
        Err(error) => {
            warn!("Failed to connect to fuchsia.kernel.RootJobForInspect: {error:#}");
            return None;
        }
    };
    match root_job_proxy.get().await {
        Ok(job) => Some(job),
        Err(error) => {
            warn!("Failed to get root job from fuchsia.kernel.RootJobForInspect: {error:#}");
            None
        }
    }
}

#[fuchsia::main(tracing = true)]
async fn main() -> Result<(), anyhow::Error> {
    debug!("memory_pressure_signaler: starting");

    let root_job = fetch_root_job().await;
    let crash_reporter = if Path::new(SEND_CRITICAL_PRESSURE_CRASH_REPORTS_PATH).exists() {
        match connect_to_protocol::<ffeedback::CrashReporterMarker>() {
            Ok(proxy) => Some(proxy),
            Err(error) => {
                warn!("Failed to connect to fuchsia.feedback.CrashReporter: {error:#}");
                None
            }
        }
    } else {
        None
    };
    let (notifier, observer_future) =
        start_pressure_signaler(root_job.as_ref(), crash_reporter, None::<fn(Level)>);

    let mut service_fs = ServiceFs::new_local();
    service_fs
        .dir("svc")
        .add_fidl_service(IncomingRequest::Provider)
        .add_fidl_service(IncomingRequest::Debug);
    service_fs
        .take_and_serve_directory_handle()
        .context("Failed to serve outgoing directory from startup info")?;

    let service_fs_future = async {
        while let Some(request) = service_fs.next().await {
            match request {
                IncomingRequest::Provider(stream) => notifier.handle_provider_stream(stream),
                IncomingRequest::Debug(stream) => notifier.handle_debug_stream(stream),
            }
        }
    }
    .fuse();
    let mut observer_future = observer_future.fuse();
    futures::pin_mut!(service_fs_future);
    futures::select! {
        result = observer_future => {
            result.map_err(|status| anyhow::anyhow!("wait_on_level_change failed: {status}"))
        }
        () = service_fs_future => {
            debug!("memory_pressure_signaler: service_fs finished, exiting");
            Ok(())
        }
    }
}
