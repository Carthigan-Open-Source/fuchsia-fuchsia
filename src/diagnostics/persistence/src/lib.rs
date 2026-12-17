// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `diagnostics-persistence` component persists Inspect VMOs and serves them at the next boot.

mod cache;
mod provider;
mod snapshot;

use crate::cache::rotate_active_to_previous_boot;
use crate::provider::handle_previous_boot_data_provider;
use crate::snapshot::SnapshotCollector;
use anyhow::Error;
use argh::FromArgs;
use diagnostics_reader::ArchiveReader;
use fidl_fuchsia_diagnostics as fdiagnostics;
use fidl_fuchsia_diagnostics_persistence as fpersistence;
use fidl_fuchsia_hardware_power_statecontrol as fpower;
use fidl_fuchsia_power_battery as fbattery;
use fidl_fuchsia_update as fupdate;
use fuchsia_async as fasync;
use fuchsia_component::client::{connect_to_protocol, connect_to_protocol_at_path};
use fuchsia_component::server::ServiceFs;
use fuchsia_inspect::health::Reporter;
use futures::lock::Mutex;
use futures::{FutureExt, StreamExt, TryStreamExt};
use log::*;
use persistence_build_config::Config;
use std::path::Path;
use std::sync::Arc;
use zx::MonotonicDuration;

/// The name of the subcommand and the logs-tag, used by launcher
pub const PROGRAM_NAME: &str = "persistence";

/// Percentage above threshold required to re-arm the low battery snapshot trigger.
const BATTERY_TRIGGER_HYSTERESIS_PERCENT: f32 = 5.0;

/// Command line args
#[derive(FromArgs, Debug, PartialEq)]
#[argh(subcommand, name = "persistence")]
pub struct CommandLine {}

enum IncomingService {
    PreviousBootDataProvider(fpersistence::PreviousBootDataProviderRequestStream),
}

pub async fn main(_args: CommandLine) -> Result<(), Error> {
    info!("Persistence starting up");
    let scope = fasync::Scope::new();

    let _inspect_controller = inspect_runtime::publish(
        fuchsia_inspect::component::inspector(),
        inspect_runtime::PublishOptions::default().custom_scope(scope.clone()),
    );

    fuchsia_inspect::component::health().set_starting_up();
    let config = Config::take_from_startup_handle();

    let cache_dir = Path::new("/cache");
    if let Err(e) = rotate_active_to_previous_boot(cache_dir) {
        warn!(e:?; "Error rotating active data to previous boot");
    }

    let (ready_tx, ready_rx) = futures::channel::oneshot::channel::<()>();
    let ready = ready_rx.shared();

    let mut fs = ServiceFs::new();
    fs.dir("svc").add_fidl_service(IncomingService::PreviousBootDataProvider);
    fs.take_and_serve_directory_handle()?;

    let cache_dir_buf = cache_dir.to_path_buf();
    let ready_for_handler = ready.clone();
    scope.spawn(async move {
        fs.for_each_concurrent(None, |IncomingService::PreviousBootDataProvider(stream)| {
            let cache_dir = cache_dir_buf.clone();
            let ready = ready_for_handler.clone();
            async move {
                if let Err(e) = handle_previous_boot_data_provider(stream, &cache_dir, ready).await
                {
                    warn!(e:?; "Error handling PreviousBootDataProvider request stream");
                }
            }
        })
        .await;
    });

    if config.skip_update_check {
        info!("Skipping the update check, publishing previous boot data");
        let _ = ready_tx.send(());
    } else {
        scope.spawn(async move {
            if let Err(e) = wait_for_update().await {
                warn!(e:?; "Will not publish previous boot data");
            } else {
                let _ = ready_tx.send(());
            }
        });
    }

    let proxy = connect_to_protocol_at_path::<fdiagnostics::ArchiveAccessorMarker>(
        "/svc/fuchsia.diagnostics.ArchiveAccessor.previous_boot",
    )?;

    let mut reader = ArchiveReader::inspect();
    reader.with_archive(proxy);
    let collector = Arc::new(Mutex::new(SnapshotCollector::new(reader, cache_dir.to_path_buf())));

    let period = MonotonicDuration::from_seconds(config.persistence_period_seconds);
    let collector_periodic = collector.clone();
    scope.spawn(async move {
        if let Err(e) = collector_periodic.lock().await.collect_active_snapshot().await {
            error!(e:?; "Error collecting initial active inspect snapshot");
        }
        let mut interval = fasync::Interval::new(period);
        while let Some(()) = interval.next().await {
            if let Err(e) = collector_periodic.lock().await.collect_active_snapshot().await {
                error!(e:?; "Error collecting active inspect snapshot");
            }
        }
    });

    if let Ok(battery_manager) = connect_to_protocol::<fbattery::BatteryManagerMarker>() {
        let threshold = config.low_battery_threshold_percent as f32;
        let collector_battery = collector.clone();
        scope.spawn(async move {
            if let Err(e) =
                listen_for_low_battery(battery_manager, threshold, collector_battery).await
            {
                warn!(e:?; "BatteryManager watcher task terminated");
            }
        });
    }

    if config.enable_shutdown_snapshot {
        if let Ok(shutdown_watcher_register) =
            connect_to_protocol::<fpower::ShutdownWatcherRegisterMarker>()
        {
            let collector_shutdown = collector.clone();
            scope.spawn(async move {
                if let Err(e) =
                    listen_for_shutdown(shutdown_watcher_register, collector_shutdown).await
                {
                    warn!(e:?; "Shutdown watcher task terminated");
                }
            });
        }
    } else {
        info!("Shutdown snapshot trigger disabled by configuration");
    }

    fuchsia_inspect::component::health().set_ok();
    scope.await;

    Ok(())
}

async fn listen_for_low_battery(
    battery_manager: fbattery::BatteryManagerProxy,
    threshold_percent: f32,
    collector: Arc<Mutex<SnapshotCollector>>,
) -> Result<(), Error> {
    let (watcher_client, mut request_stream) =
        fidl::endpoints::create_request_stream::<fbattery::BatteryInfoWatcherMarker>();
    battery_manager.watch(watcher_client)?;

    let mut triggered = false;

    while let Some(request) = request_stream.try_next().await? {
        match request {
            fbattery::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
                info,
                wake_lease: _,
                responder,
            } => {
                let level_percent = info.level_percent.unwrap_or(100.0);
                let level_status = info.level_status.unwrap_or(fbattery::LevelStatus::Unknown);

                let is_low = level_percent <= threshold_percent
                    || level_status == fbattery::LevelStatus::Low
                    || level_status == fbattery::LevelStatus::Critical;

                if is_low {
                    if !triggered {
                        info!(
                            level_percent,
                            level_status:?;
                            "Low battery threshold reached, collecting active snapshot"
                        );
                        if let Err(e) = collector.lock().await.collect_active_snapshot().await {
                            error!(e:?; "Error collecting active snapshot on low battery");
                        }
                        triggered = true;
                    }
                } else if level_percent > threshold_percent + BATTERY_TRIGGER_HYSTERESIS_PERCENT {
                    triggered = false;
                }

                responder.send()?;
            }
        }
    }
    Ok(())
}

async fn listen_for_shutdown(
    shutdown_watcher_register: fpower::ShutdownWatcherRegisterProxy,
    collector: Arc<Mutex<SnapshotCollector>>,
) -> Result<(), Error> {
    let (watcher_client, mut request_stream) =
        fidl::endpoints::create_request_stream::<fpower::ShutdownWatcherMarker>();
    shutdown_watcher_register.register_watcher(watcher_client).await?;

    while let Some(request) = request_stream.try_next().await? {
        match request {
            fpower::ShutdownWatcherRequest::OnShutdown { options: _, responder } => {
                info!("Shutdown initiated, collecting active snapshot");
                if let Err(e) = collector.lock().await.collect_active_snapshot().await {
                    error!(e:?; "Error collecting active snapshot on shutdown");
                }
                let _ = responder.send();
                break;
            }
            fpower::ShutdownWatcherRequest::_UnknownMethod { .. } => {}
        }
    }
    Ok(())
}

async fn wait_for_update() -> Result<(), Error> {
    info!("Waiting for post-boot update check...");
    let (notifier_client, mut notifier_request_stream) =
        fidl::endpoints::create_request_stream::<fupdate::NotifierMarker>();
    let proxy = connect_to_protocol::<fupdate::ListenerMarker>()?;
    proxy.notify_on_first_update_check(fupdate::ListenerNotifyOnFirstUpdateCheckRequest {
        notifier: Some(notifier_client),
        ..Default::default()
    })?;

    match notifier_request_stream.try_next().await {
        Ok(Some(fupdate::NotifierRequest::Notify { control_handle: _ })) => {}
        Ok(None) => {
            return Err(anyhow::anyhow!("Did not receive update notification; not publishing"));
        }
        Err(e) => {
            return Err(anyhow::anyhow!(
                "Error waiting for update notification; not publishing: {e}"
            ));
        }
    }

    // Start serving previous boot data
    info!("...Update check has completed; publishing previous boot data");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fasync::run_singlethreaded(test)]
    async fn test_wait_for_update_no_listener() {
        let res = wait_for_update().await;
        assert!(res.is_err());
    }
}
