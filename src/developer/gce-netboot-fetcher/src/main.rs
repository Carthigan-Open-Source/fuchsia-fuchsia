// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_hardware_power_statecontrol::AdminMarker;
use fidl_fuchsia_paver::PaverMarker;
use fuchsia_component::client::connect_to_protocol;
use gce_netboot_fetcher::fuchsia_ops::{
    FidlPaverOps, FidlPowerOps, FuchsiaUnblockRunner, VmoStorage,
};
use gce_netboot_fetcher::http::TcpConnector;
use gce_netboot_fetcher::{FetcherConfig, LogSink, SyslogSink, run_netboot, sanitize_log_line};

async fn run_component(log: &SyslogSink) -> Result<(), String> {
    let paver_proxy = connect_to_protocol::<PaverMarker>()
        .map_err(|e| format!("failed to connect to fuchsia.paver.Paver: {e}"))?;
    let admin_proxy = connect_to_protocol::<AdminMarker>().map_err(|e| {
        format!("failed to connect to fuchsia.hardware.power.statecontrol.Admin: {e}")
    })?;

    let paver_ops = FidlPaverOps::from_paver_proxy(&paver_proxy).map_err(|e| e.to_string())?;
    let power_ops = FidlPowerOps::new(admin_proxy);

    let config = FetcherConfig::default();
    if let Err(_err) = run_netboot(
        &config,
        &TcpConnector,
        &VmoStorage,
        &FuchsiaUnblockRunner,
        &paver_ops,
        &power_ops,
        log,
    )
    .await
    {
        // run_netboot already logged "[gce-netboot] ERROR: <reason>" before returning Err.
        return Ok(());
    }

    Ok(())
}

#[fuchsia::main(logging_tags = ["gce-netboot"])]
async fn main() {
    let log = SyslogSink;
    if let Err(reason) = run_component(&log).await {
        log.error(&sanitize_log_line(&format!("[gce-netboot] ERROR: {reason}")));
    }

    // Halt cleanly whether waiting for reboot teardown after HANDOFF or holding on failure so
    // serial output remains intact without triggering premature process restart/reboot policies.
    std::future::pending::<()>().await;
}
