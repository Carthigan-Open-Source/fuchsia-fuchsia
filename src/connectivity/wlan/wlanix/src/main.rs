// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![deny(clippy::let_underscore_future)]
#![deny(clippy::let_underscore_must_use)]
#![cfg_attr(test, allow(clippy::let_underscore_must_use))]
#![warn(clippy::indexing_slicing)]
#![cfg_attr(test, allow(clippy::indexing_slicing))]
#![warn(clippy::unwrap_used)]
#![cfg_attr(test, allow(clippy::unwrap_used))]
#![warn(clippy::expect_used)]
#![cfg_attr(test, allow(clippy::expect_used))]
#![warn(clippy::unreachable)]
#![cfg_attr(test, allow(clippy::unreachable))]
#![warn(clippy::unimplemented)]
#![cfg_attr(test, allow(clippy::unimplemented))]
#![deny(clippy::undocumented_unsafe_blocks)]

use crate::nl80211::{Nl80211RateInfoAttr, Nl80211StaInfoAttr};
use crate::security::Credential;
use crate::security::wep::WepKeys;
use anyhow::{Context, Error, bail, format_err};
use fidl::endpoints::{ControlHandle, ProtocolMarker, Proxy};
use fidl_fuchsia_power_system as fsystem;
use fidl_fuchsia_process_lifecycle as flifecycle;
use fidl_fuchsia_wlan_common as fidl_common;
use fidl_fuchsia_wlan_device_service as fidl_device_service;
use fidl_fuchsia_wlan_ieee80211 as fidl_ieee80211;
use fidl_fuchsia_wlan_ieee80211::WlanBand;
use fidl_fuchsia_wlan_internal as fidl_internal;
use fidl_fuchsia_wlan_sme as fidl_sme;
use fidl_fuchsia_wlan_wlanix as fidl_wlanix;
use fidl_fuchsia_wlan_wlanix::{
    Nl80211MessageResponder, Nl80211MessageResponse, Nl80211MessageV2Responder,
    WifiLegacyHalResetTxPowerScenarioResponder, WifiLegacyHalSelectTxPowerScenarioRequest,
    WifiLegacyHalSelectTxPowerScenarioResponder, WifiLegacyHalStatus,
};
use fuchsia_async as fasync;
use fuchsia_component::client;
use fuchsia_component::server::ServiceFs;
use fuchsia_sync::Mutex;
use futures::channel::mpsc;
use futures::{FutureExt, StreamExt, TryFutureExt, future, select};
use ieee80211::{Bssid, MacAddrBytes, Ssid};
use log::{debug, error, info, warn};
use netlink_packet_core::{NetlinkDeserializable, NetlinkHeader, NetlinkSerializable};
use netlink_packet_generic::GenlMessage;
use netlink_packet_generic::message::EmptyDeserializeOptions;
use std::collections::HashMap;
use std::convert::{TryFrom, TryInto};
use std::pin::pin;
use std::sync::Arc;
use wlan_common::bss::BssDescription;
use wlan_common::channel::{Bandwidth, Channel, primary_channel_from_freq};
use wlan_telemetry::{self, TelemetryEvent, TelemetrySender, ThrottledErrorLogger};
mod bss_scorer;
mod default_drop;
mod ifaces;
mod nl80211;
mod scheduled_scans;

mod security;

use default_drop::{DefaultDrop, WithDefaultDrop};
use ifaces::{ClientIface, ConnectResult, ConnectionGuard, IfaceManager, NetworkId, ScanEnd};
use nl80211::{
    Nl80211, Nl80211Attr, Nl80211BandAttr, Nl80211Cmd, Nl80211FrequencyAttr,
    Nl80211SchedScanMatchAttr, Nl80211SchedScanPlanAttr,
};
use scheduled_scans::ScheduledScanController;
use wlan_power_manager::{DevicePowerManager, PowerLevel, PowerManager, WakeLease};

// TODO(https://fxbug.dev/368005870): Need to reconsider the consequences of using
// the same iface name, even when an iface is recreated.
const IFACE_NAME: &str = "wlan";
/// Time between potentially frequent error logs to prevent cluttering up the syslog.
const MIN_MINUTES_BETWEEN_FREQUENT_ERRORS: i64 = 60;
const INVALID_RSSI: i8 = -127;
const MAX_SCAN_SSIDS: usize = 32;

// The WW country code is used in Fuchsia for worldwide mode.
const COUNTRY_CODE_WORLDWIDE_FUCHSIA: [u8; 2] = *b"WW";
// The 00 country code is commonly used for worldwide mode, so this is the one wlanix sends up.
const COUNTRY_CODE_WORLDWIDE_COMMON: [u8; 2] = *b"00";

const PROCESS_CONNECT_RESULT_WAKE_LEASE: &str = "wlanix-process-connect-result";
const PROCESS_ROAM_RESULT_WAKE_LEASE: &str = "wlanix-process-roam-result";
const PROCESS_DISCONNECT_WAKE_LEASE: &str = "wlanix-process-disconnect";
const PROCESS_RSSI_THRESHOLD_BREACHED_WAKE_LEASE: &str = "wlanix-process-rssi-threshold-breached";
const SELECT_CONNECT_WAKE_LEASE: &str = "wlanix-select-connect";

async fn handle_wifi_sta_iface_request<I: IfaceManager, P: PowerManager>(
    req: fidl_wlanix::WifiStaIfaceRequest,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    state: Arc<Mutex<WifiState>>,
) -> Result<(), Error> {
    match req {
        fidl_wlanix::WifiStaIfaceRequest::RegisterEventCallback { payload, .. } => {
            info!("fidl_wlanix::WifiStaIfaceRequest::RegisterEventCallback");
            if let Some(callback) = payload.callback {
                if state.lock().sta_iface_callback.replace(callback.into_proxy()).is_some() {
                    warn!("Replaced a WifiStaIfaceEventCallbackProxy when there's one existing");
                }
            } else {
                warn!(
                    "Empty callback field in received WifiStaIface::RegisterEventCallback request."
                );
            }
        }
        fidl_wlanix::WifiStaIfaceRequest::GetName { responder } => {
            info!("fidl_wlanix::WifiStaIfaceRequest::GetName");
            let response = fidl_wlanix::WifiStaIfaceGetNameResponse {
                iface_name: Some(IFACE_NAME.to_string()),
                ..Default::default()
            };
            responder.send(&response).context("send GetName response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::SetScanOnlyMode { responder, payload } => {
            let enabled = payload.enable;
            info!("fidl_wlanix::WifiStaIfaceRequest::SetScanOnlyMode: {:?}", enabled);
            let res = match enabled {
                Some(true) => {
                    // TODO(b/443061003): make a call to the driver here
                    Err(zx::sys::ZX_ERR_NOT_SUPPORTED)
                }
                Some(false) => {
                    // TODO(b/443061003): make a call to the driver here
                    Err(zx::sys::ZX_ERR_NOT_SUPPORTED)
                }
                None => Err(zx::sys::ZX_ERR_INVALID_ARGS),
            };
            responder.send(res).context("send SetScanOnlyMode response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::SetMacAddress { mac_addr, responder } => {
            let (iface, _iface_id) = get_iface_and_log(
                "fidl_wlanix::WifiStaIfaceRequest::SetMacAddress",
                iface_manager,
                IFACE_NAME,
            )
            .await?;
            let result = iface
                .set_mac_address(mac_addr)
                .await
                .map_err(|status| status.into_raw())
                .inspect_err(|raw_status| {
                    if let Err(e) = zx::Status::ok(*raw_status) {
                        error!("Failed to set mac address: {:?}", e);
                    }
                });
            responder.send(result).context("send SetMacAddress response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::GetFactoryMacAddress { responder } => {
            let (iface, iface_id) = get_iface_and_log(
                "fidl_wlanix::WifiStaIfaceRequest::GetFactoryMacAddress",
                iface_manager,
                IFACE_NAME,
            )
            .await?;
            let result = match iface.query().await {
                Ok(response) => Ok(response.factory_addr),
                Err(e) => {
                    error!("Failed to query iface {}: {}", iface_id, e);
                    Err(zx::sys::ZX_ERR_INTERNAL)
                }
            };
            let result = result.as_ref().map_err(|status| *status);
            responder.send(result).context("send GetFactoryMacAddress response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::GetApfPacketFilterSupport { responder } => {
            let (_iface, iface_id) = get_iface_and_log(
                "fidl_wlanix::WifiStaIfaceRequest::GetApfPacketFilterSupport",
                iface_manager.clone(),
                IFACE_NAME,
            )
            .await?;
            let resp = iface_manager.query_iface_capabilities(iface_id).await;
            let result = match resp {
                Ok(fidl_device_service::DeviceMonitorQueryIfaceCapabilitiesResponse {
                    apf_support: Some(support),
                    ..
                }) if support.supported == Some(true) => {
                    Ok(fidl_wlanix::WifiStaIfaceGetApfPacketFilterSupportResponse {
                        version: support.version,
                        max_filter_length: support.max_filter_length,
                        ..Default::default()
                    })
                }
                _ => Err(zx::sys::ZX_ERR_NOT_SUPPORTED),
            };
            let result = result.as_ref().map_err(|status| *status);
            responder.send(result).context("send GetApfPacketFilterSupport response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::InstallApfPacketFilter { responder, payload } => {
            let _wake_lease =
                power_manager.take_wake_lease("wlanix-install-apf-packet-filter").await;
            let (iface, _) = get_iface_and_log(
                "fidl_wlanix::WifiStaIfaceRequest::InstallApfPacketFilter",
                iface_manager,
                IFACE_NAME,
            )
            .await?;
            let result = match payload.program {
                Some(program) => iface
                    .install_apf_packet_filter(program)
                    .await
                    .map_err(|status| status.into_raw())
                    .inspect_err(|raw_status| {
                        warn!("Failed to install APF packet filter: {:?}", raw_status);
                    }),
                None => {
                    warn!("InstallApfPacketFilter was missing a program");
                    Err(zx::sys::ZX_ERR_INVALID_ARGS)
                }
            };
            responder.send(result).context("send InstallApfPacketFilter response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::ReadApfPacketFilterData { responder } => {
            let _wake_lease =
                power_manager.take_wake_lease("wlanix-read-apf-packet-filter-data").await;
            let (iface, _) = get_iface_and_log(
                "fidl_wlanix::WifiStaIfaceRequest::ReadApfPacketFilterData",
                iface_manager,
                IFACE_NAME,
            )
            .await?;
            let result = iface
                .read_apf_packet_filter_data()
                .await
                .map(|memory| fidl_wlanix::WifiStaIfaceReadApfPacketFilterDataResponse {
                    memory: Some(memory),
                    ..Default::default()
                })
                .map_err(|status| status.into_raw())
                .inspect_err(|raw_status| {
                    warn!("Failed to read APF packet filter: {:?}", raw_status);
                });
            let result = result.as_ref().map_err(|status| *status);
            responder.send(result).context("send ReadApfPacketFilterData response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::GetLinkLayerStats { responder } => {
            let _wake_lease = power_manager.take_wake_lease("wlanix-get-link-layer-stats").await;
            let (iface, _) = get_iface_and_log(
                "fidl_wlanix::WifiStaIfaceRequest::GetLinkLayerStats",
                iface_manager,
                IFACE_NAME,
            )
            .await?;
            let result = iface
                .get_link_layer_stats()
                .await
                .map(|stats| fidl_wlanix::WifiStaIfaceGetLinkLayerStatsResponse {
                    stats: Some(stats),
                    ..Default::default()
                })
                .map_err(|e| {
                    warn!("Failed to get link layer stats: {:?}", e);
                    zx::sys::ZX_ERR_INTERNAL
                });
            let result = result.as_ref().map_err(|status| *status);
            responder.send(result).context("send GetLinkLayerStats response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::GetFeatureSet { responder } => {
            let (_iface, iface_id) = get_iface_and_log(
                "fidl_wlanix::WifiStaIfaceRequest::GetFeatureSet",
                iface_manager.clone(),
                IFACE_NAME,
            )
            .await?;
            let resp = iface_manager.query_iface_capabilities(iface_id).await;
            let rssi_monitor_supported = match resp {
                Ok(caps) => caps.rssi_monitor_support.and_then(|s| s.supported).unwrap_or(false),
                Err(e) => {
                    warn!("Failed to query iface capabilities for feature set: {:?}", e);
                    false
                }
            };
            let response = fidl_wlanix::WifiStaIfaceGetFeatureSetResponse {
                rssi_monitor_supported: Some(rssi_monitor_supported),
                ..Default::default()
            };
            responder.send(Ok(&response)).context("send GetFeatureSet response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::StartRssiMonitoring { payload, responder } => {
            let _wake_lease = power_manager.take_wake_lease("wlanix-start-rssi-monitoring").await;
            let (iface, _) = get_iface_and_log(
                "fidl_wlanix::WifiStaIfaceRequest::StartRssiMonitoring",
                iface_manager,
                IFACE_NAME,
            )
            .await?;
            let result = match (payload.cmd_id, payload.min_rssi_dbm, payload.max_rssi_dbm) {
                (Some(cmd_id), Some(min_rssi_dbm), Some(max_rssi_dbm)) => {
                    let prev_cmd_id = state.lock().rssi_monitor_cmd_id.replace(cmd_id);
                    match iface.start_rssi_monitor(min_rssi_dbm, max_rssi_dbm).await {
                        Ok(()) => Ok(()),
                        Err(status) => {
                            state.lock().rssi_monitor_cmd_id = None;
                            warn!("Failed to start RSSI monitoring: {:?}", status);
                            if prev_cmd_id.is_some()
                                && let Err(stop_status) = iface.stop_rssi_monitor().await
                            {
                                warn!(
                                    "Failed to stop previous RSSI monitor after start failure: {:?}",
                                    stop_status
                                );
                            }
                            Err(status.into_raw())
                        }
                    }
                }
                _ => {
                    warn!("StartRssiMonitoring missing required parameters: {:?}", payload);
                    Err(zx::sys::ZX_ERR_INVALID_ARGS)
                }
            };
            responder.send(result).context("send StartRssiMonitoring response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::StopRssiMonitoring { payload, responder } => {
            let _wake_lease = power_manager.take_wake_lease("wlanix-stop-rssi-monitoring").await;
            let (iface, _) = get_iface_and_log(
                "fidl_wlanix::WifiStaIfaceRequest::StopRssiMonitoring",
                iface_manager,
                IFACE_NAME,
            )
            .await?;
            let result = match payload.cmd_id {
                Some(cmd_id) => {
                    if state.lock().rssi_monitor_cmd_id.take_if(|id| *id == cmd_id).is_some() {
                        iface
                            .stop_rssi_monitor()
                            .await
                            .map_err(|status| status.into_raw())
                            .inspect_err(|raw_status| {
                                warn!("Failed to stop RSSI monitoring: {:?}", raw_status);
                            })
                    } else {
                        warn!(
                            "StopRssiMonitoring cmd_id {:?} does not match active cmd_id {:?}",
                            cmd_id,
                            state.lock().rssi_monitor_cmd_id
                        );
                        Err(zx::sys::ZX_ERR_INVALID_ARGS)
                    }
                }
                None => {
                    warn!("StopRssiMonitoring missing cmd_id");
                    Err(zx::sys::ZX_ERR_INVALID_ARGS)
                }
            };
            responder.send(result).context("send StopRssiMonitoring response")?;
        }
        fidl_wlanix::WifiStaIfaceRequest::_UnknownMethod { ordinal, .. } => {
            warn!("Unknown WifiStaIfaceRequest ordinal: {}", ordinal);
        }
    }
    Ok(())
}

async fn serve_wifi_sta_iface<I: IfaceManager, P: PowerManager>(
    iface_id: u16,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    state: Arc<Mutex<WifiState>>,
    reqs: fidl_wlanix::WifiStaIfaceRequestStream,
) {
    let (abort_handle, abort_registration) = future::AbortHandle::new_pair();
    state.lock().sta_iface_abort_handles.push(abort_handle);
    future::Abortable::new(
        reqs.for_each_concurrent(None, |req| async {
            match req {
                Ok(req) => {
                    if let Err(e) = handle_wifi_sta_iface_request(
                        req,
                        Arc::clone(&iface_manager),
                        Arc::clone(&power_manager),
                        Arc::clone(&state),
                    )
                    .await
                    {
                        warn!("Failed to handle WifiStaIfaceRequest for iface {}: {}", iface_id, e);
                    }
                }
                Err(e) => {
                    error!("Wifi sta iface {} request stream failed: {}", iface_id, e);
                }
            }
        }),
        abort_registration,
    )
    .await
    .unwrap_or(());
}

async fn handle_wifi_chip_request<I: IfaceManager, P: PowerManager>(
    req: fidl_wlanix::WifiChipRequest,
    chip_id: u16,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    state: Arc<Mutex<WifiState>>,
) -> Result<(), Error> {
    match req {
        fidl_wlanix::WifiChipRequest::CreateStaIface { payload, responder, .. } => {
            info!("fidl_wlanix::WifiChipRequest::CreateStaIface");
            let wake_lease = power_manager.take_wake_lease("wlanix-create-iface").await;
            match payload.iface {
                Some(iface) => {
                    let reqs = iface.into_stream();
                    match iface_manager
                        .create_client_iface(chip_id)
                        .inspect_err(|_e| {
                            telemetry_sender.send(TelemetryEvent::IfaceCreationFailure)
                        })
                        .await
                    {
                        Ok(iface_id) => {
                            telemetry_sender.send(TelemetryEvent::ClientIfaceCreated { iface_id });
                            responder.send(Ok(())).context("send CreateStaIface response")?;
                            // Drop the wake lease now that the interface is created, before the
                            // long-running serve_wifi_sta_iface task takes over.
                            drop(wake_lease);
                            serve_wifi_sta_iface(
                                iface_id,
                                Arc::clone(&iface_manager),
                                Arc::clone(&power_manager),
                                Arc::clone(&state),
                                reqs,
                            )
                            .await;
                        }
                        Err(e) => {
                            // It is possible that interface creation fails due to the driver
                            // being in a bad state or in the middle of suspending.  In such cases,
                            // the driver internally holds an interface reference that cannot be
                            // used.  The stack ends up in a bad state as wlandevicemonitor and
                            // wlanix will assume that interface creation failed.  The caller will
                            // likely repeatedly attempt to create a STA iface.  In such cases,
                            // trigger a reset and once the reset succeeds, send an
                            // OnSubsystemRestart callback to notify the framework that it should
                            // trigger Wi-Fi recovery.
                            error!("Failed to create client iface: {}", e);
                            info!("Resetting PHY {}", chip_id);
                            if let Err(e) = iface_manager.reset_phy(chip_id).await {
                                error!("Failed to reset PHY: {}", e);
                                if let Err(e) = responder.send(Err(zx::sys::ZX_ERR_INTERNAL)) {
                                    error!(
                                        "Failed to send CreateStaIface response on PHY reset failure: {}",
                                        e
                                    );
                                }

                                // If interfaces cannot be created and the PHY cannot be reset, WLAN
                                // cannot be controlled.  In this case, wlanix should exit.
                                panic!("Unable to create interfaces or reset PHY.");
                            }

                            let mut state = state.lock();
                            maybe_run_callback(
                                "WifiEventCallbackProxy::OnSubsystemRestart",
                                |callback_proxy| {
                                    callback_proxy.on_subsystem_restart(
                                        fidl_wlanix::WifiEventCallbackOnSubsystemRestartRequest {
                                            status: Some(zx::sys::ZX_ERR_INTERNAL),
                                            ..Default::default()
                                        },
                                    )
                                },
                                &mut state.callback,
                            );

                            responder
                                .send(Err(zx::sys::ZX_ERR_INTERNAL))
                                .context("send CreateStaIface response")?;
                        }
                    }
                }
                None => {
                    responder
                        .send(Err(zx::sys::ZX_ERR_INVALID_ARGS))
                        .context("send CreateStaIface response")?;
                }
            }
        }
        fidl_wlanix::WifiChipRequest::GetStaIfaceNames { responder } => {
            // TODO(b/323586414): Unit test once we actually support this.
            debug!("fidl_wlanix::WifiChipRequest::GetStaIfaceNames");
            let ifaces = iface_manager.list_ifaces();
            // TODO(b/298030634): Serve actual interface names.
            let response = fidl_wlanix::WifiChipGetStaIfaceNamesResponse {
                iface_names: Some(vec![IFACE_NAME.to_string(); ifaces.len()]),
                ..Default::default()
            };
            responder.send(&response).context("send GetStaIfaceNames response")?;
        }
        fidl_wlanix::WifiChipRequest::GetStaIface { payload, responder } => {
            // TODO(b/323586414): Unit test once we actually support this.
            debug!("fidl_wlanix::WifiChipRequest::GetStaIface");
            let wake_lease = power_manager.take_wake_lease("wlanix-get-iface").await;
            match payload.iface {
                Some(iface) => {
                    // TODO(b/298030634): Use the iface name to identify the correct iface here.
                    let reqs = iface.into_stream();
                    let ifaces = iface_manager.list_ifaces();
                    if let Some(&iface_id) = ifaces.first() {
                        responder.send(Ok(())).context("send GetStaIface response")?;
                        // Drop the wake lease before the long-running serve_wifi_sta_iface
                        // task takes over.
                        drop(wake_lease);
                        serve_wifi_sta_iface(
                            iface_id,
                            Arc::clone(&iface_manager),
                            Arc::clone(&power_manager),
                            Arc::clone(&state),
                            reqs,
                        )
                        .await;
                    } else {
                        warn!("No iface available for GetStaIface.");
                        responder
                            .send(Err(zx::sys::ZX_ERR_INVALID_ARGS))
                            .context("send GetStaIface response")?;
                    }
                }
                None => {
                    responder
                        .send(Err(zx::sys::ZX_ERR_INVALID_ARGS))
                        .context("send GetStaIface response")?;
                }
            }
        }
        fidl_wlanix::WifiChipRequest::RemoveStaIface { payload: _, responder, .. } => {
            info!("fidl_wlanix::WifiChipRequest::RemoveStaIface");
            let _wake_lease = power_manager.take_wake_lease("wlanix-remove-iface").await;
            // TODO(b/298030634): Use the iface name to identify the correct iface here.
            let ifaces = iface_manager.list_ifaces();
            if let Some(&iface_id) = ifaces.first() {
                info!("Removing iface {}", iface_id);
                match iface_manager.destroy_iface(iface_id).await {
                    Ok(()) => {
                        state.lock().on_sta_iface_removed();
                        telemetry_sender.send(TelemetryEvent::ClientIfaceDestroyed { iface_id });
                        responder.send(Ok(())).context("send RemoveStaIface response")?;
                    }
                    Err(e) => {
                        error!("Failed to remove iface: {}", e);
                        telemetry_sender.send(TelemetryEvent::IfaceDestructionFailure);
                        responder
                            .send(Err(zx::sys::ZX_ERR_NOT_SUPPORTED))
                            .context("send RemoveStaIface response")?;
                    }
                }
            } else {
                warn!("No iface available to remove.");
                responder
                    .send(Err(zx::sys::ZX_ERR_INVALID_ARGS))
                    .context("send RemoveStaIface response")?;
            }
        }
        fidl_wlanix::WifiChipRequest::SetCountryCode { payload, responder } => {
            info!("fidl_wlanix::WifiChipRequest::SetCountryCode");
            let result = match payload.code {
                Some(code) => iface_manager.set_country(chip_id, code).await.map_err(|e| {
                    error!("Failed to set country code {:?} in phy: {}", code, e);
                    zx::sys::ZX_ERR_INTERNAL
                }),
                None => {
                    error!("SetCountryCode missing country code");
                    Err(zx::sys::ZX_ERR_INVALID_ARGS)
                }
            };
            responder.send(result).context("send SetCountryCode response")?;
        }
        // TODO(https://fxbug.dev/366027488): GetAvailableModes is hardcoded.
        fidl_wlanix::WifiChipRequest::GetAvailableModes { responder } => {
            info!("fidl_wlanix::WifiChipRequest::GetAvailableModes");
            let response = fidl_wlanix::WifiChipGetAvailableModesResponse {
                chip_modes: Some(vec![fidl_wlanix::ChipMode {
                    id: Some(chip_id as u32),
                    available_combinations: Some(vec![fidl_wlanix::ChipConcurrencyCombination {
                        limits: Some(vec![fidl_wlanix::ChipConcurrencyCombinationLimit {
                            types: Some(vec![fidl_wlanix::IfaceConcurrencyType::Sta]),
                            max_ifaces: Some(1),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }]),
                ..Default::default()
            };
            responder.send(&response).context("send GetAvailableModes response")?;
        }
        fidl_wlanix::WifiChipRequest::GetId { responder } => {
            info!("fidl_wlanix::WifiChipRequest::GetId");
            let response = fidl_wlanix::WifiChipGetIdResponse {
                id: Some(chip_id as u32),
                ..Default::default()
            };
            responder.send(&response).context("send GetId response")?;
        }
        // TODO(https://fxbug.dev/366028666): GetMode is hardcoded.
        fidl_wlanix::WifiChipRequest::GetMode { responder } => {
            debug!("fidl_wlanix::WifiChipRequest::GetMode");
            let response =
                fidl_wlanix::WifiChipGetModeResponse { mode: Some(0), ..Default::default() };
            responder.send(&response).context("send GetMode response")?;
        }
        // TODO(https://fxbug.dev/366027491): GetCapabilities is hardcoded.
        fidl_wlanix::WifiChipRequest::GetCapabilities { responder } => {
            debug!("fidl_wlanix::WifiChipRequest::GetCapabilities");
            let response = fidl_wlanix::WifiChipGetCapabilitiesResponse {
                capabilities_mask: Some(0),
                ..Default::default()
            };
            responder.send(&response).context("send GetCapabilities response")?;
        }
        fidl_wlanix::WifiChipRequest::TriggerSubsystemRestart { responder } => {
            info!("fidl_wlanix::WifiChipRequest::TriggerSubsystemRestart");

            // Request a PHY reset for the specified ID.
            let result = iface_manager.reset_phy(chip_id).await;

            // Notify telemetry that the reset has been triggered.
            telemetry_sender.send(TelemetryEvent::RecoveryEvent);
            telemetry_sender.send(TelemetryEvent::RecoveryResult {
                result: if result.is_ok() { Ok(()) } else { Err(()) },
            });

            // Notify listeners of the reset if it was successful.
            if result.is_ok() {
                let mut state_lock = state.lock();
                maybe_run_callback(
                    "WifiEventCallback::OnSubsystemRestart",
                    |callback_proxy| {
                        callback_proxy.on_subsystem_restart(
                            fidl_wlanix::WifiEventCallbackOnSubsystemRestartRequest {
                                status: Some(zx::sys::ZX_OK),
                                ..Default::default()
                            },
                        )
                    },
                    &mut state_lock.callback,
                );
            } else {
                warn!("Reset failed on PHY {}", chip_id);
            }

            // Send the result of the reset to the caller.
            responder
                .send(result.map_err(|e| match e.downcast_ref::<zx::Status>() {
                    Some(status) => status.into_raw(),
                    None => zx::Status::INTERNAL.into_raw(),
                }))
                .context("send TriggerSubsystemRestart response")?;
        }
        fidl_wlanix::WifiChipRequest::ResetTxPowerScenario { responder } => {
            if let Err(e) = iface_manager.reset_tx_power_scenario(chip_id).await {
                warn!("{}", e);
            }
            responder.send().context("send ResetTxPowerScenario responder")?;
        }

        fidl_wlanix::WifiChipRequest::SelectTxPowerScenario { scenario, responder } => {
            if let Some(scenario) = wifi_chip_tx_power_scenario_to_internal(scenario) {
                if let Err(e) = iface_manager.set_tx_power_scenario(chip_id, scenario).await {
                    warn!("{}", e);
                }
                responder.send().context("send SetTxPowerScenario responder")?;
            }
        }
        fidl_wlanix::WifiChipRequest::_UnknownMethod { ordinal, .. } => {
            warn!("Unknown WifiChipRequest ordinal: {}", ordinal);
        }
    }
    Ok(())
}

async fn serve_wifi_chip<I: IfaceManager, P: PowerManager>(
    chip_id: u16,
    reqs: fidl_wlanix::WifiChipRequestStream,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    state: Arc<Mutex<WifiState>>,
) {
    reqs.for_each_concurrent(None, |req| async {
        match req {
            Ok(req) => {
                if let Err(e) = handle_wifi_chip_request(
                    req,
                    chip_id,
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    telemetry_sender.clone(),
                    Arc::clone(&state),
                )
                .await
                {
                    warn!("Failed to handle WifiChipRequest: {}", e);
                }
            }
            Err(e) => {
                error!("Wifi chip request stream failed: {}", e);
            }
        }
    })
    .await;
}

fn wifi_chip_tx_power_scenario_to_internal(
    scenario: fidl_wlanix::WifiChipTxPowerScenario,
) -> Option<fidl_internal::TxPowerScenario> {
    match scenario {
        fidl_wlanix::WifiChipTxPowerScenario::VoiceCall => {
            Some(fidl_internal::TxPowerScenario::VoiceCall)
        }
        fidl_wlanix::WifiChipTxPowerScenario::OnBodyCellOff => {
            Some(fidl_internal::TxPowerScenario::BodyCellOff)
        }
        fidl_wlanix::WifiChipTxPowerScenario::OnBodyCellOn => {
            Some(fidl_internal::TxPowerScenario::BodyCellOn)
        }
        fidl_wlanix::WifiChipTxPowerScenario::OnHeadCellOff => {
            Some(fidl_internal::TxPowerScenario::HeadCellOff)
        }
        fidl_wlanix::WifiChipTxPowerScenario::OnHeadCellOn => {
            Some(fidl_internal::TxPowerScenario::HeadCellOn)
        }
        other => {
            warn!("Unexpected power scenario: {:?}", other);
            None
        }
    }
}

fn maybe_run_callback<T: fidl::endpoints::Proxy>(
    event_name: &'static str,
    callback_fn: impl FnOnce(&T) -> Result<(), fidl::Error>,
    callback: &mut Option<T>,
) {
    let dropped = callback.take_if(|c| c.is_closed());
    if dropped.is_some() {
        warn!("Dropped {} proxy because channel is closed", T::Protocol::DEBUG_NAME);
    }
    if let Some(callback) = callback
        && let Err(e) = callback_fn(callback)
    {
        warn!("Failed sending {} event: {}", event_name, e);
    }
}

trait MulticastProxySet {
    const NAME: &'static str;

    fn proxies(&mut self) -> &mut Vec<fidl_wlanix::Nl80211MulticastProxy>;

    fn add_proxy(&mut self, proxy: fidl_wlanix::Nl80211MulticastProxy) {
        self.proxies().retain(|p| !p.is_closed());
        self.proxies().push(proxy);
    }

    fn send(&mut self, mut msg_fn: impl FnMut() -> fidl_wlanix::Nl80211MulticastMessageRequest) {
        self.proxies().retain(|proxy| {
            if proxy.is_closed() {
                false
            } else {
                match proxy.message(msg_fn()) {
                    Ok(()) => true,
                    Err(fidl::Error::ClientChannelClosed { .. }) => false,
                    Err(e) => {
                        warn!("Failed sending {} multicast message: {}", Self::NAME, e);
                        true
                    }
                }
            }
        });
    }
}

#[derive(Default)]
struct ScanMulticastProxySet {
    proxies: Vec<fidl_wlanix::Nl80211MulticastProxy>,
}

impl MulticastProxySet for ScanMulticastProxySet {
    const NAME: &'static str = "scan";

    fn proxies(&mut self) -> &mut Vec<fidl_wlanix::Nl80211MulticastProxy> {
        &mut self.proxies
    }
}

impl ScanMulticastProxySet {
    fn send_new_scan_results(&mut self, iface_id: u32, wake_lease: Option<&WakeLease>) {
        self.send(|| fidl_wlanix::Nl80211MulticastMessageRequest {
            message: Some(build_nl80211_message(
                Nl80211Cmd::NewScanResults,
                vec![Nl80211Attr::IfaceIndex(iface_id)],
            )),
            wake_lease: wake_lease.and_then(WakeLease::duplicate_token),
            ..Default::default()
        });
    }

    fn send_scan_aborted(&mut self, iface_id: u32, wake_lease: Option<&WakeLease>) {
        self.send(|| fidl_wlanix::Nl80211MulticastMessageRequest {
            message: Some(build_nl80211_message(
                Nl80211Cmd::ScanAborted,
                vec![Nl80211Attr::IfaceIndex(iface_id)],
            )),
            wake_lease: wake_lease.and_then(WakeLease::duplicate_token),
            ..Default::default()
        });
    }

    fn send_sched_scan_results(&mut self, iface_id: u32, wake_lease: Option<&WakeLease>) {
        self.send(|| fidl_wlanix::Nl80211MulticastMessageRequest {
            message: Some(build_nl80211_message(
                Nl80211Cmd::SchedScanResults,
                vec![Nl80211Attr::IfaceIndex(iface_id)],
            )),
            wake_lease: wake_lease.and_then(WakeLease::duplicate_token),
            ..Default::default()
        });
    }

    fn send_sched_scan_stopped(&mut self, iface_id: u32, wake_lease: Option<&WakeLease>) {
        self.send(|| fidl_wlanix::Nl80211MulticastMessageRequest {
            message: Some(build_nl80211_message(
                Nl80211Cmd::SchedScanStopped,
                vec![Nl80211Attr::IfaceIndex(iface_id)],
            )),
            wake_lease: wake_lease.and_then(WakeLease::duplicate_token),
            ..Default::default()
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.proxies.len()
    }
}

#[derive(Default)]
struct MlmeMulticastProxySet {
    proxies: Vec<fidl_wlanix::Nl80211MulticastProxy>,
}

impl MulticastProxySet for MlmeMulticastProxySet {
    const NAME: &'static str = "mlme";

    fn proxies(&mut self) -> &mut Vec<fidl_wlanix::Nl80211MulticastProxy> {
        &mut self.proxies
    }
}

impl MlmeMulticastProxySet {
    fn send_disconnect(&mut self, iface_id: u32, mac: [u8; 6], wake_lease: Option<&WakeLease>) {
        self.send(|| fidl_wlanix::Nl80211MulticastMessageRequest {
            message: Some(build_nl80211_message(
                Nl80211Cmd::Disconnect,
                vec![Nl80211Attr::IfaceIndex(iface_id), Nl80211Attr::Mac(mac)],
            )),
            wake_lease: wake_lease.and_then(WakeLease::duplicate_token),
            ..Default::default()
        });
    }

    fn send_connect(
        &mut self,
        iface_id: u32,
        mac: [u8; 6],
        status_code: u16,
        wake_lease: Option<&WakeLease>,
    ) {
        self.send(|| fidl_wlanix::Nl80211MulticastMessageRequest {
            message: Some(build_nl80211_message(
                Nl80211Cmd::Connect,
                vec![
                    Nl80211Attr::IfaceIndex(iface_id),
                    Nl80211Attr::Mac(mac),
                    Nl80211Attr::StatusCode(status_code),
                ],
            )),
            wake_lease: wake_lease.and_then(WakeLease::duplicate_token),
            ..Default::default()
        });
    }
}

#[derive(Default)]
struct RegulatoryMulticastProxySet {
    proxies: Vec<fidl_wlanix::Nl80211MulticastProxy>,
}

impl MulticastProxySet for RegulatoryMulticastProxySet {
    const NAME: &'static str = "regulatory";

    fn proxies(&mut self) -> &mut Vec<fidl_wlanix::Nl80211MulticastProxy> {
        &mut self.proxies
    }
}

impl RegulatoryMulticastProxySet {
    fn send_regulatory_event(&mut self, alpha2: [u8; 2]) {
        // Fuchsia has used "WW" by convention, but the more broadly accepted value
        // for worldwide is "00".  Report that instead.
        let reg_domain = if alpha2 == COUNTRY_CODE_WORLDWIDE_FUCHSIA {
            info!("Converting country code from WW to 00 for RegChange event.");
            COUNTRY_CODE_WORLDWIDE_COMMON
        } else {
            alpha2
        };

        // Regulatory domain type 0 is country, 1 is world.
        let reg_type = if reg_domain == COUNTRY_CODE_WORLDWIDE_COMMON { 1 } else { 0 };

        self.send(|| fidl_wlanix::Nl80211MulticastMessageRequest {
            message: Some(build_nl80211_message(
                Nl80211Cmd::RegChange,
                vec![
                    Nl80211Attr::RegulatoryRegionAlpha2(reg_domain),
                    Nl80211Attr::RegulatoryRegionType(reg_type),
                ],
            )),
            ..Default::default()
        })
    }
}

#[derive(Default)]
struct WifiState {
    started: bool,
    callback: Option<fidl_wlanix::WifiEventCallbackProxy>,
    sta_iface_callback: Option<fidl_wlanix::WifiStaIfaceEventCallbackProxy>,
    sta_iface_abort_handles: Vec<future::AbortHandle>,
    rssi_monitor_cmd_id: Option<i32>,
    scan_multicast_proxies: ScanMulticastProxySet,
    mlme_multicast_proxies: MlmeMulticastProxySet,
    power_dependency_leases: HashMap<
        u16,
        (fidl_fuchsia_power_broker::DependencyToken, fidl_fuchsia_power_broker::LeaseToken),
    >,
    regulatory_multicast_proxies: RegulatoryMulticastProxySet,
}

impl WifiState {
    fn on_sta_iface_removed(&mut self) {
        self.sta_iface_callback = None;
        self.rssi_monitor_cmd_id = None;
        for abort_handle in self.sta_iface_abort_handles.drain(..) {
            abort_handle.abort();
        }
    }

    fn on_wifi_stopped(&mut self) {
        self.on_sta_iface_removed();
        self.started = false;
        self.power_dependency_leases.clear();
    }
}

async fn handle_wifi_request<I: IfaceManager, P: PowerManager>(
    req: fidl_wlanix::WifiRequest,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
) -> Result<(), Error> {
    match req {
        fidl_wlanix::WifiRequest::RegisterEventCallback { payload, .. } => {
            info!("fidl_wlanix::WifiRequest::RegisterEventCallback");
            if let Some(callback) = payload.callback
                && state.lock().callback.replace(callback.into_proxy()).is_some()
            {
                warn!("Replaced a WifiEventCallbackProxy when there's one existing");
            }
        }
        fidl_wlanix::WifiRequest::Start { responder } => {
            info!("fidl_wlanix::WifiRequest::Start");
            let _wake_lease = power_manager.take_wake_lease("wlanix-power-up").await;
            let mut result: Result<(), i32> = Ok(());
            let mut all_phys_powered_up: bool = true;
            let phy_ids = iface_manager.list_phys().await?;
            for phy_id in phy_ids {
                // Query the PHY driver for its power element dependency token. When the driver
                // doesn't support control via power elements, this will return None.
                let power_elem_dependency_token = iface_manager
                    .get_power_element_dependency_token(phy_id)
                    .await
                    .inspect_err(|e| {
                        warn!("Failed to get power dependency token for phy {}: {}", phy_id, e);
                    })
                    .ok();
                // Duplicate the dependency token (if it's not None) so we can keep a copy.
                let token_dup = power_elem_dependency_token.as_ref().and_then(|token| {
                    token
                        .duplicate_handle(zx::Rights::SAME_RIGHTS)
                        .inspect_err(|e| {
                            warn!("Failed to duplicate token: {}", e);
                            all_phys_powered_up = false;
                        })
                        .ok()
                });
                // If we've gotten tokens (i.e. the driver support power elements), acquire an
                // active lease on the power element.
                if let (Some(token_dup), Some(token_orig)) =
                    (token_dup, power_elem_dependency_token)
                {
                    let lease_name = format!("wlanix-phy-{}-dependency", phy_id);
                    match power_manager
                        .power_element_lease(&lease_name, token_orig, PowerLevel::Active)
                        .await
                    {
                        Ok(lease_token_local) => {
                            // Retain the active lease to keep the hardware powered.
                            // Also hold a copy of the dependency token, so subsequent
                            // suspend/resume transitions can take leases without querying the
                            // driver again. Key by phy_id so repeated Start calls replace
                            // any existing active lease for the PHY.
                            state
                                .lock()
                                .power_dependency_leases
                                .insert(phy_id, (token_dup, lease_token_local));
                        }
                        Err(e) => {
                            warn!(
                                "Failed to acquire power dependency lease {:?} for phy {}: {:?}",
                                lease_name, phy_id, e
                            );
                            all_phys_powered_up = false;
                        }
                    }
                } else {
                    // Power elements are unsupported or unavailable on this PHY; proceed unmanaged.
                    info!("Skipping power element leases due to missing dependency token")
                }
            }

            // Check that we were able to start all phys
            let mut state = state.lock();
            if all_phys_powered_up {
                state.started = true;
                maybe_run_callback(
                    "WifiEventCallbackProxy::OnStart",
                    fidl_wlanix::WifiEventCallbackProxy::on_start,
                    &mut state.callback,
                );
                let event = wlan_telemetry::ClientConnectionsToggleEvent::Enabled;
                telemetry_sender.send(TelemetryEvent::ClientConnectionsToggle { event });
            } else {
                // At least one phy failed to power up, return error and power them all down
                result = Err(zx::sys::ZX_ERR_BAD_STATE);
                telemetry_sender.send(TelemetryEvent::ChipPowerUpFailure);
                state.on_wifi_stopped();
            }
            responder.send(result).context("send Start response")?;
        }

        fidl_wlanix::WifiRequest::Stop { responder } => {
            info!("fidl_wlanix::WifiRequest::Stop");
            let _wake_lease = power_manager.take_wake_lease("wlanix-power-down").await;
            // Tear down all ifaces.
            for iface in iface_manager.list_ifaces() {
                if let Err(e) = iface_manager.destroy_iface(iface).await {
                    telemetry_sender.send(TelemetryEvent::IfaceDestructionFailure);
                    error!(
                        "Failed to destroy iface {} in response to WifiRequest::Stop: {}",
                        iface, e
                    );
                } else {
                    info!("Successfully deleted iface {}", iface);
                }
            }
            let mut state = state.lock();
            state.on_wifi_stopped();
            // Inform the HAL and telemetry
            maybe_run_callback(
                "WifiEventCallbackProxy::OnStop",
                fidl_wlanix::WifiEventCallbackProxy::on_stop,
                &mut state.callback,
            );
            let event = wlan_telemetry::ClientConnectionsToggleEvent::Disabled;
            telemetry_sender.send(TelemetryEvent::ClientConnectionsToggle { event });
            responder.send(Ok(())).context("send Stop response")?;
        }

        fidl_wlanix::WifiRequest::GetState { responder } => {
            debug!("fidl_wlanix::WifiRequest::GetState");
            let response = fidl_wlanix::WifiGetStateResponse {
                is_started: Some(state.lock().started),
                ..Default::default()
            };
            responder.send(&response).context("send GetState response")?;
        }
        fidl_wlanix::WifiRequest::GetChipIds { responder } => {
            debug!("fidl_wlanix::WifiRequest::GetChipIds");
            let phy_ids = iface_manager.list_phys().await?;
            let response = fidl_wlanix::WifiGetChipIdsResponse {
                chip_ids: Some(phy_ids.into_iter().map(Into::into).collect()),
                ..Default::default()
            };
            responder.send(&response).context("send GetChipIds response")?;
        }
        fidl_wlanix::WifiRequest::GetChip { payload, responder } => {
            debug!("fidl_wlanix::WifiRequest::GetChip - chip_id {:?}", payload.chip_id);
            match (payload.chip_id, payload.chip) {
                (Some(chip_id), Some(chip)) => {
                    let chip_stream = chip.into_stream();
                    match u16::try_from(chip_id) {
                        Ok(chip_id) => {
                            responder.send(Ok(())).context("send GetChip response")?;
                            serve_wifi_chip(
                                chip_id,
                                chip_stream,
                                iface_manager,
                                power_manager,
                                telemetry_sender,
                                Arc::clone(&state),
                            )
                            .await;
                        }
                        Err(_e) => {
                            warn!("fidl_wlanix::WifiRequest::GetChip chip_id > u16::MAX");
                            responder
                                .send(Err(zx::sys::ZX_ERR_INVALID_ARGS))
                                .context("send GetChip response")?;
                        }
                    }
                }
                _ => {
                    warn!("No chip_id or chip in fidl_wlanix::WifiRequest::GetChip");
                    responder
                        .send(Err(zx::sys::ZX_ERR_INVALID_ARGS))
                        .context("send GetChip response")?;
                }
            }
        }
        fidl_wlanix::WifiRequest::_UnknownMethod { ordinal, .. } => {
            warn!("Unknown WifiRequest ordinal: {}", ordinal);
        }
    }
    Ok(())
}

async fn serve_wifi<I: IfaceManager, P: PowerManager>(
    reqs: fidl_wlanix::WifiRequestStream,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
) {
    reqs.for_each_concurrent(None, |req| async {
        match req {
            Ok(req) => {
                if let Err(e) = handle_wifi_request(
                    req,
                    Arc::clone(&state),
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    telemetry_sender.clone(),
                )
                .await
                {
                    warn!("Failed to handle WifiRequest: {}", e);
                }
            }
            Err(e) => {
                error!("Wifi request stream failed: {}", e);
            }
        }
    })
    .await;
}

struct SupplicantStaNetworkState {
    network_id: NetworkId,
    ssid: Option<Vec<u8>>,
    credential: Credential,
    bssid: Option<Bssid>,
    // This is set through the HAL. If it is not set, there will be no restrictions on the security
    // type used.
    key_mgmt: Option<fidl_wlanix::KeyMgmtMask>,
}

impl Default for SupplicantStaNetworkState {
    fn default() -> Self {
        Self {
            network_id: NetworkId::default(),
            ssid: None,
            credential: Credential::None,
            bssid: None,
            key_mgmt: None,
        }
    }
}

struct SupplicantStaIfaceState {
    callback: Option<fidl_wlanix::SupplicantStaIfaceCallbackProxy>,
}

struct ConnectionContext {
    stream: fidl_sme::ConnectTransactionEventStream,
    original_bss_desc: Box<BssDescription>,
    most_recent_connect_time: fasync::BootInstant,
    current_channel: Channel,
    _connection_guard: ConnectionGuard,
}

fn send_disconnect_event<C: ClientIface>(
    source: &fidl_sme::DisconnectSource,
    ctx: &ConnectionContext,
    sta_iface_state: &mut SupplicantStaIfaceState,
    wifi_state: &mut WifiState,
    iface: &C,
    iface_id: u16,
    wake_lease: Option<&WakeLease>,
) {
    // We expect both an OnDisconnected and an OnStateChanged event.
    let (locally_generated, reason_code) = match source {
        fidl_sme::DisconnectSource::Ap(cause) => (false, cause.reason_code),
        fidl_sme::DisconnectSource::Mlme(cause) => (true, cause.reason_code),
        fidl_sme::DisconnectSource::User(user_reason) => {
            warn!("Disconnected by user with reason: {:?}", user_reason);
            (true, fidl_fuchsia_wlan_ieee80211::ReasonCode::UnspecifiedReason)
        }
    };
    let disconnected_event = fidl_wlanix::SupplicantStaIfaceCallbackOnDisconnectedRequest {
        bssid: Some(ctx.original_bss_desc.bssid.to_array()),
        locally_generated: Some(locally_generated),
        reason_code: Some(reason_code),
        wake_lease: wake_lease.and_then(WakeLease::duplicate_token),
        ..Default::default()
    };
    maybe_run_callback(
        "SupplicantStaIfaceCallbackProxy::onDisconnected",
        |callback_proxy| callback_proxy.on_disconnected(disconnected_event),
        &mut sta_iface_state.callback,
    );
    let state_changed_event = fidl_wlanix::SupplicantStaIfaceCallbackOnStateChangedRequest {
        new_state: Some(fidl_wlanix::StaIfaceCallbackState::Disconnected),
        bssid: Some(ctx.original_bss_desc.bssid.to_array()),
        // TODO(b/316034688): do we need to keep track of actual id?
        id: Some(1),
        ssid: Some(ctx.original_bss_desc.ssid.to_vec()),
        wake_lease: wake_lease.and_then(WakeLease::duplicate_token),
        ..Default::default()
    };
    maybe_run_callback(
        "SupplicantStaIfaceCallbackProxy::onStateChanged",
        |callback_proxy| callback_proxy.on_state_changed(state_changed_event),
        &mut sta_iface_state.callback,
    );
    // Also communicate the state change via nl80211.
    wifi_state.mlme_multicast_proxies.send_disconnect(
        iface_id.into(),
        ctx.original_bss_desc.bssid.to_array(),
        wake_lease,
    );
    // Disconnection automatically invalidates any rssi monitor (and rssi
    // monitoring cannot be started without a valid connection).
    wifi_state.rssi_monitor_cmd_id = None;

    // Let iface know about disconnect so it clears any intermediate state
    iface.on_disconnect(ctx.original_bss_desc.bssid, source);
}

fn send_state_changed_event(
    new_state: fidl_wlanix::StaIfaceCallbackState,
    bssid: Bssid,
    ssid: &Ssid,
    sta_iface_state: &mut SupplicantStaIfaceState,
    wake_lease: Option<&WakeLease>,
) {
    let event = fidl_wlanix::SupplicantStaIfaceCallbackOnStateChangedRequest {
        new_state: Some(new_state),
        bssid: Some(bssid.to_array()),
        // TODO(b/316034688): do we need to keep track of actual id?
        id: Some(1),
        ssid: Some(ssid.to_vec()),
        wake_lease: wake_lease.and_then(WakeLease::duplicate_token),
        ..Default::default()
    };
    maybe_run_callback(
        "SupplicantStaIfaceCallbackProxy::onStateChanged",
        |callback_proxy| callback_proxy.on_state_changed(event),
        &mut sta_iface_state.callback,
    );
}

// Send the events Android expects for a WPA/WPA2-PSK bad credentials failure;
// the state events are needed for Android to properly recognize bad credentials.
// SME handles association and the 4-way handshake internally and only reports the
// final connect result, so wlanix synthesizes those steps here.
fn send_wpa_psk_bad_credential_events(
    bssid: Bssid,
    ssid: &Ssid,
    sta_iface_state: &mut SupplicantStaIfaceState,
    wake_lease: Option<&WakeLease>,
) {
    send_state_changed_event(
        fidl_wlanix::StaIfaceCallbackState::FourwayHandshake,
        bssid,
        ssid,
        sta_iface_state,
        wake_lease,
    );
    let disconnected_event = fidl_wlanix::SupplicantStaIfaceCallbackOnDisconnectedRequest {
        bssid: Some(bssid.to_array()),
        locally_generated: Some(true),
        reason_code: Some(fidl_ieee80211::ReasonCode::FourwayHandshakeTimeout),
        wake_lease: wake_lease.and_then(WakeLease::duplicate_token),
        ..Default::default()
    };
    maybe_run_callback(
        "SupplicantStaIfaceCallbackProxy::onDisconnected",
        |callback_proxy| callback_proxy.on_disconnected(disconnected_event),
        &mut sta_iface_state.callback,
    );
    send_state_changed_event(
        fidl_wlanix::StaIfaceCallbackState::Disconnected,
        bssid,
        ssid,
        sta_iface_state,
        wake_lease,
    );
}

#[allow(clippy::too_many_arguments)]
async fn handle_client_connect_transactions<C: ClientIface + 'static, P: PowerManager>(
    mut ctx: ConnectionContext,
    sta_iface_state: Arc<Mutex<SupplicantStaIfaceState>>,
    wifi_state: Arc<Mutex<WifiState>>,
    telemetry_sender: TelemetrySender,
    iface: Arc<C>,
    iface_id: u16,
    power_manager: Arc<P>,
) {
    // If we receive a disconnect but attempt to reconnect, we will deliver the
    // disconnect event later if the reconnect attempt fails.
    let mut disconnect_with_ongoing_reconnect: Option<fidl_sme::DisconnectSource> = None;

    loop {
        // The transaction stream will exit cleanly when the connection has fully terminated.
        let req = match ctx.stream.next().await {
            Some(req) => req,
            None => return,
        };
        match req {
            Ok(fidl_sme::ConnectTransactionEvent::OnConnectResult {
                result,
                wake_lease: sme_wake_lease,
            }) => {
                let wake_lease =
                    power_manager.take_wake_lease(PROCESS_CONNECT_RESULT_WAKE_LEASE).await;
                drop(sme_wake_lease);
                match (disconnect_with_ongoing_reconnect.as_ref(), result.is_reconnect) {
                    (Some(info), true) => {
                        if result.code == fidl_fuchsia_wlan_ieee80211::StatusCode::Success {
                            ctx.most_recent_connect_time = fasync::BootInstant::now();
                            info!("Successfully reconnected after disconnect");
                        } else {
                            send_disconnect_event(
                                info,
                                &ctx,
                                &mut sta_iface_state.lock(),
                                &mut wifi_state.lock(),
                                &*iface,
                                iface_id,
                                wake_lease.as_ref(),
                            );
                        }
                        disconnect_with_ongoing_reconnect = None;
                    }
                    (Some(_), false) => {
                        error!("Received non-reconnect connect result while reconnecting")
                    }

                    (None, true) => error!("Received reconnect result while not reconnecting"),
                    (None, false) => error!(
                        "Received unexpected connect result after connection already established."
                    ),
                }
            }
            Ok(fidl_sme::ConnectTransactionEvent::OnRoamResult {
                result,
                wake_lease: sme_wake_lease,
            }) => {
                let wake_lease =
                    power_manager.take_wake_lease(PROCESS_ROAM_RESULT_WAKE_LEASE).await;
                drop(sme_wake_lease);
                match result.status_code {
                    fidl_fuchsia_wlan_ieee80211::StatusCode::Success => {
                        info!("Connection roamed successfully");
                        // TODO(https://fxbug.dev/352557875): Plumb SME RoamResult into wlanix.
                    }
                    _ => {
                        info!("Connection failed to roam");
                        let source = match result.disconnect_info {
                            Some(disconnect_info) => disconnect_info.disconnect_source,
                            None => {
                                error!(
                                    "RoamResult indicates failure, but disconnect source is missing"
                                );
                                fidl_sme::DisconnectSource::Mlme(fidl_sme::DisconnectCause {
                                    mlme_event_name:
                                        fidl_sme::DisconnectMlmeEventName::RoamResultIndication,
                                    reason_code:
                                        fidl_fuchsia_wlan_ieee80211::ReasonCode::UnspecifiedReason,
                                })
                            }
                        };
                        let connected_duration =
                            fasync::BootInstant::now() - ctx.most_recent_connect_time;
                        iface.report_disconnect(
                            ctx.original_bss_desc.bssid,
                            &source,
                            connected_duration,
                        );
                        send_disconnect_event(
                            &source,
                            &ctx,
                            &mut sta_iface_state.lock(),
                            &mut wifi_state.lock(),
                            &*iface,
                            iface_id,
                            wake_lease.as_ref(),
                        );
                    }
                }
            }
            Ok(fidl_sme::ConnectTransactionEvent::OnDisconnect {
                info,
                wake_lease: sme_wake_lease,
            }) => {
                let wake_lease = power_manager.take_wake_lease(PROCESS_DISCONNECT_WAKE_LEASE).await;
                drop(sme_wake_lease);
                let connected_duration = fasync::BootInstant::now() - ctx.most_recent_connect_time;
                let (current_rssi_dbm, current_snr_db) =
                    iface.get_connected_network().map(|n| (n.rssi, n.snr)).unwrap_or((
                        ctx.original_bss_desc.rssi_dbm,
                        Some(ctx.original_bss_desc.snr_db),
                    ));
                telemetry_sender.send(TelemetryEvent::Disconnect {
                    info: wlan_telemetry::DisconnectInfo {
                        iface_id,
                        connected_duration,
                        is_sme_reconnecting: info.is_sme_reconnecting,
                        disconnect_source: info.disconnect_source,
                        original_bss_desc: ctx.original_bss_desc.clone(),
                        current_rssi_dbm,
                        current_snr_db,
                        current_channel: ctx.current_channel,
                    },
                });
                iface.report_disconnect(
                    ctx.original_bss_desc.bssid,
                    &info.disconnect_source,
                    connected_duration,
                );
                if info.is_sme_reconnecting {
                    info!("Connection interrupted, awaiting reconnect: {:?}", info);
                    disconnect_with_ongoing_reconnect = Some(info.disconnect_source);
                } else {
                    info!(
                        "Connection terminated by disconnect, lasted {:?}: {:?}",
                        connected_duration, info
                    );
                    send_disconnect_event(
                        &info.disconnect_source,
                        &ctx,
                        &mut sta_iface_state.lock(),
                        &mut wifi_state.lock(),
                        &*iface,
                        iface_id,
                        wake_lease.as_ref(),
                    );
                    disconnect_with_ongoing_reconnect = None;
                }
            }
            Ok(fidl_sme::ConnectTransactionEvent::OnSignalReport { .. }) => {}
            Ok(fidl_sme::ConnectTransactionEvent::OnRssiThresholdBreached {
                cur_rssi_dbm,
                wake_lease: sme_wake_lease,
            }) => {
                let wake_lease =
                    power_manager.take_wake_lease(PROCESS_RSSI_THRESHOLD_BREACHED_WAKE_LEASE).await;
                drop(sme_wake_lease);
                iface.on_rssi_threshold_breached(cur_rssi_dbm);
                let mut wifi_state = wifi_state.lock();
                if let Some(cmd_id) = wifi_state.rssi_monitor_cmd_id {
                    let event =
                        fidl_wlanix::WifiStaIfaceEventCallbackOnRssiThresholdBreachedRequest {
                            cmd_id: Some(cmd_id),
                            curr_bssid: Some(ctx.original_bss_desc.bssid.to_array()),
                            curr_rssi_dbm: Some(cur_rssi_dbm),
                            wake_lease: wake_lease.as_ref().and_then(WakeLease::duplicate_token),
                            ..Default::default()
                        };
                    maybe_run_callback(
                        "WifiStaIfaceEventCallbackProxy::OnRssiThresholdBreached",
                        |callback_proxy| callback_proxy.on_rssi_threshold_breached(event),
                        &mut wifi_state.sta_iface_callback,
                    );
                } else {
                    warn!("Received OnRssiThresholdBreached with no active RSSI monitor cmd_id");
                }
            }
            Ok(fidl_sme::ConnectTransactionEvent::OnChannelSwitched { info }) => {
                ctx.current_channel.primary = info.new_primary_channel.number;
                ctx.current_channel.band = info.new_primary_channel.band;

                match Bandwidth::from_fidl(info.bandwidth, info.vht_secondary_80_channel.number) {
                    Ok(cbw) => ctx.current_channel.bandwidth = cbw,
                    Err(e) => warn!("CBW conversion failed: {}", e),
                }
                info!("Connection switching to channel {}", info.new_primary_channel.number);
            }
            Err(e) => {
                error!("Error on connect transaction event stream: {}", e);
            }
        }
    }
}

/// This is the same as get_iface_and_log without logging for the functions that would be called
/// frequently and would cause log spam.
async fn get_iface<I: IfaceManager>(iface_manager: Arc<I>) -> Result<(Arc<I::Client>, u16), Error> {
    // TODO(https://fxbug.dev/299349496): Fetch the iface by name.
    let ifaces = iface_manager.list_ifaces();
    let Some(&iface_id) = ifaces.first() else {
        bail!("no iface available");
    };
    match iface_manager.get_client_iface(iface_id).await {
        Ok(iface) => Ok((iface, iface_id)),
        Err(e) => bail!("failed to get client iface: {}", e),
    }
}

async fn get_iface_and_log<I: IfaceManager>(
    label: &str,
    iface_manager: Arc<I>,
    iface_name: &str,
) -> Result<(Arc<I::Client>, u16), Error> {
    // TODO(https://fxbug.dev/299349496): Fetch the iface by name.
    let ifaces = iface_manager.list_ifaces();
    let Some(&iface_id) = ifaces.first() else {
        warn!("{} -- no iface available to serve {}", label, iface_name);
        bail!("no iface available");
    };
    match iface_manager.get_client_iface(iface_id).await {
        Ok(iface) => {
            info!("{} ({}, iface {})", label, iface_name, iface_id);
            Ok((iface, iface_id))
        }
        Err(e) => {
            error!("{} -- failed to get client iface: {}", label, e);
            bail!("failed to get client iface: {}", e);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_supplicant_sta_network_request<I: IfaceManager, P: PowerManager>(
    telemetry_sender: TelemetrySender,
    req: fidl_wlanix::SupplicantStaNetworkRequest,
    sta_network_state: Arc<Mutex<SupplicantStaNetworkState>>,
    sta_iface_state: Arc<Mutex<SupplicantStaIfaceState>>,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    iface_name: String,
) -> Result<(), Error> {
    match req {
        fidl_wlanix::SupplicantStaNetworkRequest::SetBssid { payload, .. } => {
            let _ = get_iface_and_log(
                "fidl_wlanix::SupplicantStaNetworkRequest::SetBssid",
                iface_manager,
                &iface_name,
            )
            .await?;
            if let Some(bssid) = payload.bssid {
                sta_network_state.lock().bssid = Some(Bssid::from(bssid));
            }
        }
        fidl_wlanix::SupplicantStaNetworkRequest::ClearBssid { .. } => {
            let _ = get_iface_and_log(
                "fidl_wlanix::SupplicantStaNetworkRequest::ClearBssid",
                iface_manager,
                &iface_name,
            )
            .await?;
            sta_network_state.lock().bssid = None;
        }
        fidl_wlanix::SupplicantStaNetworkRequest::SetSsid { payload, .. } => {
            let _ = get_iface_and_log(
                "fidl_wlanix::SupplicantStaNetworkRequest::SetSsid",
                iface_manager,
                &iface_name,
            )
            .await?;
            if let Some(ssid) = payload.ssid {
                sta_network_state.lock().ssid = Some(ssid);
            }
        }
        fidl_wlanix::SupplicantStaNetworkRequest::SetKeyMgmt { payload, .. } => {
            let _ = get_iface_and_log(
                "fidl_wlanix::SupplicantStaNetworkRequest::SetKeyMgmt",
                iface_manager,
                &iface_name,
            )
            .await?;
            if let Some(key_mgmt_mask) = payload.key_mgmt_mask {
                sta_network_state.lock().key_mgmt = Some(key_mgmt_mask);
            }
        }
        fidl_wlanix::SupplicantStaNetworkRequest::SetPskPassphrase { payload, .. } => {
            let _ = get_iface_and_log(
                "fidl_wlanix::SupplicantStaNetworkRequest::SetPskPassphrase",
                iface_manager,
                &iface_name,
            )
            .await?;
            if let Some(passphrase) = payload.passphrase {
                sta_network_state.lock().credential.set_psk_passphrase(passphrase);
            }
        }
        fidl_wlanix::SupplicantStaNetworkRequest::SetSaePassword { payload, .. } => {
            info!("fidl_wlanix::SupplicantStaNetworkRequest::SetSaePassword");
            if let Some(password) = payload.password {
                sta_network_state.lock().credential.set_sae_password(password);
            }
        }
        fidl_wlanix::SupplicantStaNetworkRequest::SetWepKey { payload, .. } => {
            let _ = get_iface_and_log(
                "fidl_wlanix::SupplicantStaNetworkRequest::SetWepKey",
                iface_manager,
                &iface_name,
            )
            .await?;
            let mut sta_network_state = sta_network_state.lock();
            let key = payload.key.ok_or_else(|| format_err!("SetWepKey's key is None"))?;
            let index =
                payload.key_idx.ok_or_else(|| format_err!("SetWepKey's index is None"))? as usize;

            match sta_network_state.credential {
                Credential::None => {
                    let mut wep_keys = WepKeys::new();
                    wep_keys.set_key(key, index)?;

                    sta_network_state.credential = Credential::WepKey(wep_keys);
                }
                Credential::Password(_)
                | Credential::SaePassword(_)
                | Credential::PskAndSae { .. } => {
                    warn!(
                        "SetWepKey was called for a network that already has a passphrase; ignoring"
                    );
                }
                Credential::WepKey(ref mut wep_keys) => {
                    wep_keys
                        .set_key(key, index)
                        .map_err(|e| format_err!("Error setting WEP key: {}", e))?;
                }
            }
        }
        fidl_wlanix::SupplicantStaNetworkRequest::SetWepTxKeyIdx { payload, .. } => {
            let _ = get_iface_and_log(
                "fidl_wlanix::SupplicantStaNetworkRequest::SetWepTxKeyIdx",
                iface_manager,
                &iface_name,
            )
            .await?;
            let index = payload.key_idx.ok_or_else(|| format_err!("WEP key index is None"))?;
            let mut sta_network = sta_network_state.lock();

            match sta_network.credential {
                Credential::None => {
                    warn!("Setting WEP key index unexpectedly before setting WEP key");
                    let mut wep_keys = WepKeys::new();
                    wep_keys.set_index(index as usize)?;
                    sta_network.credential = Credential::WepKey(wep_keys);
                }
                Credential::WepKey(ref mut wep_keys) => {
                    wep_keys.set_index(index as usize)?;
                }
                Credential::Password(_)
                | Credential::SaePassword(_)
                | Credential::PskAndSae { .. } => {
                    warn!(
                        "SetWepTxKeyIdx was called when the credential has been set to Password; ignoring."
                    );
                }
            }
        }
        fidl_wlanix::SupplicantStaNetworkRequest::Select { responder } => {
            let wake_lease = power_manager.take_wake_lease(SELECT_CONNECT_WAKE_LEASE).await;
            let (iface, iface_id) = get_iface_and_log(
                "fidl_wlanix::SupplicantStaNetworkRequest::Select",
                iface_manager,
                &iface_name,
            )
            .await?;
            let (network_id, ssid, credential, bssid, key_mgmt) = {
                let state = sta_network_state.lock();
                let credential = state.credential.clone();
                (state.network_id, state.ssid.clone(), credential, state.bssid, state.key_mgmt)
            };

            // Respond to select call and handle missing SSID from request
            let ssid = match ssid {
                Some(ssid) => {
                    responder.send(Ok(())).context("failed to send Select response")?;
                    ssid
                }
                None => {
                    warn!("No SSID set. fidl_wlanix::SupplicantStaNetworkRequest::Select ignored");
                    responder
                        .send(Err(zx::sys::ZX_ERR_BAD_STATE))
                        .context("failed to send Select response")?;
                    return Ok(());
                }
            };

            let sta_iface_state_on_start = Arc::clone(&sta_iface_state);
            let associating_wake_lease =
                wake_lease.as_ref().and_then(WakeLease::duplicate_token).map(WakeLease::from_token);
            let connect_started = Arc::new(Mutex::new(None));
            let connect_started_cb = Arc::clone(&connect_started);
            let on_connect_started = Box::new(move |bssid: Bssid, ssid: Ssid| {
                send_state_changed_event(
                    fidl_wlanix::StaIfaceCallbackState::Associating,
                    bssid,
                    &ssid,
                    &mut sta_iface_state_on_start.lock(),
                    associating_wake_lease.as_ref(),
                );
                *connect_started_cb.lock() = Some((bssid, ssid));
            });
            let on_not_found = || {
                let event = fidl_wlanix::SupplicantStaIfaceCallbackOnNetworkNotFoundRequest {
                    ssid: Some(ssid.clone()),
                    ..Default::default()
                };
                maybe_run_callback(
                    "SupplicantStaIfaceCallbackProxy::onNetworkNotFound",
                    |callback_proxy| callback_proxy.on_network_not_found(&event),
                    &mut sta_iface_state.lock().callback,
                );
            };
            let (status_code, connected_bssid, connection_ctx) = match iface
                .connect_to_network(
                    network_id,
                    &ssid[..],
                    credential,
                    bssid,
                    key_mgmt,
                    on_connect_started,
                    &on_not_found,
                )
                .await
            {
                Ok(ConnectResult::Cancelled) => {
                    info!("Connect attempt cancelled");
                    // If Android saw this attempt start, tell it the attempt ended.
                    if let Some((bssid, ssid)) = connect_started.lock().take() {
                        send_state_changed_event(
                            fidl_wlanix::StaIfaceCallbackState::Disconnected,
                            bssid,
                            &ssid,
                            &mut sta_iface_state.lock(),
                            wake_lease.as_ref(),
                        );
                    }
                    return Ok(());
                }
                Ok(ConnectResult::Success(connected)) => {
                    info!("Connected to requested network");
                    let ifaces::ConnectSuccess {
                        bss,
                        transaction_stream,
                        ssid_if_owe_transition,
                        wake_lease: sme_wake_lease,
                        connection_guard,
                    } = connected;
                    drop(sme_wake_lease);
                    // Report the requested SSID for OWE transition networks.
                    let is_owe_transition = ssid_if_owe_transition.is_some();
                    let ssid = ssid_if_owe_transition.unwrap_or_else(|| bss.ssid.clone());

                    telemetry_sender.send(TelemetryEvent::ConnectResult {
                        result: fidl_ieee80211::StatusCode::Success,
                        bss: bss.clone(),
                        is_credential_rejected: false,
                        is_owe_transition,
                    });
                    send_state_changed_event(
                        fidl_wlanix::StaIfaceCallbackState::Completed,
                        bss.bssid,
                        &ssid,
                        &mut sta_iface_state.lock(),
                        wake_lease.as_ref(),
                    );
                    (
                        fidl_ieee80211::StatusCode::Success,
                        Some(bss.bssid),
                        Some(ConnectionContext {
                            stream: transaction_stream,
                            original_bss_desc: bss.clone(),
                            most_recent_connect_time: fasync::BootInstant::now(),
                            current_channel: bss.channel,
                            _connection_guard: connection_guard,
                        }),
                    )
                }
                Ok(ConnectResult::Fail(fail)) => {
                    warn!("Connection failed with status code: {:?}", fail.status_code);
                    let ifaces::ConnectFail {
                        bss,
                        status_code,
                        is_credential_rejected,
                        timed_out,
                        is_owe_transition,
                        wake_lease: sme_wake_lease,
                    } = fail;
                    drop(sme_wake_lease);
                    telemetry_sender.send(TelemetryEvent::ConnectResult {
                        result: status_code,
                        bss: bss.clone(),
                        is_credential_rejected,
                        is_owe_transition,
                    });
                    let is_wpa_psk = match bss.protection() {
                        wlan_common::bss::Protection::Wpa1
                        | wlan_common::bss::Protection::Wpa1Wpa2PersonalTkipOnly
                        | wlan_common::bss::Protection::Wpa2PersonalTkipOnly
                        | wlan_common::bss::Protection::Wpa1Wpa2Personal
                        | wlan_common::bss::Protection::Wpa2Personal => true,
                        wlan_common::bss::Protection::Wpa2Wpa3Personal => {
                            status_code == fidl_ieee80211::StatusCode::EstablishRsnaFailure
                        }
                        _ => false,
                    };
                    if is_credential_rejected && is_wpa_psk {
                        send_wpa_psk_bad_credential_events(
                            bss.bssid,
                            &bss.ssid,
                            &mut sta_iface_state.lock(),
                            wake_lease.as_ref(),
                        );
                    } else {
                        let event =
                            fidl_wlanix::SupplicantStaIfaceCallbackOnAssociationRejectedRequest {
                                ssid: Some(bss.ssid.to_vec()),
                                bssid: Some(bss.bssid.to_array()),
                                status_code: Some(status_code),
                                timed_out: Some(timed_out),
                                wake_lease: wake_lease
                                    .as_ref()
                                    .and_then(WakeLease::duplicate_token),
                                ..Default::default()
                            };
                        maybe_run_callback(
                            "SupplicantStaIfaceCallbackProxy::onAssociationRejected",
                            |callback_proxy| callback_proxy.on_association_rejected(event),
                            &mut sta_iface_state.lock().callback,
                        );
                    }
                    (status_code, None, None)
                }
                Err(e) => {
                    error!("Error while connecting to network: {}", e);
                    // A timed-out reject tells Android that no AP rejected the attempt. The
                    // HAL drops the event unless all four fields are set.
                    let event =
                        fidl_wlanix::SupplicantStaIfaceCallbackOnAssociationRejectedRequest {
                            ssid: Some(ssid.clone()),
                            bssid: Some(bssid.map(|bssid| bssid.to_array()).unwrap_or_default()),
                            status_code: Some(fidl_ieee80211::StatusCode::InternalFailure),
                            timed_out: Some(true),
                            wake_lease: wake_lease.as_ref().and_then(WakeLease::duplicate_token),
                            ..Default::default()
                        };
                    maybe_run_callback(
                        "SupplicantStaIfaceCallbackProxy::onAssociationRejected",
                        |callback_proxy| callback_proxy.on_association_rejected(event),
                        &mut sta_iface_state.lock().callback,
                    );
                    (fidl_ieee80211::StatusCode::RefusedReasonUnspecified, None, None)
                }
            };
            {
                let bssid = connected_bssid.map(|bssid| bssid.to_array()).unwrap_or_default();
                state.lock().mlme_multicast_proxies.send_connect(
                    iface_id.into(),
                    bssid,
                    status_code.into_primitive(),
                    wake_lease.as_ref(),
                );
            }
            // Drop the wake lease now that the attempt is over, before the long-running
            // handle_client_connect_transactions task takes over.
            drop(wake_lease);
            if let Some(ctx) = connection_ctx {
                // Continue to process connection updates until the connection terminates.
                // We can do this here because calls to this function are all executed
                // concurrently, so it doesn't block other requests.
                handle_client_connect_transactions(
                    ctx,
                    Arc::clone(&sta_iface_state),
                    Arc::clone(&state),
                    telemetry_sender,
                    Arc::clone(&iface),
                    iface_id,
                    Arc::clone(&power_manager),
                )
                .await;
            }
        }
        fidl_wlanix::SupplicantStaNetworkRequest::Disable { responder } => {
            let _wake_lease = power_manager.take_wake_lease("wlanix-supplicant-disable").await;
            let network_id = sta_network_state.lock().network_id;
            if let Ok((iface, _)) = get_iface_and_log(
                "fidl_wlanix::SupplicantStaNetworkRequest::Disable",
                iface_manager,
                &iface_name,
            )
            .await
                && let Err(e) = iface.disconnect_network(network_id).await
            {
                warn!("iface.disconnect_network() error: {}", e);
            }
            responder.send().context("failed to send Disable response")?;
        }
        fidl_wlanix::SupplicantStaNetworkRequest::_UnknownMethod { ordinal, .. } => {
            warn!("Unknown SupplicantStaNetworkRequest ordinal: {}", ordinal);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn serve_supplicant_sta_network<I: IfaceManager, P: PowerManager>(
    telemetry_sender: TelemetrySender,
    reqs: fidl_wlanix::SupplicantStaNetworkRequestStream,
    sta_iface_state: Arc<Mutex<SupplicantStaIfaceState>>,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    iface_name: String,
) {
    let sta_network_state = Arc::new(Mutex::new(SupplicantStaNetworkState::default()));
    reqs.for_each_concurrent(None, |req| async {
        match req {
            Ok(req) => {
                if let Err(e) = handle_supplicant_sta_network_request(
                    telemetry_sender.clone(),
                    req,
                    Arc::clone(&sta_network_state),
                    Arc::clone(&sta_iface_state),
                    Arc::clone(&state),
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    iface_name.clone(),
                )
                .await
                {
                    warn!("Failed to handle SupplicantStaNetwork: {}", e);
                }
            }
            Err(e) => {
                error!("SupplicantStaNetwork request stream failed: {}", e);
            }
        }
    })
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn handle_supplicant_sta_iface_request<I: IfaceManager, P: PowerManager>(
    telemetry_sender: TelemetrySender,
    req: fidl_wlanix::SupplicantStaIfaceRequest,
    sta_iface_state: Arc<Mutex<SupplicantStaIfaceState>>,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    iface_name: String,
    log_throttler: Arc<Mutex<ThrottledErrorLogger>>,
) -> Result<(), Error> {
    match req {
        fidl_wlanix::SupplicantStaIfaceRequest::RegisterCallback { payload, .. } => {
            let _ = get_iface_and_log(
                "fidl_wlanix::SupplicantStaIfaceRequest::RegisterCallback",
                iface_manager,
                &iface_name,
            )
            .await?;
            if let Some(callback) = payload.callback {
                if sta_iface_state.lock().callback.replace(callback.into_proxy()).is_some() {
                    warn!("Replaced a SupplicantStaIfaceCallbackProxy when there's one existing");
                }
            } else {
                warn!("Empty callback field in received RegisterCallback request.")
            }
        }
        fidl_wlanix::SupplicantStaIfaceRequest::AddNetwork { payload, .. } => {
            let _ = get_iface_and_log(
                "fidl_wlanix::SupplicantStaIfaceRequest::AddNetwork",
                Arc::clone(&iface_manager),
                &iface_name,
            )
            .await?;
            if let Some(supplicant_sta_network) = payload.network {
                let supplicant_sta_network_stream = supplicant_sta_network.into_stream();
                // TODO(https://fxbug.dev/316035436): Should we return NetworkAdded event?
                serve_supplicant_sta_network(
                    telemetry_sender,
                    supplicant_sta_network_stream,
                    sta_iface_state,
                    state,
                    iface_manager,
                    power_manager,
                    iface_name,
                )
                .await;
            }
        }
        fidl_wlanix::SupplicantStaIfaceRequest::Disconnect { responder } => {
            let _wake_lease = power_manager.take_wake_lease("wlanix-supplicant-disconnect").await;
            let (iface, _) = get_iface_and_log(
                "fidl_wlanix::SupplicantStaIfaceRequest::Disconnect",
                iface_manager,
                &iface_name,
            )
            .await?;
            if let Err(e) = iface.disconnect().await {
                warn!("iface.disconnect() error: {}", e);
            }
            if let Err(e) = responder.send() {
                warn!("Failed to send disconnect response: {}", e);
            }
        }
        fidl_wlanix::SupplicantStaIfaceRequest::GetMacAddress { responder } => {
            let (iface, iface_id) = get_iface_and_log(
                "fidl_wlanix::SupplicantStaIfaceRequest::GetMacAddress",
                iface_manager,
                &iface_name,
            )
            .await?;
            let result = match iface.query().await {
                Ok(response) => Ok(fidl_wlanix::SupplicantStaIfaceGetMacAddressResponse {
                    mac_addr: Some(response.sta_addr),
                    ..Default::default()
                }),
                Err(e) => {
                    error!("Failed to query iface {}: {}", iface_id, e);
                    Err(zx::sys::ZX_ERR_INTERNAL)
                }
            };
            let result = result.as_ref().map_err(|status| *status);
            responder.send(result).context("send GetMacAddress response")?;
        }
        fidl_wlanix::SupplicantStaIfaceRequest::GetFactoryMacAddress { responder } => {
            let (iface, iface_id) = get_iface_and_log(
                "fidl_wlanix::SupplicantStaIfaceRequest::GetFactoryMacAddress",
                iface_manager,
                &iface_name,
            )
            .await?;
            let result = match iface.query().await {
                Ok(response) => Ok(response.factory_addr),
                Err(e) => {
                    error!("Failed to query iface {}: {}", iface_id, e);
                    Err(zx::sys::ZX_ERR_INTERNAL)
                }
            };
            let result = result.as_ref().map_err(|status| *status);
            responder.send(result).context("send GetFactoryMacAddress response")?;
        }
        fidl_wlanix::SupplicantStaIfaceRequest::SetBtCoexistenceMode { payload, responder } => {
            let (iface, _) = get_iface_and_log(
                "fidl_wlanix::SupplicantStaIfaceRequest::SetBtCoexistenceMode",
                iface_manager,
                &iface_name,
            )
            .await?;
            let result = match payload.mode {
                Some(mode) => {
                    use fidl_wlanix::BtCoexistenceMode as BtCoexMode;
                    let internal_mode = match mode {
                        BtCoexMode::Enabled => fidl_internal::BtCoexistenceMode::ModeAuto,
                        BtCoexMode::Disabled => fidl_internal::BtCoexistenceMode::ModeOff,
                        BtCoexMode::Sense => fidl_internal::BtCoexistenceMode::ModeAuto,
                        _ => {
                            warn!(
                                "Unrecognized BtCoexistenceMode: {:?}, defaulting to Enabled",
                                mode
                            );
                            fidl_internal::BtCoexistenceMode::ModeAuto
                        }
                    };
                    iface.set_bt_coexistence_mode(internal_mode).await
                }
                None => {
                    error!("Got SetBtCoexistenceMode without a payload");
                    Err(fidl_wlanix::WlanixError::InvalidArgs)
                }
            };
            if let Err(e) = responder.send(result) {
                warn!("Failed to send SetBtCoexistenceMode response: {}", e);
            }
        }
        fidl_wlanix::SupplicantStaIfaceRequest::SetPowerSave { payload, responder } => {
            let (iface, _) = get_iface_and_log(
                "fidl_wlanix::SupplicantStaIfaceRequest::SetPowerSave",
                iface_manager,
                &iface_name,
            )
            .await?;
            match payload.enable {
                Some(enable) => match iface.set_power_save_mode(enable).await {
                    Ok(()) => info!("Set power save mode to {}", enable),
                    Err(e) => warn!("Failed to set power save mode: {:?}", e),
                },
                None => error!("Got SetPowerSave without a payload"),
            }
            if let Err(e) = responder.send() {
                warn!("Failed to send disconnect response: {}", e);
            }
        }
        fidl_wlanix::SupplicantStaIfaceRequest::SetSuspendModeEnabled { payload, responder } => {
            let (iface, _) = get_iface_and_log(
                "fidl_wlanix::SupplicantStaIfaceRequest::SetSuspendModeEnabled",
                iface_manager,
                &iface_name,
            )
            .await?;
            match payload.enable {
                Some(enable) => match iface.set_suspend_mode(enable).await {
                    Ok(()) => info!("Set suspend mode to {}", enable),
                    Err(e) => warn!("Failed to set suspend mode: {:?}", e),
                },
                None => error!("Got SetSuspendModeEnabled without a payload"),
            }
            if let Err(e) = responder.send() {
                warn!("Failed to send disconnect response: {}", e);
            }
        }
        fidl_wlanix::SupplicantStaIfaceRequest::SetStaCountryCode { payload, responder } => {
            let (iface, _) = get_iface_and_log(
                "fidl_wlanix::SupplicantStaIfaceRequest::SetStaCountryCode",
                iface_manager,
                &iface_name,
            )
            .await?;
            let result = match payload.code {
                Some(code) => iface.set_country(code).await.map_err(|e| {
                    error!("Failed to set country code {:?} for iface: {}", code, e);
                    zx::sys::ZX_ERR_INTERNAL
                }),
                None => {
                    error!("SetStaCountryCode missing country code");
                    Err(zx::sys::ZX_ERR_INVALID_ARGS)
                }
            };
            responder.send(result).context("send SetStaCountryCode response")?;
        }
        fidl_wlanix::SupplicantStaIfaceRequest::GetSignalPollResults { responder } => {
            debug!(
                "fidl_wlanix::SupplicantStaIfaceRequest::GetSignalPollResults (iface {}",
                iface_name
            );
            let (iface, _) = get_iface(iface_manager).await?;
            let result = match iface.get_signal_report().await {
                Ok(report) => {
                    let (current_rssi_dbm, tx_bitrate_mbps, rx_bitrate_mbps, frequency_mhz) =
                        report
                            .connection_signal_report
                            .map(|conn| {
                                let tx_bitrate_mbps = conn.tx_rate_500kbps.unwrap_or(0) / 2;
                                let rx_bitrate_mbps = conn.rx_rate_500kbps.unwrap_or(0) / 2;
                                let current_rssi_dbm = conn.rssi_dbm.unwrap_or(0) as i32;

                                let frequency_mhz = match (conn.primary, conn.bandwidth) {
                                    (Some(c), Some(cbw)) => {
                                        let sec80 = conn.vht_secondary_80_channel.unwrap_or(
                                            fidl_ieee80211::ChannelNumber {
                                                number: 0,
                                                band: c.band,
                                            },
                                        );
                                        Channel::from_fidl(c, cbw, sec80)
                                            .map(|chan| chan.get_center_freq().unwrap_or(0) as u32)
                                            .unwrap_or(0)
                                    }
                                    _ => 0,
                                };
                                (current_rssi_dbm, tx_bitrate_mbps, rx_bitrate_mbps, frequency_mhz)
                            })
                            .unwrap_or((0, 0, 0, 0));
                    Ok(fidl_wlanix::SupplicantStaIfaceGetSignalPollResultsResponse {
                        current_rssi_dbm: Some(current_rssi_dbm),
                        tx_bitrate_mbps: Some(tx_bitrate_mbps),
                        rx_bitrate_mbps: Some(rx_bitrate_mbps),
                        frequency_mhz: Some(frequency_mhz),
                        ..Default::default()
                    })
                }
                Err(e) => {
                    // Log an error if RSSI is not available since it is core functionality.
                    log_throttler.lock().throttle_log(
                        format!("Failed to get signal report {}", e),
                        log::Level::Error,
                    );
                    Err(zx::sys::ZX_ERR_INTERNAL)
                }
            };
            responder
                .send(result.as_ref().map_err(|&e| e))
                .context("send GetSignalPollResults response")?;
        }
        fidl_wlanix::SupplicantStaIfaceRequest::_UnknownMethod { ordinal, .. } => {
            warn!("Unknown SupplicantStaIfaceRequest ordinal: {}", ordinal);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn serve_supplicant_sta_iface<I: IfaceManager, P: PowerManager>(
    telemetry_sender: TelemetrySender,
    reqs: fidl_wlanix::SupplicantStaIfaceRequestStream,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    iface_name: String,
    log_throttler: Arc<Mutex<ThrottledErrorLogger>>,
) {
    let sta_iface_state = Arc::new(Mutex::new(SupplicantStaIfaceState { callback: None }));
    reqs.for_each_concurrent(None, |req| async {
        match req {
            Ok(req) => {
                if let Err(e) = handle_supplicant_sta_iface_request(
                    telemetry_sender.clone(),
                    req,
                    Arc::clone(&sta_iface_state),
                    Arc::clone(&state),
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    iface_name.clone(),
                    Arc::clone(&log_throttler),
                )
                .await
                {
                    warn!("Failed to handle SupplicantRequest: {}", e);
                }
            }
            Err(e) => {
                error!("SupplicantStaIface request stream failed: {}", e);
            }
        }
    })
    .await;
}

async fn handle_supplicant_request<I: IfaceManager, P: PowerManager>(
    req: fidl_wlanix::SupplicantRequest,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    state: Arc<Mutex<WifiState>>,
    log_throttler: Arc<Mutex<ThrottledErrorLogger>>,
) -> Result<(), Error> {
    match req {
        fidl_wlanix::SupplicantRequest::AddStaInterface { payload, .. } => {
            info!("fidl_wlanix::SupplicantRequest::AddStaInterface");
            let iface_name = match payload.iface_name {
                Some(name) => name,
                None => bail!("No iface name in AddStaInterface"),
            };
            // TODO(b/299349496): Check that the iface name matches the request.
            if let Some(supplicant_sta_iface) = payload.iface {
                let ifaces = iface_manager.list_ifaces();
                let Some(&iface_id) = ifaces.first() else {
                    bail!("AddStaInterface but no interfaces exist.");
                };
                info!("AddStaInterface: serving iface {}", iface_id);
                let _client_iface = iface_manager.get_client_iface(iface_id).await?;
                let supplicant_sta_iface_stream = supplicant_sta_iface.into_stream();
                serve_supplicant_sta_iface(
                    telemetry_sender,
                    supplicant_sta_iface_stream,
                    state,
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    iface_name.clone(),
                    Arc::clone(&log_throttler),
                )
                .await;
            }
        }
        fidl_wlanix::SupplicantRequest::RemoveInterface { .. } => {
            info!("fidl_wlanix::SupplicantRequest::RemoveInterface");
            let ifaces = iface_manager.list_ifaces();
            let Some(&iface_id) = ifaces.first() else {
                bail!("RemoveInterface but no interfaces exist.");
            };
            // As a supplicant call, RemoveInterface implies that the interface should no
            // longer serve connections but does not actually destroy the interface. We
            // simulate this by tearing down any existing connection.
            let client_iface = iface_manager.get_client_iface(iface_id).await?;
            if let Err(e) = client_iface.disconnect().await {
                error!("Failed to disconnect on RemoveInterface: {e}");
            }
        }
        fidl_wlanix::SupplicantRequest::_UnknownMethod { ordinal, .. } => {
            warn!("Unknown SupplicantRequest ordinal: {}", ordinal);
        }
    }
    Ok(())
}

async fn serve_supplicant<I: IfaceManager, P: PowerManager>(
    reqs: fidl_wlanix::SupplicantRequestStream,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    state: Arc<Mutex<WifiState>>,
    log_throttler: Arc<Mutex<ThrottledErrorLogger>>,
) {
    reqs.for_each_concurrent(None, |req| async {
        match req {
            Ok(req) => {
                if let Err(e) = handle_supplicant_request(
                    req,
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    telemetry_sender.clone(),
                    Arc::clone(&state),
                    Arc::clone(&log_throttler),
                )
                .await
                {
                    warn!("Failed to handle SupplicantRequest: {}", e);
                }
            }
            Err(e) => {
                error!("Supplicant request stream failed: {}", e);
            }
        }
    })
    .await;
}

fn nl80211_message_resp(messages: Vec<fidl_wlanix::Nl80211Message>) -> Result<zx::Vmo, zx::Status> {
    let output = fidl::persist(&fidl_wlanix::Nl80211MessageArray { messages }).map_err(|e| {
        error!("Failed to persist nl80211 messages: {}", e);
        zx::Status::INTERNAL
    })?;
    let vmo = zx::Vmo::create(output.len() as u64)
        .inspect_err(|e| error!("Failed to create VMO for nl80211 response: {}", e))?;
    vmo.write(&output, 0)
        .inspect_err(|e| error!("Failed to write nl80211 response to VMO: {}", e))?;
    vmo.set_content_size(&(output.len() as u64))
        .inspect_err(|e| error!("Failed to set VMO content size for nl80211 response: {}", e))?;
    Ok(vmo)
}

fn build_nl80211_message(cmd: Nl80211Cmd, attrs: Vec<Nl80211Attr>) -> fidl_wlanix::Nl80211Message {
    let resp = GenlMessage::from_payload(Nl80211 { cmd, attrs });
    let mut buffer = vec![0u8; resp.buffer_len()];
    resp.serialize(&mut buffer);
    fidl_wlanix::Nl80211Message::Message(fidl_wlanix::Message { payload: buffer })
}

fn build_nl80211_ack() -> fidl_wlanix::Nl80211Message {
    fidl_wlanix::Nl80211Message::Ack(fidl_wlanix::Ack)
}

fn build_nl80211_err(error_code: zx::Status) -> fidl_wlanix::Nl80211Message {
    fidl_wlanix::Nl80211Message::Error(fidl_wlanix::Error { error_code: error_code.into_raw() })
}

fn build_nl80211_done() -> fidl_wlanix::Nl80211Message {
    fidl_wlanix::Nl80211Message::Done(fidl_wlanix::Done)
}

fn get_supported_frequencies() -> Vec<Vec<Nl80211FrequencyAttr>> {
    // TODO(b/316037008): Reevaluate this list later. This does not reflect
    // actual support. We should instead get supported frequencies from the phy.
    #[rustfmt::skip]
    let two_ghz_channels: Vec<fidl_ieee80211::ChannelNumber> = [
        // 2.4 GHz
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11
    ].iter().map(|c| fidl_ieee80211::ChannelNumber {
        band: WlanBand::TwoGhz,
        number: *c,
    }).collect();

    let five_ghz_channels: Vec<fidl_ieee80211::ChannelNumber> = [
        // 5 GHz
        36, 40, 44, 48, 52, 56, 60, 64, 100, 104, 108, 112, 116, 120, 124, 128, 132, 136, 140, 144,
        149, 153, 157, 161, 165,
    ]
    .iter()
    .map(|c| fidl_ieee80211::ChannelNumber { band: WlanBand::FiveGhz, number: *c })
    .collect();

    let channels = [two_ghz_channels, five_ghz_channels].concat();

    channels
        .into_iter()
        .map(|channel_idx| {
            // We report the frequency of the beacon, which is always 20MHz on the primary channel.
            // Invariant: `two_ghz_channels` and `five_ghz_channels` are hardcoded valid 20MHz
            // channels.
            #[allow(clippy::expect_used)]
            let freq = Channel::new(channel_idx.number, Bandwidth::Cbw20, channel_idx.band)
                .get_center_freq()
                .expect("hardcoded valid 20MHz channel must have a center frequency");
            vec![Nl80211FrequencyAttr::Frequency(freq.into())]
        })
        .collect()
}

trait MessageResponder {
    fn send(self, result: Result<Vec<fidl_wlanix::Nl80211Message>, i32>)
    -> Result<(), fidl::Error>;
}

impl MessageResponder for Nl80211MessageV2Responder {
    fn send(
        self,
        result: Result<Vec<fidl_fuchsia_wlan_wlanix::Nl80211Message>, i32>,
    ) -> Result<(), fidl::Error> {
        Nl80211MessageV2Responder::send(
            self,
            result.and_then(|msgs| nl80211_message_resp(msgs).map_err(zx::Status::into_raw)),
        )
    }
}

impl MessageResponder for Nl80211MessageResponder {
    fn send(
        self,
        result: Result<Vec<fidl_fuchsia_wlan_wlanix::Nl80211Message>, i32>,
    ) -> Result<(), fidl::Error> {
        Nl80211MessageResponder::send(
            self,
            result.map(|responses| Nl80211MessageResponse {
                responses: Some(responses),
                ..Default::default()
            }),
        )
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_nl80211_message<I: IfaceManager, P: PowerManager>(
    netlink_message: fidl_wlanix::Nl80211Message,
    responder: WithDefaultDrop<impl MessageResponder + DefaultDrop + Send + 'static>,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    log_throttler: Arc<Mutex<ThrottledErrorLogger>>,
    scheduled_scan_controller: &Arc<ScheduledScanController>,
) -> Result<(), Error> {
    let payload = match netlink_message {
        fidl_wlanix::Nl80211Message::Message(m) => m.payload,
        _ => return Ok(()),
    };
    let deserialized = GenlMessage::<Nl80211>::deserialize(
        &NetlinkHeader::default(),
        &payload[..],
        EmptyDeserializeOptions,
    );
    let message = match deserialized {
        Ok(msg) => msg,
        Err(e) => {
            responder
                .take()
                .send(Err(zx::sys::ZX_ERR_INTERNAL))
                .context("sending error status on failing to parse nl80211 message")?;
            bail!("Failed to parse nl80211 message: {}", e);
        }
    };
    match message.payload.cmd {
        Nl80211Cmd::GetWiphy => {
            debug!("Nl80211Cmd::GetWiphy");
            let phys = iface_manager.list_phys().await?;
            let mut resp = vec![];
            for phy_id in phys {
                resp.push(build_nl80211_message(
                    Nl80211Cmd::NewWiphy,
                    vec![
                        // Phy ID
                        Nl80211Attr::Wiphy(phy_id as u32),
                        // Supported bands
                        Nl80211Attr::WiphyBands(vec![vec![Nl80211BandAttr::Frequencies(
                            get_supported_frequencies(),
                        )]]),
                        // Scan capabilities
                        Nl80211Attr::MaxScanSsids(MAX_SCAN_SSIDS as u8),
                        Nl80211Attr::MaxScheduledScanSsids(32),
                        Nl80211Attr::MaxMatchSets(32),
                        // Feature flags
                        Nl80211Attr::FeatureFlags(0),
                        Nl80211Attr::ExtendedFeatures(vec![]),
                    ],
                ));
            }
            responder.take().send(Ok(resp)).context("Failed to send NewWiphy")?;
        }
        Nl80211Cmd::GetInterface => {
            info!("Nl80211Cmd::GetInterface");
            let ifaces = iface_manager.list_ifaces();
            let mut resp = vec![];
            for iface in ifaces {
                let iface_info = iface_manager.query_iface(iface).await?;
                resp.push(build_nl80211_message(
                    Nl80211Cmd::NewInterface,
                    vec![
                        Nl80211Attr::Wiphy(iface_info.phy_id.into()),
                        Nl80211Attr::IfaceIndex(iface.into()),
                        Nl80211Attr::IfaceName(IFACE_NAME.to_string()),
                        Nl80211Attr::Mac(iface_info.sta_addr),
                    ],
                ));
            }
            resp.push(build_nl80211_done());
            responder.take().send(Ok(resp)).context("Failed to send scan results")?;
        }
        Nl80211Cmd::GetStation => {
            debug!("Nl80211Cmd::GetStation");
            // GetStation also has a MAC address attribute. We don't check whether it
            // matches the connected network BSSID and simply assume that it does.
            match get_client_iface_and_id(&message.payload.attrs[..], &iface_manager).await {
                Ok((client_iface, _)) => {
                    let (tx_packets, rx_packets, tx_failed) = client_iface
                        .get_iface_stats()
                        .await
                        .ok()
                        .and_then(|stats| stats.connection_stats)
                        .map(|conn| (conn.tx_total, conn.rx_unicast_total, conn.tx_drop))
                        .unwrap_or((None, None, None));

                    let (rssi, tx_rate_100kbps, rx_rate_100kbps) = client_iface
                        .get_signal_report()
                        .await
                        .ok()
                        .and_then(|report| report.connection_signal_report)
                        .map(|report| {
                            (
                                report.rssi_dbm,
                                report.tx_rate_500kbps.map(|r| r * 5),
                                report.rx_rate_500kbps.map(|r| r * 5),
                            )
                        })
                        .unwrap_or((None, None, None));

                    // Signal, tx packets, and rx packets are expected to be present, so if they
                    // are missing use a default value. If the others are not available, do not
                    // include them.
                    let mut attrs = vec![
                        Nl80211StaInfoAttr::TxPackets(tx_packets.unwrap_or_else(|| {
                            log_throttler.lock().throttle_log(
                                "TxPackets missing in stats for GetStation".to_string(),
                                log::Level::Warn,
                            );
                            0
                        }) as u32),
                        Nl80211StaInfoAttr::RxPackets(rx_packets.unwrap_or_else(|| {
                            log_throttler.lock().throttle_log(
                                "RxPackets missing in stats for GetStation".to_string(),
                                log::Level::Warn,
                            );
                            0
                        }) as u32),
                        Nl80211StaInfoAttr::Signal(rssi.unwrap_or_else(|| {
                            log_throttler.lock().throttle_log(
                                "RSSI missing in signal report for GetStation".to_string(),
                                log::Level::Error,
                            );
                            INVALID_RSSI
                        })),
                    ];

                    if let Some(failed) = tx_failed {
                        attrs.push(Nl80211StaInfoAttr::TxFailed(failed as u32));
                    } else {
                        log_throttler.lock().throttle_log(
                            "TxFailed missing in stats for GetStation".to_string(),
                            log::Level::Warn,
                        );
                    }

                    if let Some(rate) = tx_rate_100kbps {
                        attrs.push(Nl80211StaInfoAttr::TxBitrate(vec![
                            Nl80211RateInfoAttr::Bitrate32(rate),
                        ]));
                    } else {
                        log_throttler.lock().throttle_log(
                            "Tx rate missing in signal report for GetStation".to_string(),
                            log::Level::Warn,
                        );
                    }

                    if let Some(rate) = rx_rate_100kbps {
                        attrs.push(Nl80211StaInfoAttr::RxBitrate(vec![
                            Nl80211RateInfoAttr::Bitrate32(rate),
                        ]));
                    }

                    responder
                        .take()
                        .send(Ok(vec![build_nl80211_message(
                            Nl80211Cmd::NewStation,
                            vec![Nl80211Attr::StaInfo(attrs)],
                        )]))
                        .context("Failed to send GetStation")?;
                }
                Err(e) => {
                    responder.take().send(Err(e)).context("sending error status for GetStation")?;
                    bail!("Could not get a client iface for GetStation")
                }
            }
        }
        Nl80211Cmd::GetProtocolFeatures => {
            info!("Nl80211Cmd::GetProtocolFeatures");
            responder
                .take()
                .send(Ok(vec![build_nl80211_message(
                    Nl80211Cmd::GetProtocolFeatures,
                    vec![Nl80211Attr::ProtocolFeatures(0)],
                )]))
                .context("Failed to send GetProtocolFeatures")?;
        }
        Nl80211Cmd::TriggerScan => {
            info!("Nl80211Cmd::TriggerScan, attrs={:?}", message.payload.attrs);
            match get_client_iface_and_id(&message.payload.attrs[..], &iface_manager).await {
                Ok((client_iface, iface_id)) => {
                    let mut channels = vec![];
                    if let Some(freqs) = message.payload.attrs.iter().find_map(|attr| match attr {
                        Nl80211Attr::ScanFrequencies(freqs) => Some(freqs),
                        _ => None,
                    }) {
                        let mut invalid_frequencies = vec![];
                        // Note: 6 GHz frequencies are not supported by primary_channel_from_freq
                        // and will land in invalid_frequencies.
                        for &f in freqs {
                            match primary_channel_from_freq(f) {
                                Some(chan) => channels.push(chan),
                                None => invalid_frequencies.push(f),
                            }
                        }
                        if !invalid_frequencies.is_empty() {
                            warn!(
                                "Failed to convert some frequencies to channels: {:?}",
                                invalid_frequencies
                            );
                        }
                        if channels.is_empty() {
                            responder.take().send(Err(zx::sys::ZX_ERR_INVALID_ARGS)).context(
                                "sending error status for TriggerScan with invalid frequencies",
                            )?;
                            bail!("All requested scan frequencies were invalid or empty");
                        }
                        channels.sort_unstable();
                        channels.dedup();
                    }

                    let raw_ssids = message.payload.attrs.iter().find_map(|attr| match attr {
                        Nl80211Attr::ScanSsids(ssids) => Some(ssids),
                        _ => None,
                    });
                    let ssids: Vec<Ssid> = match raw_ssids {
                        Some(raw_ssids) => {
                            if raw_ssids.len() > MAX_SCAN_SSIDS {
                                responder.take().send(Err(zx::sys::ZX_ERR_INVALID_ARGS)).context(
                                    "sending error status for TriggerScan with too many SSIDs",
                                )?;
                                bail!(
                                    "TriggerScan requested too many scan SSIDs: {}",
                                    raw_ssids.len()
                                );
                            }
                            match raw_ssids.iter().map(|s| Ssid::try_from(&s[..])).collect() {
                                Ok(ssids) => ssids,
                                Err(e) => {
                                    responder.take().send(Err(zx::sys::ZX_ERR_INVALID_ARGS)).context(
                                        "sending error status for TriggerScan with invalid SSIDs",
                                    )?;
                                    bail!("TriggerScan requested invalid scan SSIDs: {e}");
                                }
                            }
                        }
                        None => vec![],
                    };
                    let scan_type_str = if ssids.is_empty() { "Passive" } else { "Active" };

                    let wake_lease = power_manager.take_wake_lease("wlanix-trigger-scan").await;
                    responder
                        .take()
                        .send(Ok(vec![build_nl80211_ack()]))
                        .context("Failed to ack TriggerScan")?;
                    telemetry_sender.send(TelemetryEvent::ScanStart);
                    match client_iface.trigger_scan(ssids, channels).await {
                        Ok(ScanEnd::Complete) => {
                            info!("{scan_type_str} scan completed successfully");
                            telemetry_sender.send(TelemetryEvent::ScanResult {
                                result: wlan_telemetry::ScanResult::Complete {
                                    num_results: client_iface.get_last_scan_results().len(),
                                },
                            });
                            state
                                .lock()
                                .scan_multicast_proxies
                                .send_new_scan_results(iface_id, wake_lease.as_ref());
                        }
                        Ok(ScanEnd::Cancelled) => {
                            info!("{scan_type_str} scan terminated");
                            telemetry_sender.send(TelemetryEvent::ScanResult {
                                result: wlan_telemetry::ScanResult::Cancelled,
                            });
                            state
                                .lock()
                                .scan_multicast_proxies
                                .send_scan_aborted(iface_id, wake_lease.as_ref());
                        }
                        Err(e) => {
                            error!("Failed to run {scan_type_str} scan: {:?}", e);
                            telemetry_sender.send(TelemetryEvent::ScanResult {
                                result: wlan_telemetry::ScanResult::Failed,
                            });
                            state
                                .lock()
                                .scan_multicast_proxies
                                .send_scan_aborted(iface_id, wake_lease.as_ref());
                        }
                    }
                }
                Err(e) => {
                    responder
                        .take()
                        .send(Err(e))
                        .context("sending error status for TriggerScan")?;
                    bail!("Could not get a client iface for TriggerScan")
                }
            }
        }
        Nl80211Cmd::AbortScan => {
            info!("Nl80211Cmd::AbortScan");
            match get_client_iface_and_id(&message.payload.attrs[..], &iface_manager).await {
                Ok((client_iface, _)) => match client_iface.abort_scan().await {
                    Ok(()) => {
                        info!("Aborted scan successfully");
                        telemetry_sender.send(TelemetryEvent::ScanResult {
                            result: wlan_telemetry::ScanResult::Cancelled,
                        });
                        responder
                            .take()
                            .send(Ok(vec![build_nl80211_ack()]))
                            .context("Failed to ack AbortScan")?;
                    }
                    Err(e) => {
                        error!("Failed to abort scan: {:?}", e);
                        responder
                            .take()
                            .send(Ok(vec![build_nl80211_err(zx::Status::BAD_STATE)]))
                            .context("Failed to ack AbortScan")?;
                    }
                },
                Err(e) => {
                    responder.take().send(Err(e)).context("sending error status for AbortScan")?;
                    bail!("Could not get a client iface for AbortScan")
                }
            }
        }
        Nl80211Cmd::StartSchedScan => {
            info!("Nl80211Cmd::StartSchedScan");
            match get_client_iface_and_id(&message.payload.attrs[..], &iface_manager).await {
                Ok((client_iface, iface_id)) => {
                    // A start replaces any scheduled scan that is already running: dropping the
                    // old transaction makes SME stop that scan, while the new one starts. Keep the
                    // system awake until the new scan is running. Otherwise the system can suspend
                    // after the stop got through but before the start did, and the driver may only
                    // see the start after the next resume, with no scheduled scan running while
                    // the system sleeps.
                    let _wake_lease =
                        power_manager.take_wake_lease("wlanix-start-sched-scan").await;
                    let mut request = fidl_common::ScheduledScanRequest::default();
                    let mut default_interval = None;

                    for attr in &message.payload.attrs {
                        match attr {
                            Nl80211Attr::ScanSsids(s) => {
                                for ssid_bytes in s {
                                    request
                                        .ssids
                                        .get_or_insert_with(Vec::new)
                                        .push(ssid_bytes.clone());
                                }
                            }
                            Nl80211Attr::SchedScanPlans(plans) => {
                                let mut parsed_plans = Vec::new();
                                for plan in plans {
                                    let mut interval = None;
                                    let mut iterations = None;
                                    for plan_attr in plan {
                                        match plan_attr {
                                            Nl80211SchedScanPlanAttr::Interval(i) => {
                                                interval = Some(*i);
                                            }
                                            Nl80211SchedScanPlanAttr::Iterations(i) => {
                                                iterations = Some(*i);
                                            }
                                        }
                                    }
                                    if let (Some(interval), Some(iterations)) =
                                        (interval, iterations)
                                    {
                                        parsed_plans.push(fidl_common::ScheduledScanPlan {
                                            interval,
                                            iterations,
                                        });
                                    } else {
                                        warn!(
                                            "Scan plan attribute is missing interval or iterations, ignoring."
                                        );
                                    }
                                }
                                request.scan_plans = Some(parsed_plans);
                            }
                            Nl80211Attr::ScanFrequencies(f) => {
                                request.frequencies = Some(f.clone());
                            }
                            Nl80211Attr::SchedScanMatch(matches) => {
                                for match_set_attrs in matches {
                                    let mut match_set =
                                        fidl_common::ScheduledScanMatchSet::default();
                                    for match_attr in match_set_attrs {
                                        match match_attr {
                                            Nl80211SchedScanMatchAttr::Ssid(ssid_bytes)
                                                if !ssid_bytes.is_empty() =>
                                            {
                                                match_set.ssid = Some(ssid_bytes.clone());
                                            }
                                            Nl80211SchedScanMatchAttr::Rssi(val) => {
                                                match_set.min_rssi_threshold = Some(i8::try_from(*val).unwrap_or_else(|_| {
                                                    let clamped = (*val).clamp(i8::MIN.into(), i8::MAX.into()) as i8;
                                                    warn!("RSSI threshold {} unexpectedly out of range, clamping to {}", val, clamped);
                                                    clamped
                                                }));
                                            }
                                            Nl80211SchedScanMatchAttr::RelativeRssi(val) => {
                                                match_set.relative_rssi_threshold = Some(i8::try_from(*val).unwrap_or_else(|_| {
                                                    let clamped = (*val).clamp(i8::MIN.into(), i8::MAX.into()) as i8;
                                                    warn!("Relative RSSI threshold {} unexpectedly out of range, clamping to {}", val, clamped);
                                                    clamped
                                                }));
                                            }
                                            Nl80211SchedScanMatchAttr::RssiAdjust(val) => {
                                                let bytes = val.to_ne_bytes();
                                                let band = bytes[0];
                                                let rssi_adjustment = bytes[1] as i8;
                                                let wlan_band = match band {
                                                    0 => Some(fidl_ieee80211::WlanBand::TwoGhz),
                                                    1 => Some(fidl_ieee80211::WlanBand::FiveGhz),
                                                    _ => {
                                                        debug!(
                                                            "Unsupported band {} in RssiAdjust, ignoring attribute",
                                                            band
                                                        );
                                                        None
                                                    }
                                                };
                                                if let Some(band) = wlan_band {
                                                    match_set
                                                        .band_rssi_adjustments
                                                        .get_or_insert_with(Vec::new)
                                                        .push(fidl_common::BandRssiAdjustment {
                                                            band,
                                                            rssi_adjustment,
                                                        });
                                                }
                                            }
                                            _ => {
                                                debug!(
                                                    "Unsupported SchedScanMatchAttr: {:?}",
                                                    match_attr
                                                );
                                            }
                                        }
                                    }
                                    request.match_sets.get_or_insert_with(Vec::new).push(match_set);
                                }
                            }
                            Nl80211Attr::SchedScanInterval(interval) => {
                                // Unlike the interval provided in scheduled scan plans, this value
                                // is provided in milliseconds.
                                default_interval = Some(*interval / 1000);
                            }
                            Nl80211Attr::RelativeRssi(val) => {
                                request.relative_rssi_threshold = Some(i8::try_from(*val).unwrap_or_else(|_| {
                                    let clamped = (*val).clamp(i8::MIN.into(), i8::MAX.into()) as i8;
                                    warn!("Relative RSSI threshold {} unexpectedly out of range, clamping to {}", val, clamped);
                                    clamped
                                }));
                            }
                            Nl80211Attr::RssiAdjust(val) => {
                                let bytes = val.to_ne_bytes();
                                let band = bytes[0];
                                let rssi_adjustment = bytes[1] as i8;
                                let wlan_band = match band {
                                    0 => Some(fidl_ieee80211::WlanBand::TwoGhz),
                                    1 => Some(fidl_ieee80211::WlanBand::FiveGhz),
                                    _ => {
                                        debug!(
                                            "Unsupported band {} in RssiAdjust, ignoring attribute",
                                            band
                                        );
                                        None
                                    }
                                };
                                if let Some(band) = wlan_band {
                                    request
                                        .band_rssi_adjustments
                                        .get_or_insert_with(Vec::new)
                                        .push(fidl_common::BandRssiAdjustment {
                                            band,
                                            rssi_adjustment,
                                        });
                                }
                            }
                            Nl80211Attr::IfaceIndex(_) => {
                                // Already parsed via get_client_iface_and_id()
                            }
                            _ => {
                                warn!("Unhandled SchedScanAttr: {:?}", attr);
                            }
                        }
                    }

                    // Treat a top-level interval attribute as an indefinite scan plan if no plans were provided.
                    if let Some(interval) = default_interval {
                        request
                            .scan_plans
                            .get_or_insert_with(Vec::new)
                            .push(fidl_common::ScheduledScanPlan { interval, iterations: 0 });
                    }

                    if request.scan_plans.as_ref().is_none_or(|p| p.is_empty()) {
                        warn!(
                            "Received scheduled scan request without any scan plans or interval. Ignoring."
                        );
                        responder
                            .take()
                            .send(Err(zx::sys::ZX_ERR_INVALID_ARGS))
                            .unwrap_or_else(|e| error!("Failed to ack: {:?}", e));
                        return Ok(());
                    }

                    match scheduled_scan_controller
                        .on_start_sched_scan(request.clone(), iface_id, client_iface.clone())
                        .await
                    {
                        Ok(_) => {
                            responder
                                .take()
                                .send(Ok(vec![build_nl80211_ack()]))
                                .context("Failed to ack StartSchedScan")?;
                        }
                        Err(e) => {
                            warn!("Error starting scheduled scan: {}", e);
                            responder
                                .take()
                                .send(Err(zx::sys::ZX_ERR_INTERNAL))
                                .context("Failed to ack StartSchedScan")?;
                        }
                    }
                }
                Err(e) => {
                    responder
                        .take()
                        .send(Err(e))
                        .context("sending error status for StartSchedScan")?;
                    bail!("Could not get a client iface for StartSchedScan")
                }
            }
        }
        Nl80211Cmd::StopSchedScan => {
            info!("Nl80211Cmd::StopSchedScan");
            match get_client_iface_and_id(&message.payload.attrs[..], &iface_manager).await {
                Ok((_, iface_id)) => {
                    scheduled_scan_controller.on_stop_sched_scan(iface_id).await;
                    info!("Stopped scheduled scan successfully for iface {}", iface_id);
                    responder
                        .take()
                        .send(Ok(vec![build_nl80211_ack()]))
                        .context("Failed to ack StopSchedScan")?;
                }
                Err(e) => {
                    responder
                        .take()
                        .send(Err(e))
                        .context("sending error status for StopSchedScan")?;
                    bail!("Could not get a client iface for StopSchedScan")
                }
            }
        }
        Nl80211Cmd::GetScan => {
            info!("Nl80211Cmd::GetScan");
            match get_client_iface_and_id(&message.payload.attrs[..], &iface_manager).await {
                Ok((client_iface, iface_id)) => {
                    let results = client_iface.get_last_scan_results();
                    info!("Processing {} scan results", results.len());

                    let connected_bssid =
                        client_iface.get_connected_network().map(|network| network.bssid);
                    let mut resp = vec![];
                    for result in results {
                        let is_associated = connected_bssid
                            .is_some_and(|bssid| *bssid.as_array() == result.bss_description.bssid);

                        match convert_scan_result(result, is_associated) {
                            Ok(scan_result) => {
                                resp.push(build_nl80211_message(
                                    Nl80211Cmd::NewScanResults,
                                    vec![Nl80211Attr::IfaceIndex(iface_id), scan_result],
                                ));
                            }
                            Err(e) => {
                                error!("Skipping scan result that failed to convert: {}", e);
                            }
                        }
                    }
                    resp.push(build_nl80211_done());
                    responder.take().send(Ok(resp)).context("Failed to send scan results")?;
                }
                Err(e) => {
                    responder.take().send(Err(e)).context("sending error status for GetScan")?;
                    bail!("Could not get a client iface for GetScan");
                }
            }
        }
        Nl80211Cmd::GetReg => {
            info!("Nl80211Cmd::GetReg");
            match find_phy_id(&message.payload.attrs[..]) {
                Some(phy_id) => match iface_manager.get_country(phy_id.try_into()?).await {
                    Ok(mut country) => {
                        // Fuchsia has used "WW" by convention, but the more broadly accepted value
                        // for worldwide is "00".  Report that instead.
                        if country == COUNTRY_CODE_WORLDWIDE_FUCHSIA {
                            country = COUNTRY_CODE_WORLDWIDE_COMMON;
                            info!("Converting country code from WW to 00 for GetReg response.");
                        }

                        let resp = build_nl80211_message(
                            Nl80211Cmd::GetReg,
                            vec![Nl80211Attr::RegulatoryRegionAlpha2(country)],
                        );
                        responder
                            .take()
                            .send(Ok(vec![resp]))
                            .context("Failed to respond to GetReg")?;
                    }
                    Err(e) => {
                        error!("Failed to get regulatory region from phy: {:?}", e);
                        responder
                            .take()
                            .send(Err(zx::sys::ZX_ERR_INTERNAL))
                            .context("Failed to respond to GetReg with error")?;
                    }
                },
                None => {
                    responder
                        .take()
                        .send(Err(zx::sys::ZX_ERR_INVALID_ARGS))
                        .context("sending error status due to missing iface id on GetReg")?;
                    bail!("GetReg did not include a phy id");
                }
            }
        }
        _ => {
            warn!("Dropping nl80211 message: {:?}", message);
            responder.take().send(Ok(vec![])).context("Failed to respond to unhandled message")?;
        }
    }
    Ok(())
}

impl DefaultDrop for fidl_wlanix::Nl80211MessageResponder {
    fn default_drop(self) {
        error!("Dropped Nl80211MessageResponder without responding.");
        if let Err(e) = self.send(Err(zx::sys::ZX_ERR_INTERNAL)) {
            error!("Failed to send internal error response: {}", e);
        }
    }
}

impl DefaultDrop for fidl_wlanix::Nl80211MessageV2Responder {
    fn default_drop(self) {
        error!("Dropped Nl80211MessageV2Responder without responding.");
        if let Err(e) = self.send(Err(zx::sys::ZX_ERR_INTERNAL)) {
            error!("Failed to send internal error response: {}", e);
        }
    }
}

// Convert the scan result to nl80211 attribute.
//
// If the device is associated to the BSS in this scan result, pass `is_associated = true`,
// otherwise, pass `false`. The |is_associated| flag is used to compute the BSS status attribute
// value within the nl80211 attribute returned by this function.
// Returns an error if there is an issue getting the center frequency of the channel.
fn convert_scan_result(
    result: fidl_sme::ScanResult,
    is_associated: bool,
) -> Result<Nl80211Attr, Error> {
    use crate::nl80211::{ChainSignalAttr, Nl80211BssAttr, Nl80211BssStatus};

    // Explicitly set cbw20 to find the center frequency of the primary channel.
    let channel = Channel::new(
        result.bss_description.primary.number,
        Bandwidth::Cbw20,
        result.bss_description.primary.band,
    );
    let center_freq = match channel.get_center_freq() {
        Ok(freq) => freq.into(),
        Err(e) => {
            return Err(format_err!("Failed to get center frequency for scan result: {}", e));
        }
    };
    // If the device is connected to this BSS, upstream expects the associated status to be
    // indicated in the scan result. Otherwise it won't signal poll. See b/473850388#comment10
    let bss_status = if is_associated {
        Nl80211BssStatus::Associated
    } else {
        Nl80211BssStatus::NotAuthenticated
    };
    Ok(Nl80211Attr::Bss(vec![
        Nl80211BssAttr::Bssid(result.bss_description.bssid),
        Nl80211BssAttr::Frequency(center_freq),
        Nl80211BssAttr::InformationElement(result.bss_description.ies),
        Nl80211BssAttr::LastSeenBoottime(if result.timestamp_nanos > 0 {
            result.timestamp_nanos as u64
        } else {
            fasync::BootInstant::now().into_nanos() as u64
        }),
        Nl80211BssAttr::SignalMbm(result.bss_description.rssi_dbm as i32 * 100),
        Nl80211BssAttr::Capability(result.bss_description.capability_info),
        Nl80211BssAttr::Status(bss_status),
        // TODO(b/316038074): Determine whether we should provide real chain signals.
        Nl80211BssAttr::ChainSignal(vec![ChainSignalAttr {
            id: 0,
            rssi: result.bss_description.rssi_dbm,
        }]),
    ]))
}

fn find_phy_id(attrs: &[Nl80211Attr]) -> Option<u32> {
    attrs
        .iter()
        .filter_map(|attr| match attr {
            Nl80211Attr::Wiphy(idx) => Some(idx),
            _ => None,
        })
        .cloned()
        .next()
}

fn find_iface_id(attrs: &[Nl80211Attr]) -> Option<u32> {
    attrs
        .iter()
        .filter_map(|attr| match attr {
            Nl80211Attr::IfaceIndex(idx) => Some(idx),
            _ => None,
        })
        .cloned()
        .next()
}

async fn get_client_iface_and_id<I: IfaceManager>(
    attrs: &[Nl80211Attr],
    iface_manager: &Arc<I>,
) -> Result<(Arc<I::Client>, u32), i32> {
    match find_iface_id(attrs) {
        Some(iface_id) => {
            let iface_id_u16 = u16::try_from(iface_id).map_err(|_| zx::sys::ZX_ERR_BAD_STATE)?;
            iface_manager
                .get_client_iface(iface_id_u16)
                .await
                .map(|iface| (iface, iface_id))
                .map_err(|_| zx::sys::ZX_ERR_NOT_FOUND)
        }
        None => Err(zx::sys::ZX_ERR_INVALID_ARGS),
    }
}

async fn handle_nl80211_request<I: IfaceManager, P: PowerManager>(
    req: fidl_wlanix::Nl80211Request,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    log_throttler: Arc<Mutex<ThrottledErrorLogger>>,
    scheduled_scan_controller: &Arc<ScheduledScanController>,
) {
    match req {
        fidl_wlanix::Nl80211Request::MessageV2 { message, responder } => {
            if let Err(e) = handle_nl80211_message(
                message,
                WithDefaultDrop::new(responder),
                Arc::clone(&state),
                Arc::clone(&iface_manager),
                Arc::clone(&power_manager),
                telemetry_sender.clone(),
                Arc::clone(&log_throttler),
                scheduled_scan_controller,
            )
            .await
            {
                error!("Failed to handle Nl80211 message: {}", e);
            }
        }
        fidl_wlanix::Nl80211Request::Message { payload, responder } => {
            let Some(message) = payload.message else {
                if let Err(e) = responder.send(Err(zx::sys::ZX_ERR_INVALID_ARGS)) {
                    error!("Failed to send Nl80211 error response: {}", e);
                }
                return;
            };
            if let Err(e) = handle_nl80211_message(
                message,
                WithDefaultDrop::new(responder),
                Arc::clone(&state),
                Arc::clone(&iface_manager),
                Arc::clone(&power_manager),
                telemetry_sender.clone(),
                Arc::clone(&log_throttler),
                scheduled_scan_controller,
            )
            .await
            {
                error!("Failed to handle Nl80211 message: {}", e);
            }
        }
        fidl_wlanix::Nl80211Request::GetMulticast { payload, .. } => {
            if let Some(multicast) = payload.multicast {
                let mut state = state.lock();
                if payload.group == Some("scan".to_string()) {
                    state.scan_multicast_proxies.add_proxy(multicast.into_proxy());
                } else if payload.group == Some("mlme".to_string()) {
                    state.mlme_multicast_proxies.add_proxy(multicast.into_proxy());
                } else if payload.group == Some("regulatory".to_string()) {
                    state.regulatory_multicast_proxies.add_proxy(multicast.into_proxy());
                } else {
                    warn!("Dropping channel for unsupported multicast group {:?}", payload.group);
                }
            }
        }
        fidl_wlanix::Nl80211Request::_UnknownMethod { ordinal, .. } => {
            warn!("Unknown Nl80211Request ordinal: {}", ordinal);
        }
    }
}

async fn serve_nl80211<I: IfaceManager, P: PowerManager>(
    reqs: fidl_wlanix::Nl80211RequestStream,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    log_throttler: Arc<Mutex<ThrottledErrorLogger>>,
    scheduled_scan_controller: Arc<ScheduledScanController>,
) {
    reqs.for_each_concurrent(None, async |req| match req {
        Ok(req) => {
            handle_nl80211_request(
                req,
                Arc::clone(&state),
                Arc::clone(&iface_manager),
                Arc::clone(&power_manager),
                telemetry_sender.clone(),
                Arc::clone(&log_throttler),
                &scheduled_scan_controller,
            )
            .await;
        }
        Err(e) => {
            error!("Nl80211 request stream failed: {}", e);
        }
    })
    .await;

    warn!("Nl80211 stream terminated. Should only happen during shutdown.");
}

fn legacy_hal_tx_power_scenario_to_internal(
    scenario: fidl_wlanix::WifiLegacyHalTxPowerScenario,
) -> Option<fidl_internal::TxPowerScenario> {
    match scenario {
        // If the caller provides an explicitly invalid SAR scenario, do not attempt to use it.
        fidl_wlanix::WifiLegacyHalTxPowerScenario::Invalid => None,

        // Default and VoiceCall map directly to SAR scenario definitions.
        fidl_wlanix::WifiLegacyHalTxPowerScenario::Default => {
            Some(fidl_internal::TxPowerScenario::Default)
        }
        fidl_wlanix::WifiLegacyHalTxPowerScenario::VoiceCallLegacy => {
            Some(fidl_internal::TxPowerScenario::VoiceCall)
        }

        // These scenarios represent situations where the device is detected to be near the body
        // AND EITHER
        //   a. Cell is explicitly *OFF*
        //   b. Cell is assumed to be off due to lack of hotspot or cell presence
        fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOff
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOffUnfolded
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOffUnfoldedCap
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyRearCamera
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyVideoRecording => {
            Some(fidl_internal::TxPowerScenario::BodyCellOff)
        }

        // These scenarios represent situations where
        // 1. The device is detected to be near the body
        // 2. No cell activity detected
        // 3. There is an ongoing BT stream
        fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyBt
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyBtUnfolded
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyBtUnfoldedCap => {
            Some(fidl_internal::TxPowerScenario::BodyBtActive)
        }

        // These scenarios represent situations where
        // 1. The device is detected to be near the body
        // 2. Cell is explicitly enabled
        fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOn
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOnUnfolded
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOnUnfoldedCap
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOnBt
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOnBtUnfolded
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOnBtUnfoldedCap
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspot
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotBt
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotMmw
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotBtMmw
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotUnfolded
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotBtUnfolded
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotMmwUnfolded
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotBtMmwUnfolded => {
            Some(fidl_internal::TxPowerScenario::BodyCellOn)
        }

        // These scenarios represent situations where
        // 1. The device is detected to be near the head
        // 2. Cell is explicitly enabled
        fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadCellOn
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadCellOnUnfolded
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadHotspot
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadHotspotMmw
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadHotspotUnfolded
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadHotspotMmwUnfolded => {
            Some(fidl_internal::TxPowerScenario::HeadCellOn)
        }

        // These scenarios represent situations where the device is detected to be near the head
        // AND Cell is explicitly off.
        fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadCellOff
        | fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadCellOffUnfolded => {
            Some(fidl_internal::TxPowerScenario::HeadCellOff)
        }
        other => {
            warn!("Invalid power scenario: {:?}", other);
            None
        }
    }
}

async fn select_tx_power_scenario<I: IfaceManager>(
    iface_manager: Arc<I>,
    req: WifiLegacyHalSelectTxPowerScenarioRequest,
    responder: WifiLegacyHalSelectTxPowerScenarioResponder,
) -> Result<(), Error> {
    // The incoming request must a TxPowerScenario.
    let scenario = match req.scenario {
        Some(scenario) => scenario,
        None => {
            responder
                .send(Err(WifiLegacyHalStatus::InvalidArgument))
                .context("Invalid arguments for setting Tx power scenario")?;
            return Err(format_err!("Tx power scenario ({:?}) must be defined", req.scenario));
        }
    };

    // Ensure that the requested power scenario is supported.
    let scenario = match legacy_hal_tx_power_scenario_to_internal(scenario) {
        Some(scenario) => scenario,
        None => {
            responder
                .send(Err(WifiLegacyHalStatus::InvalidArgument))
                .context("Invalid power scenario")?;
            return Err(format_err!("Invalid power scenario: {:?}", scenario));
        }
    };

    // Determine the list of PHYs that need to have their power scenarios set.
    let phys = match iface_manager.list_phys().await {
        Ok(phys) => phys,
        Err(e) => {
            responder.send(Err(WifiLegacyHalStatus::Internal)).context("Unable to list PHYs")?;
            return Err(format_err!("Could not list PHYs: {}", e));
        }
    };

    if phys.is_empty() {
        responder.send(Err(WifiLegacyHalStatus::Internal)).context("No PHYs available")?;
        return Err(format_err!("No PHYs available for TxPowerScenario selection"));
    }

    // Set the requested Tx power scenario.
    let mut response = Ok(());
    let mut result = Ok(());
    for phy_id in phys {
        if let Err(e) = iface_manager.set_tx_power_scenario(phy_id, scenario).await {
            warn!("PHY {}: Failed to select Tx power scenario: {:?}", phy_id, e);
            response = Err(WifiLegacyHalStatus::Internal);
            result = Err(format_err!("Could not apply power scenario {:?} to all PHYs", scenario));
        }
    }

    responder.send(response).context("Set Tx power scenario")?;
    result
}

async fn reset_tx_power_scenario<I: IfaceManager>(
    iface_manager: Arc<I>,
    responder: WifiLegacyHalResetTxPowerScenarioResponder,
) -> Result<(), Error> {
    let phys = match iface_manager.list_phys().await {
        Ok(phys) => phys,
        Err(e) => {
            responder.send(Err(WifiLegacyHalStatus::Internal)).context("Unable to list PHYs")?;
            return Err(format_err!("Could not list PHYs: {}", e));
        }
    };

    if phys.is_empty() {
        responder.send(Err(WifiLegacyHalStatus::Internal)).context("No PHYs available")?;
        return Err(format_err!("No PHYs available for TxPowerScenario reset"));
    }

    let mut response = Ok(());
    let mut result = Ok(());
    for phy_id in phys {
        if let Err(e) = iface_manager.reset_tx_power_scenario(phy_id).await {
            warn!("Failed to reset Tx power scenario for PHY {}: {}", phy_id, e);
            result = Err(format_err!("Could not reset Tx power scenario on all PHYs"));
            response = Err(WifiLegacyHalStatus::Internal);
        }
    }

    responder.send(response).context("Reset Tx power scenario")?;
    result
}

async fn handle_wifi_legacy_hal_request<I: IfaceManager>(
    req: fidl_wlanix::WifiLegacyHalRequest,
    iface_manager: Arc<I>,
) -> Result<(), Error> {
    match req {
        fidl_wlanix::WifiLegacyHalRequest::SelectTxPowerScenario { payload, responder } => {
            select_tx_power_scenario(iface_manager, payload, responder).await
        }
        fidl_wlanix::WifiLegacyHalRequest::ResetTxPowerScenario { responder } => {
            reset_tx_power_scenario(iface_manager, responder).await
        }
        other => Err(format_err!("Unsupported legacy HAL request: {:?}", other)),
    }
}

async fn serve_wifi_legacy_hal_requests<I: IfaceManager>(
    reqs: fidl_wlanix::WifiLegacyHalRequestStream,
    iface_manager: Arc<I>,
) {
    reqs.for_each_concurrent(None, |req| async {
        match req {
            Ok(req) => {
                if let Err(e) =
                    handle_wifi_legacy_hal_request(req, Arc::clone(&iface_manager)).await
                {
                    warn!("Failed to handle WifiLegacyHalRequest: {}", e);
                }
            }
            Err(e) => {
                error!("WifiLegacyHal request stream failed: {}", e);
            }
        }
    })
    .await;
}

async fn handle_wlanix_request<I: IfaceManager, P: PowerManager>(
    req: fidl_wlanix::WlanixRequest,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    log_throttler: Arc<Mutex<ThrottledErrorLogger>>,
    scheduled_scan_controller: Arc<ScheduledScanController>,
) -> Result<(), Error> {
    match req {
        fidl_wlanix::WlanixRequest::GetWifi { payload, .. } => {
            info!("fidl_wlanix::WlanixRequest::GetWifi");
            if let Some(wifi) = payload.wifi {
                let wifi_stream = wifi.into_stream();
                serve_wifi(
                    wifi_stream,
                    Arc::clone(&state),
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    telemetry_sender,
                )
                .await;
            }
        }
        fidl_wlanix::WlanixRequest::GetSupplicant { payload, .. } => {
            info!("fidl_wlanix::WlanixRequest::GetSupplicant");
            if let Some(supplicant) = payload.supplicant {
                let supplicant_stream = supplicant.into_stream();
                serve_supplicant(
                    supplicant_stream,
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    telemetry_sender,
                    Arc::clone(&state),
                    Arc::clone(&log_throttler),
                )
                .await;
            }
        }
        fidl_wlanix::WlanixRequest::GetNl80211 { payload, .. } => {
            info!("fidl_wlanix::WlanixRequest::GetNl80211");
            if let Some(nl80211) = payload.nl80211 {
                let nl80211_stream = nl80211.into_stream();
                serve_nl80211(
                    nl80211_stream,
                    Arc::clone(&state),
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    telemetry_sender,
                    Arc::clone(&log_throttler),
                    Arc::clone(&scheduled_scan_controller),
                )
                .await;
            }
        }
        fidl_wlanix::WlanixRequest::GetWifiLegacyHal { payload, .. } => {
            info!("fidl_wlanix::WlanixRequest::GetWifiLegacyHal");
            if let Some(legacy_hal) = payload.legacy_hal {
                let legacy_hal_stream = legacy_hal.into_stream();
                serve_wifi_legacy_hal_requests(legacy_hal_stream, Arc::clone(&iface_manager)).await;
            }
        }
        fidl_wlanix::WlanixRequest::_UnknownMethod { ordinal, .. } => {
            warn!("Unknown WlanixRequest ordinal: {}", ordinal);
        }
    }
    Ok(())
}

async fn serve_wlanix<I: IfaceManager, P: PowerManager>(
    reqs: fidl_wlanix::WlanixRequestStream,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    log_throttler: Arc<Mutex<ThrottledErrorLogger>>,
    scheduled_scan_controller: Arc<ScheduledScanController>,
) {
    reqs.for_each_concurrent(None, |req| async {
        match req {
            Ok(req) => {
                if let Err(e) = handle_wlanix_request(
                    req,
                    Arc::clone(&state),
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    telemetry_sender.clone(),
                    Arc::clone(&log_throttler),
                    Arc::clone(&scheduled_scan_controller),
                )
                .await
                {
                    warn!("Failed to handle WlanixRequest: {}", e);
                }
            }
            Err(e) => {
                error!("Wlanix request stream failed: {}", e);
            }
        }
    })
    .await;
}

async fn serve_fidl<I: IfaceManager, P: PowerManager>(
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    log_throttler: Arc<Mutex<ThrottledErrorLogger>>,
    scheduled_scan_controller: Arc<ScheduledScanController>,
) -> Result<(), Error> {
    let mut fs = ServiceFs::new();
    let _inspect_server_task = inspect_runtime::publish(
        fuchsia_inspect::component::inspector(),
        inspect_runtime::PublishOptions::default(),
    );
    let _ = fs.dir("svc").add_fidl_service(move |reqs| {
        serve_wlanix(
            reqs,
            Arc::clone(&state),
            Arc::clone(&iface_manager),
            Arc::clone(&power_manager),
            telemetry_sender.clone(),
            Arc::clone(&log_throttler),
            Arc::clone(&scheduled_scan_controller),
        )
    });
    fs.take_and_serve_directory_handle()?;
    fs.for_each_concurrent(None, |t| t).await;
    Ok(())
}

async fn report_battery_updates(
    state: Arc<Mutex<WifiState>>,
    telemetry_sender: TelemetrySender,
    scheduled_scan_controller: Arc<ScheduledScanController>,
) {
    match client::connect_to_protocol::<fidl_fuchsia_power_battery::BatteryManagerMarker>() {
        Ok(proxy) => {
            // Swallow and log failure to watch battery updates because they only affect some
            // Cobalt metrics and should not cause wlanix to shutdown.
            if let Err(e) = report_battery_updates_helper(
                proxy,
                Arc::clone(&state),
                telemetry_sender,
                scheduled_scan_controller,
            )
            .await
            {
                warn!("Failed to watch and report battery updates to telemetry: {:?}", e);
            }
        }
        Err(e) => {
            warn!("Failed to connect to BatteryManager for telemetry: {:?}", e);
        }
    };
}

fn is_charging(charge_info: &fidl_fuchsia_power_battery::BatteryInfo) -> bool {
    charge_info.charge_status == Some(fidl_fuchsia_power_battery::ChargeStatus::Charging)
        || (charge_info.charge_status == Some(fidl_fuchsia_power_battery::ChargeStatus::Full)
            && charge_info.charge_source != Some(fidl_fuchsia_power_battery::ChargeSource::None))
}

async fn report_battery_updates_helper(
    proxy: fidl_fuchsia_power_battery::BatteryManagerProxy,
    _state: Arc<Mutex<WifiState>>,
    telemetry_sender: TelemetrySender,
    scheduled_scan_controller: Arc<ScheduledScanController>,
) -> Result<(), Error> {
    let (battery_watcher_client_end, mut battery_watcher_stream) =
        fidl::endpoints::create_request_stream();
    proxy.watch(battery_watcher_client_end)?;

    // Send initial charge status to telemetry and scheduled scan controller
    let info = proxy.get_battery_info().await?;
    match info.charge_status {
        Some(charge_status) => {
            scheduled_scan_controller.set_charging_state(is_charging(&info));
            telemetry_sender.send(TelemetryEvent::BatteryChargeStatus(charge_status));
        }
        None => warn!("Battery info not sent to telemetry because it doesn't have charge_status"),
    }

    // Watch for battery charge status changes
    while let Some(event) = battery_watcher_stream.next().await {
        match event? {
            fidl_fuchsia_power_battery::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
                info,
                responder,
                ..
            } => {
                scheduled_scan_controller.set_charging_state(is_charging(&info));
                if let Some(charge_status) = info.charge_status {
                    telemetry_sender.send(TelemetryEvent::BatteryChargeStatus(charge_status));
                }
                responder.send()?;
            }
        }
    }

    Ok(())
}

async fn serve_phy_events(
    phy_events: fidl_device_service::PhyEventWatcherProxy,
    state: Arc<Mutex<WifiState>>,
) -> Result<(), Error> {
    let mut event_stream = phy_events.take_event_stream();
    while let Some(Ok(event)) = event_stream.next().await {
        match event {
            fidl_device_service::PhyEventWatcherEvent::OnCriticalError { phy_id, reason_code } => {
                error!("Critical error on phy {}! ({:?})", phy_id, reason_code);
                let mut state = state.lock();
                let status = match reason_code {
                    fidl_internal::CriticalErrorReason::FwCrash => zx::sys::ZX_ERR_INTERNAL,
                };
                maybe_run_callback(
                    "WifiEventCallback::OnSubsystemRestart",
                    |callback_proxy| {
                        callback_proxy.on_subsystem_restart(
                            fidl_wlanix::WifiEventCallbackOnSubsystemRestartRequest {
                                status: Some(status),
                                ..Default::default()
                            },
                        )
                    },
                    &mut state.callback,
                );
            }
            fidl_device_service::PhyEventWatcherEvent::OnCountryCodeChange { alpha2, .. } => {
                let mut state = state.lock();

                state.regulatory_multicast_proxies.send_regulatory_event(alpha2);
            }
            other => {
                warn!("Unknown phy event: {:?}", other);
            }
        }
    }
    bail!("phy event stream terminated");
}

async fn handle_scheduled_scan_events(
    state: Arc<Mutex<WifiState>>,
    mut receiver: mpsc::UnboundedReceiver<scheduled_scans::ScheduledScanEvent>,
) {
    use scheduled_scans::ScheduledScanEvent;
    while let Some(event) = receiver.next().await {
        match event {
            ScheduledScanEvent::ResultsAvailable { iface_id, wake_lease } => {
                state
                    .lock()
                    .scan_multicast_proxies
                    .send_sched_scan_results(iface_id, wake_lease.as_ref());
            }
            ScheduledScanEvent::Stopped { iface_id, wake_lease } => {
                state
                    .lock()
                    .scan_multicast_proxies
                    .send_sched_scan_stopped(iface_id, wake_lease.as_ref());
            }
        }
    }
    info!("Scheduled scan event stream terminated");
}

fn duplicate_power_dependency_tokens(
    state: &Mutex<WifiState>,
) -> Vec<(u16, fidl_fuchsia_power_broker::DependencyToken)> {
    // DependencyToken handles stored in `power_dependency_leases` were already duplicated with
    // `SAME_RIGHTS` on insertion, so `ZX_RIGHT_DUPLICATE` is guaranteed to be present.
    #[allow(clippy::expect_used)]
    state
        .lock()
        .power_dependency_leases
        .iter()
        .map(|(&id, (token, _))| {
            (
                id,
                token
                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                    .expect("DependencyToken must be duplicable with SAME_RIGHTS"),
            )
        })
        .collect()
}

async fn serve_suspend_blocker<P: PowerManager>(
    state: Arc<Mutex<WifiState>>,
    power_manager: Arc<P>,
    telemetry_sender: TelemetrySender,
    mut requests: fsystem::SuspendBlockerRequestStream,
) -> Result<(), Error> {
    while let Some(req) = requests.next().await {
        match req {
            Ok(fsystem::SuspendBlockerRequest::BeforeSuspend { responder }) => {
                telemetry_sender.send(TelemetryEvent::SuspendImminent);
                info!("Modifying WLAN driver lease to 'suspend' level");
                let tokens = duplicate_power_dependency_tokens(&state);

                let mut new_leases = Vec::new();
                for (phy_id, token) in tokens {
                    let lease_name = format!("wlanix-phy-{}-dependency-suspend", phy_id);
                    match power_manager
                        .power_element_lease(&lease_name, token, PowerLevel::Suspend)
                        .await
                    {
                        Ok(lease) => new_leases.push((phy_id, lease)),
                        Err(e) => error!("Failed to get suspend lease for phy {}: {}", phy_id, e),
                    }
                }

                {
                    let mut state_lock = state.lock();
                    for (phy_id, lease) in new_leases {
                        if let Some((_, existing_lease)) =
                            state_lock.power_dependency_leases.get_mut(&phy_id)
                        {
                            *existing_lease = lease;
                        }
                    }
                }

                if let Err(e) = responder.send() {
                    warn!("Failed to respond to BeforeSuspend: {}", e);
                }
            }
            Ok(fsystem::SuspendBlockerRequest::AfterResume { responder }) => {
                info!("Modifying WLAN driver lease to 'on' level");
                let tokens = duplicate_power_dependency_tokens(&state);

                let mut new_leases = Vec::new();
                for (phy_id, token) in tokens {
                    let lease_name = format!("wlanix-phy-{}-dependency", phy_id);
                    match power_manager
                        .power_element_lease(&lease_name, token, PowerLevel::Active)
                        .await
                    {
                        Ok(lease) => new_leases.push((phy_id, lease)),
                        Err(e) => error!("Failed to get active lease for phy {}: {}", phy_id, e),
                    }
                }

                {
                    let mut state_lock = state.lock();
                    for (phy_id, lease) in new_leases {
                        if let Some((_, existing_lease)) =
                            state_lock.power_dependency_leases.get_mut(&phy_id)
                        {
                            *existing_lease = lease;
                        }
                    }
                }

                if let Err(e) = responder.send() {
                    warn!("Failed to respond to AfterResume: {}", e);
                }
            }
            Ok(fsystem::SuspendBlockerRequest::_UnknownMethod { ordinal, .. }) => {
                warn!("Unknown SuspendBlocker method: {}", ordinal);
            }
            Err(e) => {
                error!("SuspendBlocker request stream error: {}", e);
                return Err(e.into());
            }
        }
    }

    // The suspend blocker stream dropping means ActivityGovernor disconnected.
    // Return an error to stop wlanix so it can be restarted to reconnect to power management.
    Err(anyhow::anyhow!("SuspendBlocker request stream terminated unexpectedly"))
}

async fn serve_lifecycle<I, F>(
    mut requests: flifecycle::LifecycleRequestStream,
    state: Arc<Mutex<WifiState>>,
    iface_manager: Arc<I>,
    main_fut: F,
) -> Result<(), Error>
where
    I: IfaceManager,
    F: std::future::Future<Output = Result<(), Error>>,
{
    let wait_for_stop = async {
        match requests.next().await {
            Some(Ok(flifecycle::LifecycleRequest::Stop { control_handle })) => control_handle,
            Some(Err(e)) => {
                warn!("Lifecycle request stream error: {}", e);
                future::pending().await
            }
            None => {
                warn!("Lifecycle request stream closed unexpectedly");
                future::pending().await
            }
        }
    };
    let mut main_fut = Box::pin(main_fut.fuse());
    let mut wait_for_stop = pin!(wait_for_stop.fuse());
    let control_handle = select! {
        res = main_fut => return res,
        control_handle = wait_for_stop => control_handle,
    };
    drop(main_fut);
    info!("Received stop request, destroying all interfaces");
    for iface in iface_manager.list_ifaces() {
        if let Err(e) = iface_manager.destroy_iface(iface).await {
            warn!("Failed to destroy iface {} during shutdown: {}", iface, e);
        } else {
            info!("Successfully deleted iface {} during shutdown", iface);
        }
    }
    state.lock().on_wifi_stopped();
    control_handle.shutdown();
    Ok(())
}

#[fuchsia::main(logging = false, tracing = true)]
#[allow(clippy::expect_used)]
async fn main() {
    diagnostics_log::initialize(
        diagnostics_log::PublishOptions::default()
            .tags(&["wlan", "wlanix"])
            .enable_metatag(diagnostics_log::Metatag::Target),
    )
    .expect("Failed to initialize wlanix logs");
    let config = wlanix_config::Config::take_from_startup_handle();
    // Enable redaction of BSSIDs/MAC addresses/SSIDs in logs and Inspect before anything
    // else can log them. `enable()` installs masking synchronously; the returned future
    // fetches the per-boot salt and is driven alongside the other futures in `main_fut`.
    let redactor_fut =
        future::OptionFuture::from(config.redact_network_identifiers.then(redactor_client::enable));
    info!("Starting Wlanix (power_framework_enabled: {})", config.power_framework_enabled);

    // Register for suspend/resume events
    let proxies = if config.power_framework_enabled {
        match (
            client::connect_to_protocol::<fsystem::ActivityGovernorMarker>(),
            client::connect_to_protocol::<fidl_fuchsia_power_broker::TopologyMarker>(),
        ) {
            (Ok(ag), Ok(pb)) => Some((ag, pb)),
            (ag_res, pb_res) => {
                if let Err(e) = ag_res {
                    warn!("Failed to connect to fuchsia.power.system.ActivityGovernor: {:?}", e);
                }
                if let Err(e) = pb_res {
                    warn!("Failed to connect to fuchsia.power.broker.Topology: {:?}", e);
                }
                None
            }
        }
    } else {
        None
    };
    let power_manager = Arc::new(DevicePowerManager::new(proxies));
    let init_suspend_blocker = if config.power_framework_enabled {
        // The registration returns an InitSuspendBlocker, which holds a wake lease until init completes.
        match power_manager.register_suspend_blocker("wlanix-suspend-blocker").await {
            Ok(blocker) => Some(blocker),
            Err(e) => {
                warn!("Failed to register suspend blocker: {:?}", e);
                None
            }
        }
    } else {
        None
    };

    let monitor_svc = client::connect_to_protocol::<fidl_device_service::DeviceMonitorMarker>()
        .expect("failed to connect to device monitor");

    // Setup phy event processing
    let (phy_events_proxy, phy_events_server) =
        fidl::endpoints::create_proxy::<fidl_device_service::PhyEventWatcherMarker>();
    monitor_svc.watch_phy_events(phy_events_server).expect("Failed to watch phy events");

    // Setup telemetry module
    let cobalt_logger = wlan_telemetry::setup_cobalt_proxy().await.unwrap_or_else(|err| {
        error!("Cobalt service unavailable, will discard all metrics: {}", err);
        // This will only happen if Cobalt is very broken in some way. Using the disconnected
        // proxy will result in log spam as metrics fail to send, but it's preferable to run rather
        // than panicking, so the user still has the option of wireless connectivity (e.g. to OTA).
        wlan_telemetry::setup_disconnected_cobalt_proxy()
            .expect("Failed to create any FIDL channels, panicking")
    });
    const CLIENT_STATS_NODE_NAME: &str = "client_stats";
    let (telemetry_sender, serve_telemetry_fut) = wlan_telemetry::serve_telemetry(
        cobalt_logger,
        monitor_svc.clone(),
        fuchsia_inspect::component::inspector().root().create_child(CLIENT_STATS_NODE_NAME),
        &format!("root/{CLIENT_STATS_NODE_NAME}"),
        wlan_telemetry::TelemetryConfig {
            enable_connect_disconnect: true,
            enable_iface_logger: true,
            enable_power_logger: true,
            enable_recovery_logger: true,
            enable_scan_logger: true,
            enable_pno_scan_logger: true,
            enable_sme_timeout_logger: true,
            enable_toggle_logger: true,
            enable_tx_power_scenario_logger: true,
            enable_client_iface_counters_logger: true,
            device_mobility: wlan_telemetry::DeviceMobility::Mobile,
        },
        wlan_telemetry::CobaltAllowlist::All,
    );
    let log_throttler =
        Arc::new(Mutex::new(ThrottledErrorLogger::new(MIN_MINUTES_BETWEEN_FREQUENT_ERRORS)));

    let iface_manager = Arc::new(
        ifaces::DeviceMonitorIfaceManager::new(monitor_svc, telemetry_sender.clone())
            .expect("Failed to connect wlanix to wlandevicemonitor"),
    );

    let wifi_state = Arc::new(Mutex::new(WifiState::default()));
    let (event_sender, event_receiver) = mpsc::unbounded::<scheduled_scans::ScheduledScanEvent>();
    let scheduled_scan_controller = Arc::new(ScheduledScanController::new(
        telemetry_sender.clone(),
        event_sender,
        Arc::clone(&power_manager) as Arc<dyn PowerManager>,
    ));

    let suspend_blocker_fut: future::BoxFuture<'static, Result<(), Error>> =
        if let Some(blocker) = init_suspend_blocker {
            Box::pin(serve_suspend_blocker(
                Arc::clone(&wifi_state),
                Arc::clone(&power_manager),
                telemetry_sender.clone(),
                blocker.into_stream_dropping_init_lease(),
            ))
        } else {
            Box::pin(future::pending())
        };
    let main_fut = {
        let wifi_state = Arc::clone(&wifi_state);
        let iface_manager = Arc::clone(&iface_manager);
        async move {
            futures::try_join!(
                serve_telemetry_fut,
                report_battery_updates(
                    Arc::clone(&wifi_state),
                    telemetry_sender.clone(),
                    Arc::clone(&scheduled_scan_controller),
                )
                .map(Ok),
                handle_scheduled_scan_events(Arc::clone(&wifi_state), event_receiver)
                    .map(|()| Ok(())),
                suspend_blocker_fut,
                serve_fidl(
                    Arc::clone(&wifi_state),
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    telemetry_sender,
                    Arc::clone(&log_throttler),
                    Arc::clone(&scheduled_scan_controller),
                ),
                serve_phy_events(phy_events_proxy, wifi_state),
                redactor_fut.map(Ok),
            )
            .map(|_| ())
        }
    };
    let res =
        match fuchsia_runtime::take_startup_handle(fuchsia_runtime::HandleType::Lifecycle.into()) {
            Some(lifecycle_handle) => {
                let requests = fidl::endpoints::ServerEnd::<flifecycle::LifecycleMarker>::from(
                    lifecycle_handle,
                )
                .into_stream();
                Box::pin(serve_lifecycle(requests, wifi_state, iface_manager, main_fut)).await
            }
            None => {
                warn!("No lifecycle startup handle found");
                main_fut.await
            }
        };
    match res {
        Ok(_) => info!("Wlanix exiting cleanly"),
        Err(e) => error!("Wlanix exiting with error: {}", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::{create_proxy, create_proxy_and_stream, create_request_stream};

    use crate::ifaces::ConnectFail;
    use crate::ifaces::test_utils::{
        ClientIfaceCall, FAKE_FACTORY_ADDR, FAKE_IFACE_RESPONSE, FAKE_STA_ADDR, IfaceManagerCall,
        TestIfaceManager,
    };
    use anyhow::format_err;
    use assert_matches::assert_matches;
    use fidl_fuchsia_wlan_ieee80211 as fidl_ieee80211;
    use fidl_fuchsia_wlan_internal as fidl_internal;
    use futures::Future;
    use futures::channel::mpsc;
    use futures::future::LocalBoxFuture;
    use futures::stream::FuturesUnordered;
    use futures::task::Poll;
    use netlink_packet_utils::nla::NlasIterator;
    use netlink_packet_utils::parsers::parse_u32;
    use scheduled_scans::{ScheduledScanEvent, ScheduledScanState};
    use std::collections::HashSet;
    use test_case::test_case;
    use wlan_common::fake_fidl_bss_description;
    use wlan_common::security::wep::WepKey;
    use wlan_common::test_utils::fake_stas::FakeProtectionCfg;
    use wlan_power_manager_testing::TestPowerManager;
    const CHIP_ID: u32 = 1;
    const TEST_PHY_ID: u16 = 123;
    const FAKE_IFACE_NAME: &str = "fake-iface-name";

    type DaemonExit = (&'static str, Result<(), Error>);

    /// Composable test harness for `wlanix` unit tests. Declare `fasync::TestExecutor` before
    /// `WlanixTestHelper::new` so channels and daemon futures drop before the executor.
    struct WlanixTestHelper {
        wlanix_proxy: fidl_wlanix::WlanixProxy,
        wifi_state: Arc<Mutex<WifiState>>,
        iface_manager: Arc<TestIfaceManager>,
        power_manager: Arc<TestPowerManager>,
        scheduled_scan_controller: Arc<ScheduledScanController>,
        telemetry_sender: TelemetrySender,
        telemetry_receiver: mpsc::Receiver<TelemetryEvent>,
        phy_events: fidl_device_service::PhyEventWatcherControlHandle,
        _phy_events_stream: fidl_device_service::PhyEventWatcherRequestStream,
        _battery_manager_stream: Option<fidl_fuchsia_power_battery::BatteryManagerRequestStream>,
        daemon_tasks: FuturesUnordered<LocalBoxFuture<'static, DaemonExit>>,
    }

    impl WlanixTestHelper {
        /// Wires `serve_wlanix`, `handle_scheduled_scan_events`, and `serve_phy_events` without
        /// polling or running implicit setup transitions.
        fn new(iface_manager: TestIfaceManager) -> Self {
            let (wlanix_proxy, wlanix_stream) =
                create_proxy_and_stream::<fidl_wlanix::WlanixMarker>();
            let (phy_events_proxy, phy_events_server) =
                create_proxy::<fidl_device_service::PhyEventWatcherMarker>();
            let (phy_events_stream, phy_events) =
                phy_events_server.into_stream_and_control_handle();

            let wifi_state = Arc::new(Mutex::new(WifiState::default()));
            let iface_manager = Arc::new(iface_manager);
            let power_manager = Arc::new(TestPowerManager::new());
            let (telemetry_tx, telemetry_receiver) = mpsc::channel::<TelemetryEvent>(100);
            let telemetry_sender = TelemetrySender::new(telemetry_tx);
            let log_throttler = Arc::new(Mutex::new(ThrottledErrorLogger::new(
                MIN_MINUTES_BETWEEN_FREQUENT_ERRORS,
            )));
            let (event_sender, event_receiver) = mpsc::unbounded::<ScheduledScanEvent>();
            let scheduled_scan_controller = Arc::new(ScheduledScanController::new(
                telemetry_sender.clone(),
                event_sender,
                Arc::clone(&power_manager) as Arc<dyn PowerManager>,
            ));

            let daemon_tasks = FuturesUnordered::new();
            daemon_tasks.push(
                serve_wlanix(
                    wlanix_stream,
                    Arc::clone(&wifi_state),
                    Arc::clone(&iface_manager),
                    Arc::clone(&power_manager),
                    telemetry_sender.clone(),
                    log_throttler,
                    Arc::clone(&scheduled_scan_controller),
                )
                .map(|()| ("serve_wlanix", Ok(())))
                .boxed_local(),
            );
            daemon_tasks.push(
                handle_scheduled_scan_events(Arc::clone(&wifi_state), event_receiver)
                    .map(|()| ("handle_scheduled_scan_events", Ok(())))
                    .boxed_local(),
            );
            daemon_tasks.push(
                serve_phy_events(phy_events_proxy, Arc::clone(&wifi_state))
                    .map(|res| ("serve_phy_events", res))
                    .boxed_local(),
            );

            Self {
                wlanix_proxy,
                wifi_state,
                iface_manager,
                power_manager,
                scheduled_scan_controller,
                telemetry_sender,
                telemetry_receiver,
                phy_events,
                _phy_events_stream: phy_events_stream,
                _battery_manager_stream: None,
                daemon_tasks,
            }
        }

        /// Drives `fut` alongside the daemon until `fut` completes, then settles the daemon.
        #[track_caller]
        fn run<F: Future>(&mut self, exec: &mut fasync::TestExecutor, fut: F) -> F::Output {
            let mut fut = pin!(fut);
            let polled = exec.run_until_stalled(&mut future::poll_fn(|cx| {
                if let Poll::Ready(out) = fut.as_mut().poll(cx) {
                    return Poll::Ready(Ok(out));
                }
                self.daemon_tasks
                    .poll_next_unpin(cx)
                    .map(|opt| Err(opt.expect("daemon_tasks empty")))
            }));
            match polled {
                Poll::Ready(Ok(out)) => {
                    self.run_daemon_until_stalled(exec);
                    out
                }
                Poll::Ready(Err((task, res))) => {
                    panic!("wlanix daemon task `{task}` exited: {res:?}");
                }
                Poll::Pending => panic!(
                    "future `{}` stalled; use exec.run_until_stalled() for futures that stay pending",
                    std::any::type_name::<F>()
                ),
            }
        }

        /// Settles all daemon tasks after one-way FIDL calls, injected events, or fake-time steps.
        #[track_caller]
        fn run_daemon_until_stalled(&mut self, exec: &mut fasync::TestExecutor) {
            let polled = exec.run_until_stalled(&mut future::poll_fn(|cx| {
                self.daemon_tasks.poll_next_unpin(cx).map(|opt| opt.expect("daemon_tasks empty"))
            }));
            if let Poll::Ready((task, res)) = polled {
                panic!("wlanix daemon task `{task}` exited: {res:?}");
            }
        }

        /// Enqueues `Wlanix::GetWifi` without polling the daemon.
        fn get_wifi(&self) -> fidl_wlanix::WifiProxy {
            let (proxy, server) = create_proxy::<fidl_wlanix::WifiMarker>();
            self.wlanix_proxy
                .get_wifi(fidl_wlanix::WlanixGetWifiRequest {
                    wifi: Some(server),
                    ..Default::default()
                })
                .expect("Wlanix::GetWifi failed");
            proxy
        }

        /// Enqueues `Wlanix::GetSupplicant` without polling the daemon.
        fn get_supplicant(&self) -> fidl_wlanix::SupplicantProxy {
            let (proxy, server) = create_proxy::<fidl_wlanix::SupplicantMarker>();
            self.wlanix_proxy
                .get_supplicant(fidl_wlanix::WlanixGetSupplicantRequest {
                    supplicant: Some(server),
                    ..Default::default()
                })
                .expect("Wlanix::GetSupplicant failed");
            proxy
        }

        /// Enqueues `Wlanix::GetNl80211` without polling the daemon.
        fn get_nl80211(&self) -> fidl_wlanix::Nl80211Proxy {
            let (proxy, server) = create_proxy::<fidl_wlanix::Nl80211Marker>();
            self.wlanix_proxy
                .get_nl80211(fidl_wlanix::WlanixGetNl80211Request {
                    nl80211: Some(server),
                    ..Default::default()
                })
                .expect("Wlanix::GetNl80211 failed");
            proxy
        }

        /// Enqueues `Wlanix::GetWifiLegacyHal` without polling the daemon.
        fn get_wifi_legacy_hal(&self) -> fidl_wlanix::WifiLegacyHalProxy {
            let (proxy, server) = create_proxy::<fidl_wlanix::WifiLegacyHalMarker>();
            self.wlanix_proxy
                .get_wifi_legacy_hal(fidl_wlanix::WlanixGetWifiLegacyHalRequest {
                    legacy_hal: Some(server),
                    ..Default::default()
                })
                .expect("Wlanix::GetWifiLegacyHal failed");
            proxy
        }

        /// Enqueues `Wifi::RegisterEventCallback` without polling the daemon.
        fn register_wifi_event_callback(
            &self,
            wifi: &fidl_wlanix::WifiProxy,
        ) -> fidl_wlanix::WifiEventCallbackRequestStream {
            let (client_end, stream) =
                create_request_stream::<fidl_wlanix::WifiEventCallbackMarker>();
            wifi.register_event_callback(fidl_wlanix::WifiRegisterEventCallbackRequest {
                callback: Some(client_end),
                ..Default::default()
            })
            .expect("Wifi::RegisterEventCallback failed");
            stream
        }

        /// Enqueues `Supplicant::AddStaInterface` without polling the daemon.
        #[track_caller]
        fn get_supplicant_sta_iface(
            &self,
            supplicant: &fidl_wlanix::SupplicantProxy,
            iface_name: &str,
        ) -> fidl_wlanix::SupplicantStaIfaceProxy {
            assert!(self.iface_manager.client_iface.lock().is_some(), "requires client iface");
            let (proxy, server) = create_proxy::<fidl_wlanix::SupplicantStaIfaceMarker>();
            supplicant
                .add_sta_interface(fidl_wlanix::SupplicantAddStaInterfaceRequest {
                    iface: Some(server),
                    iface_name: Some(iface_name.to_string()),
                    ..Default::default()
                })
                .expect("Supplicant::AddStaInterface failed");
            proxy
        }

        /// Enqueues `SupplicantStaIface::RegisterCallback` without polling the daemon.
        #[track_caller]
        fn register_supplicant_sta_iface_callback(
            &self,
            sta_iface: &fidl_wlanix::SupplicantStaIfaceProxy,
        ) -> fidl_wlanix::SupplicantStaIfaceCallbackRequestStream {
            assert!(self.iface_manager.client_iface.lock().is_some(), "requires client iface");
            let (client_end, stream) =
                create_request_stream::<fidl_wlanix::SupplicantStaIfaceCallbackMarker>();
            sta_iface
                .register_callback(fidl_wlanix::SupplicantStaIfaceRegisterCallbackRequest {
                    callback: Some(client_end),
                    ..Default::default()
                })
                .expect("SupplicantStaIface::RegisterCallback failed");
            stream
        }

        /// Enqueues `SupplicantStaIface::AddNetwork` without polling the daemon.
        #[track_caller]
        fn add_supplicant_sta_network(
            &self,
            sta_iface: &fidl_wlanix::SupplicantStaIfaceProxy,
        ) -> fidl_wlanix::SupplicantStaNetworkProxy {
            assert!(self.iface_manager.client_iface.lock().is_some(), "requires client iface");
            let (proxy, server) = create_proxy::<fidl_wlanix::SupplicantStaNetworkMarker>();
            sta_iface
                .add_network(fidl_wlanix::SupplicantStaIfaceAddNetworkRequest {
                    network: Some(server),
                    ..Default::default()
                })
                .expect("SupplicantStaIface::AddNetwork failed");
            proxy
        }

        /// Enqueues `Nl80211::GetMulticast` without polling the daemon.
        fn get_nl80211_multicast(
            &self,
            nl80211: &fidl_wlanix::Nl80211Proxy,
            group: &str,
        ) -> fidl_wlanix::Nl80211MulticastRequestStream {
            let (client_end, stream) =
                create_request_stream::<fidl_wlanix::Nl80211MulticastMarker>();
            nl80211
                .get_multicast(fidl_wlanix::Nl80211GetMulticastRequest {
                    group: Some(group.to_string()),
                    multicast: Some(client_end),
                    ..Default::default()
                })
                .expect("Nl80211::GetMulticast failed");
            stream
        }

        /// Drives `Wifi::GetChip` to completion and settles queued daemon work.
        #[track_caller]
        fn get_wifi_chip(
            &mut self,
            exec: &mut fasync::TestExecutor,
            wifi: &fidl_wlanix::WifiProxy,
            chip_id: u32,
        ) -> fidl_wlanix::WifiChipProxy {
            let (chip_proxy, chip_server) = create_proxy::<fidl_wlanix::WifiChipMarker>();
            let res = self
                .run(
                    exec,
                    wifi.get_chip(fidl_wlanix::WifiGetChipRequest {
                        chip_id: Some(chip_id),
                        chip: Some(chip_server),
                        ..Default::default()
                    }),
                )
                .expect("Wifi::GetChip FIDL call failed");
            assert_eq!(res, Ok(()), "Wifi::GetChip returned error");
            chip_proxy
        }

        /// Drives `WifiChip::GetStaIface` against an existing client iface and settles daemon work.
        #[track_caller]
        fn get_wifi_sta_iface(
            &mut self,
            exec: &mut fasync::TestExecutor,
            chip: &fidl_wlanix::WifiChipProxy,
            iface_name: &str,
        ) -> fidl_wlanix::WifiStaIfaceProxy {
            let (sta_proxy, sta_server) = create_proxy::<fidl_wlanix::WifiStaIfaceMarker>();
            let res = self
                .run(
                    exec,
                    chip.get_sta_iface(fidl_wlanix::WifiChipGetStaIfaceRequest {
                        iface_name: Some(iface_name.to_string()),
                        iface: Some(sta_server),
                        ..Default::default()
                    }),
                )
                .expect("WifiChip::GetStaIface FIDL call failed");
            assert_eq!(res, Ok(()), "WifiChip::GetStaIface failed; requires client iface");
            sta_proxy
        }

        /// Starts `report_battery_updates_helper` in `daemon_tasks`, completes the initial
        /// `Watch` and `GetBatteryInfo` handshake, and returns the `BatteryInfoWatcherProxy`.
        #[track_caller]
        fn enable_battery_manager(
            &mut self,
            exec: &mut fasync::TestExecutor,
        ) -> fidl_fuchsia_power_battery::BatteryInfoWatcherProxy {
            let (proxy, mut stream) =
                create_proxy_and_stream::<fidl_fuchsia_power_battery::BatteryManagerMarker>();
            self.daemon_tasks.push(
                report_battery_updates_helper(
                    proxy,
                    Arc::clone(&self.wifi_state),
                    self.telemetry_sender.clone(),
                    Arc::clone(&self.scheduled_scan_controller),
                )
                .map(|res| ("report_battery_updates", res))
                .boxed_local(),
            );

            let watcher = match self.run(exec, stream.next()) {
                Some(Ok(fidl_fuchsia_power_battery::BatteryManagerRequest::Watch {
                    watcher,
                    ..
                })) => watcher.into_proxy(),
                other => panic!("expected BatteryManagerRequest::Watch, got {other:?}"),
            };

            // Respond to the daemon's startup GetBatteryInfo query to unblock the watcher loop.
            let responder = match self.run(exec, stream.next()) {
                Some(Ok(fidl_fuchsia_power_battery::BatteryManagerRequest::GetBatteryInfo {
                    responder,
                    ..
                })) => responder,
                other => panic!("expected BatteryManagerRequest::GetBatteryInfo, got {other:?}"),
            };
            responder
                .send(&fidl_fuchsia_power_battery::BatteryInfo::default())
                .expect("Failed to respond to GetBatteryInfo");
            self.run_daemon_until_stalled(exec);
            self._battery_manager_stream = Some(stream);

            watcher
        }
    }

    // This will only work if the message is a parseable nl80211 message. Some
    // attributes are currently write only in our NL80211 implementation. If a
    // write-only attribute is included, this function will panic.
    fn expect_nl80211_message(message: &fidl_wlanix::Nl80211Message) -> GenlMessage<Nl80211> {
        let message = assert_matches!(message, fidl_wlanix::Nl80211Message::Message(m) => m);
        GenlMessage::deserialize(
            &NetlinkHeader::default(),
            &message.payload,
            EmptyDeserializeOptions,
        )
        .expect("Failed to deserialize genetlink message")
    }

    #[fuchsia::test]
    fn test_maybe_run_callback() {
        let _exec = fasync::TestExecutor::new_with_fake_time();
        let (callback_proxy, server_end) = create_proxy::<fidl_wlanix::WifiEventCallbackMarker>();
        let mut callback = Some(callback_proxy);
        // Simple validation that running callback works fine
        maybe_run_callback(
            "WifiEventCallbackProxy::onStart",
            fidl_wlanix::WifiEventCallbackProxy::on_start,
            &mut callback,
        );
        assert!(callback.is_some());

        // Validate that dropping the server end would cause callback proxy to be removed
        std::mem::drop(server_end);
        maybe_run_callback(
            "WifiEventCallbackProxy::onStart",
            fidl_wlanix::WifiEventCallbackProxy::on_start,
            &mut callback,
        );
        assert!(callback.is_none());
    }

    #[fuchsia::test]
    fn test_wifi_get_state_is_started() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();

        let response = test.run(&mut exec, wifi.get_state()).expect("GetState failed");
        assert_eq!(response.is_started, Some(false));
    }

    #[fuchsia::test]
    fn test_wifi_start() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();

        assert!(test.power_manager.calls.lock().is_empty());
        assert_eq!(test.run(&mut exec, wifi.start()).expect("Start failed"), Ok(()));

        // The chip is assumed to be powered on by default
        let response = test.run(&mut exec, wifi.get_state()).expect("GetState failed");
        assert_eq!(response.is_started, Some(true));

        assert_eq!(
            *test.power_manager.calls.lock(),
            vec!["wlanix-power-up".to_string(), "wlanix-phy-1-dependency".to_string()]
        );
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![IfaceManagerCall::ListPhys, IfaceManagerCall::GetPowerElementDependencyToken(1),]
        );
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ClientConnectionsToggle {
                event: wlan_telemetry::ClientConnectionsToggleEvent::Enabled
            })
        );
    }

    #[fuchsia::test]
    fn test_wifi_start_without_power_dep_token() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(
            TestIfaceManager::new().mock_get_power_element_dependency_token_failure(),
        );
        let wifi = test.get_wifi();

        assert!(test.power_manager.calls.lock().is_empty());
        assert_eq!(test.run(&mut exec, wifi.start()).expect("Start failed"), Ok(()));

        // The chip is assumed to be powered on by default
        let response = test.run(&mut exec, wifi.get_state()).expect("GetState failed");
        assert_eq!(response.is_started, Some(true));

        // Power element leases should be skipped when the dependency token is missing.
        assert_eq!(*test.power_manager.calls.lock(), vec!["wlanix-power-up".to_string()]);
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![IfaceManagerCall::ListPhys, IfaceManagerCall::GetPowerElementDependencyToken(1),]
        );
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ClientConnectionsToggle {
                event: wlan_telemetry::ClientConnectionsToggleEvent::Enabled
            })
        );
    }

    #[fuchsia::test]
    fn test_wifi_already_started() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();

        assert_eq!(test.run(&mut exec, wifi.start()).expect("Start failed"), Ok(()));
        assert_eq!(test.run(&mut exec, wifi.start()).expect("Start failed"), Ok(()));
        let response = test.run(&mut exec, wifi.get_state()).expect("GetState failed");
        assert_eq!(response.is_started, Some(true));
        assert_eq!(test.wifi_state.lock().power_dependency_leases.len(), 1);
        let phy_leases: Vec<_> = test
            .power_manager
            .active_leases
            .lock()
            .iter()
            .filter(|(name, _)| name == "wlanix-phy-1-dependency")
            .map(|(_, token)| {
                token.wait_one(
                    zx::Signals::EVENTPAIR_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE_PAST,
                )
            })
            .collect();
        assert_eq!(phy_leases.len(), 2);
        assert_matches!(phy_leases[0], zx::WaitResult::Ok(_));
        assert_matches!(phy_leases[1], zx::WaitResult::TimedOut(_));

        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![
                IfaceManagerCall::ListPhys,
                IfaceManagerCall::GetPowerElementDependencyToken(1),
                IfaceManagerCall::ListPhys,
                IfaceManagerCall::GetPowerElementDependencyToken(1),
            ]
        );
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ClientConnectionsToggle {
                event: wlan_telemetry::ClientConnectionsToggleEvent::Enabled
            })
        );
    }

    #[fuchsia::test]
    fn test_wifi_start_stop_start() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();

        assert_eq!(test.run(&mut exec, wifi.start()).expect("Start failed"), Ok(()));
        // PowerDown
        assert_eq!(test.run(&mut exec, wifi.stop()).expect("Stop failed"), Ok(()));
        // State should be false (stopped)
        let response1 = test.run(&mut exec, wifi.get_state()).expect("GetState failed");
        assert_eq!(response1.is_started, Some(false));

        assert_eq!(test.run(&mut exec, wifi.start()).expect("Start failed"), Ok(()));
        // State should be true (started)
        let response2 = test.run(&mut exec, wifi.get_state()).expect("GetState failed");
        assert_eq!(response2.is_started, Some(true));

        assert_eq!(
            *test.power_manager.calls.lock(),
            vec![
                "wlanix-power-up",
                "wlanix-phy-1-dependency",
                "wlanix-power-down",
                "wlanix-power-up",
                "wlanix-phy-1-dependency",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        );
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![
                IfaceManagerCall::ListPhys,
                IfaceManagerCall::GetPowerElementDependencyToken(1),
                IfaceManagerCall::ListIfaces,
                IfaceManagerCall::DestroyIface(1),
                IfaceManagerCall::ListPhys,
                IfaceManagerCall::GetPowerElementDependencyToken(1),
            ]
        );
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ClientConnectionsToggle {
                event: wlan_telemetry::ClientConnectionsToggleEvent::Enabled
            })
        );
    }

    #[fuchsia::test]
    fn test_wifi_start_fails() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        test.power_manager.mock_power_element_lease_failure();
        let wifi = test.get_wifi();

        // Precondition: chip is off
        let response = test.run(&mut exec, wifi.get_state()).expect("GetState failed");
        assert_eq!(response.is_started, Some(false));

        // Expect a failure to start
        let response = test.run(&mut exec, wifi.start()).expect("Start failed");
        assert_matches!(response, Err(zx::sys::ZX_ERR_BAD_STATE));

        // State remains not started
        let response = test.run(&mut exec, wifi.get_state()).expect("GetState failed");
        assert_eq!(response.is_started, Some(false));

        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![IfaceManagerCall::ListPhys, IfaceManagerCall::GetPowerElementDependencyToken(1),]
        );
        // Expect that a ChipPowerUpFailure telemetry event was sent
        assert_matches!(test.telemetry_receiver.try_recv(), Ok(TelemetryEvent::ChipPowerUpFailure));
        assert_matches!(test.telemetry_receiver.try_recv(), Err(_));
    }

    #[fuchsia::test]
    fn test_wifi_stop() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        let (sta_cb_proxy, _sta_cb_stream) =
            create_proxy_and_stream::<fidl_wlanix::WifiStaIfaceEventCallbackMarker>();
        {
            let mut state = test.wifi_state.lock();
            state.rssi_monitor_cmd_id = Some(42);
            state.sta_iface_callback = Some(sta_cb_proxy);
        }

        assert_eq!(test.run(&mut exec, wifi.start()).expect("Start failed"), Ok(()));
        assert_eq!(test.run(&mut exec, wifi.stop()).expect("Stop failed"), Ok(()));
        let response = test.run(&mut exec, wifi.get_state()).expect("GetState failed");
        assert_eq!(response.is_started, Some(false));

        let state = test.wifi_state.lock();
        assert!(state.rssi_monitor_cmd_id.is_none());
        assert!(state.sta_iface_callback.is_none());
        assert!(state.sta_iface_abort_handles.is_empty());
        assert!(state.power_dependency_leases.is_empty());
        drop(state);
        assert!(test.power_manager.is_lease_dropped("wlanix-phy-1-dependency"));

        assert_matches!(
            test.run(&mut exec, sta_iface.get_name()),
            Err(fidl::Error::ClientChannelClosed { .. })
        );
        assert!(test.power_manager.calls.lock().contains(&"wlanix-power-down".to_string()));

        // On stop, we shut down all remaining ifaces and power down.
        let calls = test.iface_manager.calls.lock();
        assert_matches!(calls.last(), Some(IfaceManagerCall::DestroyIface(_)));
        drop(calls);

        // There was a start and a stop, so expect enabled and disabled mesages.
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ClientConnectionsToggle {
                event: wlan_telemetry::ClientConnectionsToggleEvent::Enabled
            })
        );
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ClientConnectionsToggle {
                event: wlan_telemetry::ClientConnectionsToggleEvent::Disabled
            })
        );
        assert!(test.telemetry_receiver.try_recv().is_err());
    }

    #[fuchsia::test]
    fn test_wifi_stop_fails_to_destroy_iface() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(
            TestIfaceManager::new_with_client().mock_destroy_client_iface_failure(),
        );
        let wifi = test.get_wifi();

        assert_eq!(test.run(&mut exec, wifi.start()).expect("Start failed"), Ok(()));
        // Clear out the client connections toggle event so that we can test for the telemetry
        // event we are interested in later in this test.
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ClientConnectionsToggle {
                event: wlan_telemetry::ClientConnectionsToggleEvent::Enabled
            })
        );

        assert_eq!(test.run(&mut exec, wifi.stop()).expect("Stop failed"), Ok(()));
        // Verify that telemetry event for iface destruction failure is sent.
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::IfaceDestructionFailure)
        );
    }

    #[fuchsia::test]
    fn test_wifi_get_chip_ids() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();

        let response = test.run(&mut exec, wifi.get_chip_ids()).expect("GetChipIds failed");
        assert_eq!(response.chip_ids, Some(vec![1]));
    }

    #[fuchsia::test]
    fn test_wifi_set_country_code() {
        const COUNTRY_CODE: [u8; 2] = *b"CA";
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);

        let req = fidl_wlanix::WifiChipSetCountryCodeRequest {
            code: Some(COUNTRY_CODE),
            ..Default::default()
        };
        assert_eq!(test.run(&mut exec, chip.set_country_code(req)).expect("SetCountry"), Ok(()));

        let calls = test.iface_manager.calls.lock();
        assert_eq!(calls.len(), 1);
        assert_matches!(
            &calls[0],
            IfaceManagerCall::SetCountry { country, .. } => assert_eq!(*country, COUNTRY_CODE)
        );
    }

    #[fuchsia::test]
    fn test_wifi_chip_create_sta_iface_fails() {
        let mut exec = fasync::TestExecutor::new();
        let mut test =
            WlanixTestHelper::new(TestIfaceManager::new().mock_create_client_iface_failure());
        let wifi = test.get_wifi();
        let mut callback_stream = test.register_wifi_event_callback(&wifi);
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);

        let (_sta_proxy, sta_server) = create_proxy::<fidl_wlanix::WifiStaIfaceMarker>();
        let req = fidl_wlanix::WifiChipCreateStaIfaceRequest {
            iface: Some(sta_server),
            ..Default::default()
        };
        assert_eq!(
            test.run(&mut exec, chip.create_sta_iface(req)).expect("CreateStaIface failed"),
            Err(zx::sys::ZX_ERR_INTERNAL)
        );

        // Verify that the PHY reset was requested.
        assert_matches!(
            test.iface_manager.calls.lock().last(),
            Some(IfaceManagerCall::ResetPhy(_))
        );
        // Verify telemetry event for iface creation failure is sent
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::IfaceCreationFailure)
        );

        // Verify that OnSubsystemRestart callback was called.
        let callback_event = assert_matches!(
            test.run(&mut exec, callback_stream.next()),
            Some(Ok(req)) => req
        );
        assert_matches!(
            callback_event,
            fidl_wlanix::WifiEventCallbackRequest::OnSubsystemRestart { payload, .. } => {
                assert_eq!(payload.status, Some(zx::sys::ZX_ERR_INTERNAL));
            }
        );
    }

    #[fuchsia::test]
    #[should_panic(expected = "Unable to create interfaces or reset PHY.")]
    fn test_wifi_chip_create_sta_iface_fails_and_reset_fails() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(
            TestIfaceManager::new().mock_create_client_iface_failure().mock_reset_phy_failure(),
        );
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);

        let (_sta_proxy, sta_server) = create_proxy::<fidl_wlanix::WifiStaIfaceMarker>();
        let _ = test.run(
            &mut exec,
            chip.create_sta_iface(fidl_wlanix::WifiChipCreateStaIfaceRequest {
                iface: Some(sta_server),
                ..Default::default()
            }),
        );
    }

    #[fuchsia::test]
    fn test_wifi_chip_remove_sta_iface_fails() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(
            TestIfaceManager::new_with_client().mock_destroy_client_iface_failure(),
        );
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);

        let request = fidl_wlanix::WifiChipRemoveStaIfaceRequest {
            iface_name: Some("mock-sta-iface".to_string()),
            ..Default::default()
        };
        let res = test.run(&mut exec, chip.remove_sta_iface(request)).expect("RemoveStaIface");
        assert!(res.is_err());

        // Verify telemetry event for iface destruction failure is sent
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::IfaceDestructionFailure)
        );
    }

    #[fuchsia::test]
    fn test_wifi_chip_get_available_modes() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);

        let response =
            test.run(&mut exec, chip.get_available_modes()).expect("GetAvailableModes failed");
        let expected_response = fidl_wlanix::WifiChipGetAvailableModesResponse {
            chip_modes: Some(vec![fidl_wlanix::ChipMode {
                id: Some(CHIP_ID),
                available_combinations: Some(vec![fidl_wlanix::ChipConcurrencyCombination {
                    limits: Some(vec![fidl_wlanix::ChipConcurrencyCombinationLimit {
                        types: Some(vec![fidl_wlanix::IfaceConcurrencyType::Sta]),
                        max_ifaces: Some(1),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }]),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert_eq!(response, expected_response);
    }

    #[fuchsia::test]
    fn test_wifi_chip_get_id() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let response = test.run(&mut exec, chip.get_id()).expect("GetId failed");
        assert_eq!(response.id, Some(CHIP_ID));
    }

    #[fuchsia::test]
    fn test_wifi_chip_get_mode() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let response = test.run(&mut exec, chip.get_mode()).expect("GetMode failed");
        assert_eq!(response.mode, Some(0));
    }

    #[fuchsia::test]
    fn test_wifi_chip_get_capabilities() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let response =
            test.run(&mut exec, chip.get_capabilities()).expect("GetCapabilities failed");
        assert_eq!(response.capabilities_mask, Some(0));
    }

    #[fuchsia::test]
    fn test_wifi_chip_trigger_subsystem_restart() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        // Register a callback to be notified of the reset.
        let mut callback_stream = test.register_wifi_event_callback(&wifi);
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);

        // Trigger a PHY reset and verify it was successful.
        let response = test
            .run(&mut exec, chip.trigger_subsystem_restart())
            .expect("TriggerSubsystemRestart failed");
        assert_eq!(response, Ok(()));

        // Verify that the telemetry events were sent.
        assert_matches!(test.telemetry_receiver.try_recv(), Ok(TelemetryEvent::RecoveryEvent));
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::RecoveryResult { result: Ok(()) })
        );
        // Verify that the PHY reset was called.
        assert_matches!(
            test.iface_manager.calls.lock().last(),
            Some(IfaceManagerCall::ResetPhy(id)) if *id == CHIP_ID as u16
        );

        // Verify that OnSubsystemRestart callback was called.
        let callback_event = assert_matches!(
            test.run(&mut exec, callback_stream.next()),
            Some(Ok(req)) => req
        );
        assert_matches!(
            callback_event,
            fidl_wlanix::WifiEventCallbackRequest::OnSubsystemRestart { payload, .. } => {
                assert_eq!(payload.status, Some(zx::sys::ZX_OK));
            }
        );
    }

    #[fuchsia::test]
    fn test_wifi_chip_trigger_subsystem_restart_failure() {
        let mut exec = fasync::TestExecutor::new();
        // Setup the test to fail the PHY reset request.
        let mut test = WlanixTestHelper::new(TestIfaceManager::new().mock_reset_phy_failure());
        let wifi = test.get_wifi();
        // Register a callback to be notified of the reset.
        let mut callback_stream = test.register_wifi_event_callback(&wifi);
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);

        // Trigger a PHY reset and verify the caller is notified of the error.
        let response = test
            .run(&mut exec, chip.trigger_subsystem_restart())
            .expect("TriggerSubsystemRestart failed");
        assert_eq!(response, Err(zx::Status::INTERNAL.into_raw()));

        // Verify that the telemetry events were sent.
        assert_matches!(test.telemetry_receiver.try_recv(), Ok(TelemetryEvent::RecoveryEvent));
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::RecoveryResult { result: Err(()) })
        );
        // Verify that OnSubsystemRestart callback was not called.
        assert_matches!(exec.run_until_stalled(&mut callback_stream.next()), Poll::Pending);
    }

    #[fuchsia::test]
    fn test_wifi_chip_remove_sta_iface() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);

        let (sta_iface, sta_server) = create_proxy::<fidl_wlanix::WifiStaIfaceMarker>();
        let create_req = fidl_wlanix::WifiChipCreateStaIfaceRequest {
            iface: Some(sta_server),
            ..Default::default()
        };
        assert_eq!(test.run(&mut exec, chip.create_sta_iface(create_req)).unwrap(), Ok(()));
        assert_eq!(*test.power_manager.calls.lock(), vec!["wlanix-create-iface".to_string()]);
        assert!(test.power_manager.is_lease_dropped("wlanix-create-iface"));
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ClientIfaceCreated { iface_id }) if iface_id == FAKE_IFACE_RESPONSE.id
        );

        let (sta_cb_proxy, _sta_cb_stream) =
            create_proxy_and_stream::<fidl_wlanix::WifiStaIfaceEventCallbackMarker>();
        {
            let mut state = test.wifi_state.lock();
            state.started = true;
            state
                .power_dependency_leases
                .insert(1, (zx::Event::create(), zx::EventPair::create().0));
            state.rssi_monitor_cmd_id = Some(42);
            state.sta_iface_callback = Some(sta_cb_proxy);
        }

        let remove_req = fidl_wlanix::WifiChipRemoveStaIfaceRequest {
            iface_name: Some("some_iface_name".to_string()), // iface name doesn't matter
            ..Default::default()
        };
        assert_eq!(test.run(&mut exec, chip.remove_sta_iface(remove_req)).unwrap(), Ok(()));

        let state = test.wifi_state.lock();
        assert!(state.started);
        assert_eq!(state.power_dependency_leases.len(), 1);
        assert!(state.rssi_monitor_cmd_id.is_none());
        assert!(state.sta_iface_callback.is_none());
        assert!(state.sta_iface_abort_handles.is_empty());
        drop(state);

        assert_matches!(
            test.run(&mut exec, sta_iface.get_name()),
            Err(fidl::Error::ClientChannelClosed { .. })
        );
        assert_eq!(
            *test.power_manager.calls.lock(),
            vec!["wlanix-create-iface".to_string(), "wlanix-remove-iface".to_string()]
        );
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ClientIfaceDestroyed { iface_id }) if iface_id == FAKE_IFACE_RESPONSE.id
        );
    }

    #[fuchsia::test]
    fn test_wifi_chip_get_sta_iface_names() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let result = test.run(&mut exec, chip.get_sta_iface_names()).expect("GetStaIfaceNames");
        assert_eq!(result.iface_names, Some(vec![IFACE_NAME.to_string()]));
    }

    #[fuchsia::test]
    fn test_wifi_chip_get_sta_iface_names_no_ifaces() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        // No ifaces show up.
        let result = test.run(&mut exec, chip.get_sta_iface_names()).expect("GetStaIfaceNames");
        assert_eq!(result.iface_names, Some(vec![]));
    }

    #[fuchsia::test]
    fn test_wifi_chip_get_sta_iface() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);

        let (sta_iface, sta_server) = create_proxy::<fidl_wlanix::WifiStaIfaceMarker>();
        let req = fidl_wlanix::WifiChipGetStaIfaceRequest {
            iface_name: Some("FOO".to_string()),
            iface: Some(sta_server),
            ..Default::default()
        };
        assert_eq!(test.run(&mut exec, chip.get_sta_iface(req)).expect("GetStaIface"), Ok(()));
        assert!(test.power_manager.calls.lock().contains(&"wlanix-get-iface".to_string()));
        assert!(test.power_manager.is_lease_dropped("wlanix-get-iface"));

        let response = test.run(&mut exec, sta_iface.get_name()).expect("GetName failed");
        assert_eq!(response.iface_name, Some(IFACE_NAME.to_string()));
    }

    #[fuchsia::test]
    fn test_wifi_chip_get_sta_iface_no_iface() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);

        let (_sta_iface, sta_server) = create_proxy::<fidl_wlanix::WifiStaIfaceMarker>();
        let req = fidl_wlanix::WifiChipGetStaIfaceRequest {
            iface_name: Some("FOO".to_string()),
            iface: Some(sta_server),
            ..Default::default()
        };
        let result = test.run(&mut exec, chip.get_sta_iface(req)).expect("GetStaIface");
        assert!(result.is_err());
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_get_name() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        let response = test.run(&mut exec, sta_iface.get_name()).expect("GetName failed");
        assert_eq!(response.iface_name, Some(IFACE_NAME.to_string()));
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_apf_packet_filter() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        let test_program = vec![1, 2, 3, 4];
        let req = fidl_wlanix::WifiStaIfaceInstallApfPacketFilterRequest {
            program: Some(test_program.clone()),
            ..Default::default()
        };
        assert_eq!(test.run(&mut exec, sta_iface.install_apf_packet_filter(&req)).unwrap(), Ok(()));
        assert!(
            test.power_manager
                .calls
                .lock()
                .contains(&"wlanix-install-apf-packet-filter".to_string())
        );
        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(
            iface_calls.lock().last(),
            Some(ClientIfaceCall::InstallApfPacketFilter(program)) if program == &test_program
        );

        let response = test.run(&mut exec, sta_iface.read_apf_packet_filter_data()).unwrap();
        assert_eq!(response.expect("ReadApf failed").memory, Some(vec![2, 2, 2, 2]));
        assert!(
            test.power_manager
                .calls
                .lock()
                .contains(&"wlanix-read-apf-packet-filter-data".to_string())
        );
        assert_matches!(iface_calls.lock().last(), Some(ClientIfaceCall::ReadApfPacketFilterData));
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_apf_packet_filter_support() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);
        let resp = test.run(&mut exec, iface.get_apf_packet_filter_support()).unwrap().unwrap();
        assert_eq!(resp.version, Some(1));
        assert_eq!(resp.max_filter_length, Some(1));
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_get_feature_set() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        let response = test.run(&mut exec, sta_iface.get_feature_set()).unwrap().unwrap();
        assert_eq!(response.rssi_monitor_supported, Some(true));
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_rssi_monitoring() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        let start_req = fidl_wlanix::WifiStaIfaceStartRssiMonitoringRequest {
            cmd_id: Some(7),
            max_rssi_dbm: Some(-40),
            min_rssi_dbm: Some(-80),
            ..Default::default()
        };
        assert_eq!(
            test.run(&mut exec, sta_iface.start_rssi_monitoring(&start_req)).unwrap(),
            Ok(())
        );
        assert!(
            test.power_manager.calls.lock().contains(&"wlanix-start-rssi-monitoring".to_string())
        );
        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(
            iface_calls.lock().last(),
            Some(ClientIfaceCall::StartRssiMonitor { min_rssi_dbm: -80, max_rssi_dbm: -40 })
        );

        let wrong_stop_req = fidl_wlanix::WifiStaIfaceStopRssiMonitoringRequest {
            cmd_id: Some(99),
            ..Default::default()
        };
        assert_eq!(
            test.run(&mut exec, sta_iface.stop_rssi_monitoring(&wrong_stop_req)).unwrap(),
            Err(zx::sys::ZX_ERR_INVALID_ARGS)
        );
        assert_matches!(iface_calls.lock().last(), Some(ClientIfaceCall::StartRssiMonitor { .. }));

        let stop_req = fidl_wlanix::WifiStaIfaceStopRssiMonitoringRequest {
            cmd_id: Some(7),
            ..Default::default()
        };
        assert_eq!(test.run(&mut exec, sta_iface.stop_rssi_monitoring(&stop_req)).unwrap(), Ok(()));
        assert!(
            test.power_manager.calls.lock().contains(&"wlanix-stop-rssi-monitoring".to_string())
        );
        assert_matches!(iface_calls.lock().last(), Some(ClientIfaceCall::StopRssiMonitor));
    }

    #[fuchsia::test]
    fn test_supplicant_remove_interface() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let req = fidl_wlanix::SupplicantRemoveInterfaceRequest {
            iface_name: Some(FAKE_IFACE_NAME.to_string()),
            ..Default::default()
        };
        supplicant.remove_interface(req).expect("Failed to call RemoveInterface");
        test.run_daemon_until_stalled(&mut exec);

        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(&iface_calls.lock()[0], ClientIfaceCall::Disconnect);
    }

    #[fuchsia::test]
    fn test_supplicant_sta_iface_disconnect() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);

        test.run(&mut exec, sta_iface.disconnect()).expect("Disconnect failed");
        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(&iface_calls.lock()[0], ClientIfaceCall::Disconnect);
        assert!(
            test.power_manager.calls.lock().contains(&"wlanix-supplicant-disconnect".to_string())
        );
        assert!(test.power_manager.is_lease_dropped("wlanix-supplicant-disconnect"));
    }

    #[fuchsia::test]
    fn test_supplicant_sta_network_disable() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let network = test.add_supplicant_sta_network(&sta_iface);

        test.run(&mut exec, network.disable()).expect("Disable failed");
    }

    fn add_network_with_ssid(
        test: &WlanixTestHelper,
        sta_iface: &fidl_wlanix::SupplicantStaIfaceProxy,
        ssid: &[u8],
    ) -> fidl_wlanix::SupplicantStaNetworkProxy {
        let network = test.add_supplicant_sta_network(sta_iface);
        network
            .set_ssid(&fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
                ssid: Some(ssid.to_vec()),
                ..Default::default()
            })
            .expect("SetSsid failed");
        network
    }

    #[fuchsia::test]
    fn test_disable_disconnects_only_its_own_network() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let network_a = add_network_with_ssid(&test, &sta_iface, b"foo");
        let network_b = add_network_with_ssid(&test, &sta_iface, b"bar");
        assert_eq!(test.run(&mut exec, network_a.select()).unwrap(), Ok(()));

        test.run(&mut exec, network_b.disable()).expect("Disable failed");
        test.run(&mut exec, network_a.disable()).expect("Disable failed");

        let iface_calls = test.iface_manager.get_iface_call_history();
        let (selected, disabled_b, disabled_a) = assert_matches!(
            &iface_calls.lock()[..],
            [
                ClientIfaceCall::ConnectToNetwork { network_id, .. },
                ClientIfaceCall::DisconnectNetwork(b),
                ClientIfaceCall::DisconnectNetwork(a),
            ] => (*network_id, b.clone(), a.clone())
        );
        assert_eq!(disabled_a, selected);
        assert_ne!(disabled_b, selected);
    }

    #[test_case(false; "before starting")]
    #[test_case(true; "after starting")]
    #[fuchsia::test(add_test_attr = false)]
    fn test_cancelled_connect_attempt(started: bool) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        *test.iface_manager.get_client_iface().connect_cancelled.lock() = Some(started);
        let supplicant = test.get_supplicant();
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "mlme");
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = add_network_with_ssid(&test, &sta_iface, b"foo");

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        // Android only hears about an attempt that started.
        if started {
            for state in [
                fidl_wlanix::StaIfaceCallbackState::Associating,
                fidl_wlanix::StaIfaceCallbackState::Disconnected,
            ] {
                let event = assert_matches!(
                    exec.run_until_stalled(&mut cb_stream.next()),
                    Poll::Ready(Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. }))) => payload
                );
                assert_eq!(event.new_state, Some(state));
            }
        }
        assert_matches!(exec.run_until_stalled(&mut cb_stream.next()), Poll::Pending);
        assert_matches!(
            exec.run_until_stalled(&mut pin!(next_mcast_message(&mut mcast_stream))),
            Poll::Pending
        );
        assert!(test.power_manager.is_lease_dropped(SELECT_CONNECT_WAKE_LEASE));
    }

    #[fuchsia::test]
    fn test_select_reports_each_network_not_found() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        *test.iface_manager.get_client_iface().not_found_count.lock() = 2;
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = add_network_with_ssid(&test, &sta_iface, b"foo");

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        for _ in 0..2 {
            let not_found = assert_matches!(
                exec.run_until_stalled(&mut cb_stream.next()),
                Poll::Ready(Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnNetworkNotFound { payload, .. }))) => payload
            );
            assert_eq!(not_found.ssid, Some(b"foo".to_vec()));
        }
        let on_state_changed = assert_matches!(
            exec.run_until_stalled(&mut cb_stream.next()),
            Poll::Ready(Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. }))) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );
    }

    #[fuchsia::test]
    fn test_select_gives_up_with_timed_out_reject() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        *test.iface_manager.get_client_iface().connect_error.lock() =
            Some(format_err!("SME closed the channel"));
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = add_network_with_ssid(&test, &sta_iface, b"foo");
        network
            .set_bssid(&fidl_wlanix::SupplicantStaNetworkSetBssidRequest {
                bssid: Some([1, 2, 3, 4, 5, 6]),
                ..Default::default()
            })
            .expect("SetBssid failed");

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let state = assert_matches!(
            exec.run_until_stalled(&mut cb_stream.next()),
            Poll::Ready(Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. }))) => payload
        );
        assert_eq!(state.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Associating));
        let reject = assert_matches!(
            exec.run_until_stalled(&mut cb_stream.next()),
            Poll::Ready(Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnAssociationRejected { payload, .. }))) => payload
        );
        assert_eq!(reject.ssid, Some(b"foo".to_vec()));
        assert_eq!(reject.bssid, Some([1, 2, 3, 4, 5, 6]));
        assert_eq!(reject.status_code, Some(fidl_ieee80211::StatusCode::InternalFailure));
        assert_eq!(reject.timed_out, Some(true));
        // The events carry copies of the select's wake lease until they're handled.
        drop((state, reject));
        assert!(test.power_manager.is_lease_dropped(SELECT_CONNECT_WAKE_LEASE));
    }

    #[fuchsia::test]
    fn test_connection_guard_held_until_disconnect_reported() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let (_sta_iface, _network, mut cb_stream, _mcast_stream) =
            establish_open_connection(&mut test, &mut exec);
        let client_iface = test.iface_manager.get_client_iface();
        let connection_lock =
            client_iface.connection_lock.lock().clone().expect("No connection guard handed out");
        assert!(connection_lock.try_lock().is_none());

        let transaction_handle =
            client_iface.transaction_handle.lock().take().expect("No control handle found");
        transaction_handle
            .send_on_disconnect(
                &fidl_sme::DisconnectInfo {
                    is_sme_reconnecting: false,
                    disconnect_source: fidl_sme::DisconnectSource::User(
                        fidl_sme::UserDisconnectReason::Unknown,
                    ),
                },
                None,
            )
            .expect("Failed to send OnDisconnect");
        drop(transaction_handle);
        test.run_daemon_until_stalled(&mut exec);

        assert_matches!(
            exec.run_until_stalled(&mut cb_stream.next()),
            Poll::Ready(Some(Ok(
                fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnDisconnected { .. }
            )))
        );
        assert!(connection_lock.try_lock().is_some());
    }

    #[fuchsia::test]
    fn test_supplicant_sta_iface_get_mac_address() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);

        let response = test.run(&mut exec, sta_iface.get_mac_address()).unwrap().unwrap();
        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(&iface_calls.lock()[0], ClientIfaceCall::Query);
        assert_eq!(response.mac_addr.unwrap(), FAKE_STA_ADDR);
    }

    #[fuchsia::test]
    fn test_supplicant_sta_iface_get_mac_address_after_iface_restart() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        test.run_daemon_until_stalled(&mut exec);

        // Increment the iface id to simulate an iface restart.
        test.iface_manager.set_iface_id(1234);

        // Under the hood we pick up the new iface seamlessly.
        let response = test.run(&mut exec, sta_iface.get_mac_address()).unwrap().unwrap();
        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(&iface_calls.lock()[0], ClientIfaceCall::Query);
        assert_eq!(response.mac_addr.unwrap(), FAKE_STA_ADDR);
    }

    #[test_case(
        fidl_wlanix::BtCoexistenceMode::Enabled,
        fidl_internal::BtCoexistenceMode::ModeAuto
    )]
    #[test_case(
        fidl_wlanix::BtCoexistenceMode::Disabled,
        fidl_internal::BtCoexistenceMode::ModeOff
    )]
    #[test_case(fidl_wlanix::BtCoexistenceMode::Sense, fidl_internal::BtCoexistenceMode::ModeAuto)]
    #[fuchsia::test(add_test_attr = false)]
    fn test_supplicant_sta_iface_set_bt_coexistence_mode(
        mocked_mode: fidl_wlanix::BtCoexistenceMode,
        desired_mode: fidl_internal::BtCoexistenceMode,
    ) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let req = fidl_wlanix::SupplicantStaIfaceSetBtCoexistenceModeRequest {
            mode: Some(mocked_mode),
            ..Default::default()
        };
        assert_eq!(test.run(&mut exec, sta_iface.set_bt_coexistence_mode(&req)).unwrap(), Ok(()));
        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(
            &iface_calls.lock()[0],
            ClientIfaceCall::SetBtCoexistenceMode { mode } if *mode == desired_mode
        );
    }

    #[fuchsia::test]
    fn test_supplicant_sta_iface_set_sta_country_code() {
        const COUNTRY_CODE: [u8; 2] = *b"WW";
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let req = fidl_wlanix::SupplicantStaIfaceSetStaCountryCodeRequest {
            code: Some(COUNTRY_CODE),
            ..Default::default()
        };
        assert_eq!(test.run(&mut exec, sta_iface.set_sta_country_code(req)).unwrap(), Ok(()));
        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(&iface_calls.lock()[0], ClientIfaceCall::SetCountry(c) if *c == COUNTRY_CODE);
    }

    #[fuchsia::test]
    fn test_supplicant_sta_open_network_connect_flow() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "mlme");
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        network
            .set_ssid(&fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
                ssid: Some(vec![b'f', b'o', b'o']),
                ..Default::default()
            })
            .expect("SetSsid failed");
        network.clear_bssid().expect("ClearBssid failed");

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));
        assert!(test.power_manager.calls.lock().contains(&SELECT_CONNECT_WAKE_LEASE.to_string()));
        // The duplicated wake lease baton remains active while `OnStateChanged` and
        // `Nl80211Multicast` notifications are still unread in their channels.
        assert!(!test.power_manager.is_lease_dropped(SELECT_CONNECT_WAKE_LEASE));

        let iface_calls = test.iface_manager.get_iface_call_history();
        let (ssid, credential, bssid) = assert_matches!(
            iface_calls.lock()[0].clone(),
            ClientIfaceCall::ConnectToNetwork { ssid, credential, bssid, .. } => (ssid, credential, bssid)
        );
        assert_eq!(ssid, vec![b'f', b'o', b'o']);
        assert_eq!(credential, Credential::None);
        assert_eq!(bssid, None);

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );
        assert_eq!(on_state_changed.bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(on_state_changed.id, Some(1));
        assert_eq!(on_state_changed.ssid, Some(vec![b'f', b'o', b'o']));
        assert!(on_state_changed.wake_lease.is_some());
        drop(on_state_changed);
        assert!(!test.power_manager.is_lease_dropped(SELECT_CONNECT_WAKE_LEASE));

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(on_state_changed.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Completed));
        assert_eq!(on_state_changed.bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(on_state_changed.id, Some(1));
        assert_eq!(on_state_changed.ssid, Some(vec![b'f', b'o', b'o']));
        assert!(on_state_changed.wake_lease.is_some());
        drop(on_state_changed);
        assert!(!test.power_manager.is_lease_dropped(SELECT_CONNECT_WAKE_LEASE));

        let mcast_msg = test.run(&mut exec, next_mcast);
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::Connect);
        assert!(mcast_msg.payload.attrs.contains(&Nl80211Attr::Mac([42, 42, 42, 42, 42, 42])));
        assert!(test.power_manager.is_lease_dropped(SELECT_CONNECT_WAKE_LEASE));
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ConnectResult { result, bss, .. }) => {
                assert_eq!(result, fidl_ieee80211::StatusCode::Success);
                assert_eq!(bss.ssid, Ssid::try_from("foo").unwrap());
                assert_eq!(bss.bssid, Bssid::from([42, 42, 42, 42, 42, 42]));
            }
        );
    }

    #[fuchsia::test]
    fn test_supplicant_sta_protected_network_connect_flow() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "mlme");
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        network
            .set_ssid(&fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
                ssid: Some(vec![b'f', b'o', b'o']),
                ..Default::default()
            })
            .unwrap();
        let passphrase = vec![b'p', b'a', b's', b's'];
        network
            .set_psk_passphrase(&fidl_wlanix::SupplicantStaNetworkSetPskPassphraseRequest {
                passphrase: Some(passphrase.clone()),
                ..Default::default()
            })
            .unwrap();
        network.clear_bssid().unwrap();

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        let (ssid, credential, bssid) = assert_matches!(
            iface_calls.lock()[0].clone(),
            ClientIfaceCall::ConnectToNetwork { ssid, credential, bssid, .. } => (ssid, credential, bssid)
        );
        assert_eq!(ssid, vec![b'f', b'o', b'o']);
        assert_eq!(credential, Credential::Password(passphrase));
        assert_eq!(bssid, None);

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(on_state_changed.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Completed));

        let mcast_msg = test.run(&mut exec, next_mcast);
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::Connect);
    }

    #[fuchsia::test]
    fn test_supplicant_sta_wpa3_network_connect_flow() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "mlme");
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        network
            .set_ssid(&fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
                ssid: Some(vec![b'f', b'o', b'o']),
                ..Default::default()
            })
            .unwrap();
        let password = vec![b'p', b'a', b's', b's'];
        network
            .set_sae_password(&fidl_wlanix::SupplicantStaNetworkSetSaePasswordRequest {
                password: Some(password.clone()),
                ..Default::default()
            })
            .unwrap();
        network.clear_bssid().unwrap();

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        let (ssid, credential, bssid) = assert_matches!(
            iface_calls.lock()[0].clone(),
            ClientIfaceCall::ConnectToNetwork { ssid, credential, bssid, .. } => (ssid, credential, bssid)
        );
        assert_eq!(ssid, vec![b'f', b'o', b'o']);
        assert_eq!(credential, Credential::SaePassword(password));
        assert_eq!(bssid, None);

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(on_state_changed.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Completed));

        let mcast_msg = test.run(&mut exec, next_mcast);
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::Connect);
    }

    #[fuchsia::test]
    fn test_supplicant_sta_wpa3_auto_upgrade_connect_flow() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "mlme");
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        let auto_upgrade_mask = fidl_wlanix::KeyMgmtMask::WPA_PSK
            | fidl_wlanix::KeyMgmtMask::WPA_PSK_SHA256
            | fidl_wlanix::KeyMgmtMask::SAE;
        network
            .set_key_mgmt(&fidl_wlanix::SupplicantStaNetworkSetKeyMgmtRequest {
                key_mgmt_mask: Some(auto_upgrade_mask),
                ..Default::default()
            })
            .unwrap();
        network
            .set_ssid(&fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
                ssid: Some(vec![b'f', b'o', b'o']),
                ..Default::default()
            })
            .unwrap();
        let password = b"password123".to_vec();
        network
            .set_sae_password(&fidl_wlanix::SupplicantStaNetworkSetSaePasswordRequest {
                password: Some(password.clone()),
                ..Default::default()
            })
            .unwrap();
        network
            .set_psk_passphrase(&fidl_wlanix::SupplicantStaNetworkSetPskPassphraseRequest {
                passphrase: Some(password.clone()),
                ..Default::default()
            })
            .unwrap();
        network.clear_bssid().unwrap();

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        let (ssid, credential, bssid, key_mgmt) = assert_matches!(
            iface_calls.lock()[0].clone(),
            ClientIfaceCall::ConnectToNetwork { ssid, credential, bssid, key_mgmt, .. } => {
                (ssid, credential, bssid, key_mgmt)
            }
        );
        assert_eq!(ssid, vec![b'f', b'o', b'o']);
        assert_eq!(
            credential,
            Credential::PskAndSae { psk_passphrase: password.clone(), sae_password: password }
        );
        assert_eq!(bssid, None);
        assert_eq!(key_mgmt, Some(auto_upgrade_mask));

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(on_state_changed.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Completed));

        let mcast_msg = test.run(&mut exec, next_mcast);
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::Connect);
    }

    #[fuchsia::test]
    fn test_supplicant_sta_wep_network_connect_flow() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "mlme");
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        network
            .set_ssid(&fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
                ssid: Some(vec![b'f', b'o', b'o']),
                ..Default::default()
            })
            .unwrap();

        // Save first WEP key
        let key1 = *b"wepke";
        network
            .set_wep_key(&fidl_wlanix::SupplicantStaNetworkSetWepKeyRequest {
                key: Some(key1.to_vec()),
                key_idx: Some(0),
                ..Default::default()
            })
            .unwrap();

        // Save a second WEP key and set this as the one to use
        let key2 = *b"other";
        let index2 = 2;
        network
            .set_wep_key(&fidl_wlanix::SupplicantStaNetworkSetWepKeyRequest {
                key: Some(key2.to_vec()),
                key_idx: Some(index2),
                ..Default::default()
            })
            .unwrap();
        network
            .set_wep_tx_key_idx(&fidl_wlanix::SupplicantStaNetworkSetWepTxKeyIdxRequest {
                key_idx: Some(index2),
                ..Default::default()
            })
            .unwrap();
        network.clear_bssid().unwrap();

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        let (ssid, credential, bssid) = assert_matches!(
            iface_calls.lock()[0].clone(),
            ClientIfaceCall::ConnectToNetwork { ssid, credential, bssid, .. } => (ssid, credential, bssid)
        );
        assert_eq!(ssid, vec![b'f', b'o', b'o']);
        // Verify that the credential to use is the one that was designated as the index to use.
        assert_matches!(credential, Credential::WepKey(keys) => {
            assert_eq!(keys.get_key(), Some(WepKey::Wep40(key2)));
        });
        assert_eq!(bssid, None);

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(on_state_changed.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Completed));

        let mcast_msg = test.run(&mut exec, next_mcast);
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::Connect);
    }

    #[fuchsia::test]
    fn test_supplicant_sta_network_connect_flow_with_bssid_set() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "mlme");
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        network
            .set_ssid(&fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
                ssid: Some(vec![b'f', b'o', b'o']),
                ..Default::default()
            })
            .unwrap();
        network
            .set_bssid(&fidl_wlanix::SupplicantStaNetworkSetBssidRequest {
                bssid: Some([1, 2, 3, 4, 5, 6]),
                ..Default::default()
            })
            .unwrap();

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        let (ssid, credential, bssid) = assert_matches!(
            iface_calls.lock()[0].clone(),
            ClientIfaceCall::ConnectToNetwork { ssid, credential, bssid, .. } => (ssid, credential, bssid)
        );
        assert_eq!(ssid, vec![b'f', b'o', b'o']);
        assert_eq!(credential, Credential::None);
        assert_eq!(bssid, Some(Bssid::from([1, 2, 3, 4, 5, 6])));

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );
        assert_eq!(on_state_changed.bssid, Some([1, 2, 3, 4, 5, 6]));
        assert_eq!(on_state_changed.id, Some(1));
        assert_eq!(on_state_changed.ssid, Some(vec![b'f', b'o', b'o']));

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(on_state_changed.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Completed));
        assert_eq!(on_state_changed.bssid, Some([1, 2, 3, 4, 5, 6]));
        assert_eq!(on_state_changed.id, Some(1));
        assert_eq!(on_state_changed.ssid, Some(vec![b'f', b'o', b'o']));

        let mcast_msg = test.run(&mut exec, next_mcast);
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::Connect);
    }

    #[fuchsia::test]
    fn test_supplicant_sta_network_connect_flow_with_bssid_set_and_cleared() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        network
            .set_ssid(&fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
                ssid: Some(vec![b'f', b'o', b'o']),
                ..Default::default()
            })
            .unwrap();
        network
            .set_bssid(&fidl_wlanix::SupplicantStaNetworkSetBssidRequest {
                bssid: Some([1, 2, 3, 4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        network.clear_bssid().unwrap();

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        let bssid = assert_matches!(
            iface_calls.lock()[0].clone(),
            ClientIfaceCall::ConnectToNetwork { bssid, .. } => bssid
        );
        assert_eq!(bssid, None);

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );
        assert_eq!(on_state_changed.bssid, Some([42, 42, 42, 42, 42, 42]));

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(on_state_changed.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Completed));
        assert_eq!(on_state_changed.bssid, Some([42, 42, 42, 42, 42, 42]));
    }

    #[fuchsia::test]
    fn test_supplicant_sta_network_set_key_mgmt() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let network = test.add_supplicant_sta_network(&sta_iface);

        network
            .set_key_mgmt(&fidl_wlanix::SupplicantStaNetworkSetKeyMgmtRequest {
                key_mgmt_mask: Some(fidl_wlanix::KeyMgmtMask::WPA_PSK),
                ..Default::default()
            })
            .unwrap();
        network
            .set_ssid(&fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
                ssid: Some(vec![b'f', b'o', b'o']),
                ..Default::default()
            })
            .unwrap();
        network.clear_bssid().unwrap();

        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        let key_mgmt = assert_matches!(
            iface_calls.lock()[0].clone(),
            ClientIfaceCall::ConnectToNetwork { key_mgmt, .. } => key_mgmt
        );
        assert_eq!(key_mgmt, Some(fidl_wlanix::KeyMgmtMask::WPA_PSK));
    }

    fn establish_open_connection(
        test: &mut WlanixTestHelper,
        exec: &mut fasync::TestExecutor,
    ) -> (
        fidl_wlanix::SupplicantStaIfaceProxy,
        fidl_wlanix::SupplicantStaNetworkProxy,
        fidl_wlanix::SupplicantStaIfaceCallbackRequestStream,
        fidl_wlanix::Nl80211MulticastRequestStream,
    ) {
        let supplicant = test.get_supplicant();
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "mlme");
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(exec);
        let ssid_req = fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
            ssid: Some(vec![b'f', b'o', b'o']),
            ..Default::default()
        };
        network.set_ssid(&ssid_req).unwrap();
        network.clear_bssid().unwrap();
        assert_eq!(test.run(exec, network.select()).unwrap(), Ok(()));
        let mcast_msg = test.run(exec, next_mcast_message(&mut mcast_stream));
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::Connect);
        let on_state_changed = assert_matches!(
            test.run(exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );
        let on_state_changed = assert_matches!(
            test.run(exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(on_state_changed.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Completed));
        (sta_iface, network, cb_stream, mcast_stream)
    }

    #[fuchsia::test]
    fn test_supplicant_sta_network_connect_flow_failure() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        // Configure our iface manager to send a connect failure.
        *test.iface_manager.get_client_iface().connect_success.lock() = false;
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        let ssid_req = fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
            ssid: Some(vec![b'f', b'o', b'o']),
            ..Default::default()
        };
        network.set_ssid(&ssid_req).unwrap();
        network.clear_bssid().unwrap();
        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(iface_calls.lock()[0].clone(), ClientIfaceCall::ConnectToNetwork { .. });

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );
        assert_eq!(on_state_changed.bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(on_state_changed.id, Some(1));
        assert_eq!(on_state_changed.ssid, Some(vec![b'f', b'o', b'o']));

        let reject = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnAssociationRejected { payload, .. })) => payload
        );
        assert_eq!(reject.bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(reject.ssid, Some(vec![b'f', b'o', b'o']));
        assert_eq!(reject.status_code, Some(fidl_ieee80211::StatusCode::RefusedReasonUnspecified));
        assert_eq!(reject.timed_out, Some(false));
    }

    #[test_case(FakeProtectionCfg::Wpa2; "wpa2")]
    #[test_case(FakeProtectionCfg::Wpa2Wpa3; "wpa2_wpa3_rsna_failure")]
    #[fuchsia::test(add_test_attr = false)]
    fn test_supplicant_sta_network_connect_flow_failure_wpa2_credential_rejected(
        protection: FakeProtectionCfg,
    ) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());

        let fidl_bss = fake_fidl_bss_description!(
            protection => protection,
            ssid: ieee80211::Ssid::try_from(&b"foo"[..]).unwrap(),
            bssid: [42, 42, 42, 42, 42, 42],
        );
        let bss = BssDescription::try_from(fidl_bss).unwrap();
        *test.iface_manager.get_client_iface().connect_fail.lock() = Some(ConnectFail {
            bss: Box::new(bss),
            status_code: fidl_ieee80211::StatusCode::EstablishRsnaFailure,
            is_credential_rejected: true,
            timed_out: false,
            is_owe_transition: false,
            wake_lease: None,
        });

        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        let ssid_req = fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
            ssid: Some(vec![b'f', b'o', b'o']),
            ..Default::default()
        };
        network.set_ssid(&ssid_req).unwrap();
        network.clear_bssid().unwrap();
        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(iface_calls.lock()[0].clone(), ClientIfaceCall::ConnectToNetwork { .. });

        // For WPA2 credential rejection, Android expects Associating (sent at connect start) ->
        // FourwayHandshake -> onDisconnected(FourwayHandshakeTimeout) -> Disconnected
        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );
        assert_eq!(on_state_changed.bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(on_state_changed.id, Some(1));
        assert_eq!(on_state_changed.ssid, Some(vec![b'f', b'o', b'o']));
        assert!(on_state_changed.wake_lease.is_some());

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::FourwayHandshake)
        );
        assert_eq!(on_state_changed.bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(on_state_changed.id, Some(1));
        assert_eq!(on_state_changed.ssid, Some(vec![b'f', b'o', b'o']));
        assert!(on_state_changed.wake_lease.is_some());

        let on_disconnected = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnDisconnected { payload, .. })) => payload
        );
        assert_eq!(on_disconnected.bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(on_disconnected.locally_generated, Some(true));
        assert_eq!(
            on_disconnected.reason_code,
            Some(fidl_ieee80211::ReasonCode::FourwayHandshakeTimeout)
        );
        assert!(on_disconnected.wake_lease.is_some());

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Disconnected)
        );
        assert_eq!(on_state_changed.bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(on_state_changed.id, Some(1));
        assert_eq!(on_state_changed.ssid, Some(vec![b'f', b'o', b'o']));
        assert!(on_state_changed.wake_lease.is_some());
    }

    #[test_case(
        FakeProtectionCfg::Wpa2Wpa3,
        fidl_ieee80211::StatusCode::ChallengeFailure,
        true;
        "wpa2_wpa3_sae_credential_rejected"
    )]
    #[test_case(
        FakeProtectionCfg::Wpa3,
        fidl_ieee80211::StatusCode::EstablishRsnaFailure,
        true;
        "wpa3_credential_rejected"
    )]
    #[test_case(
        FakeProtectionCfg::Wpa2,
        fidl_ieee80211::StatusCode::EstablishRsnaFailure,
        false;
        "wpa2_not_credential_rejected"
    )]
    #[fuchsia::test(add_test_attr = false)]
    fn test_supplicant_sta_network_connect_flow_failure_emits_assoc_rejected(
        protection: FakeProtectionCfg,
        status_code: fidl_ieee80211::StatusCode,
        is_credential_rejected: bool,
    ) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());

        let fidl_bss = fake_fidl_bss_description!(
            protection => protection,
            ssid: ieee80211::Ssid::try_from(&b"foo"[..]).unwrap(),
            bssid: [42, 42, 42, 42, 42, 42],
        );
        let bss = BssDescription::try_from(fidl_bss).unwrap();
        *test.iface_manager.get_client_iface().connect_fail.lock() = Some(ConnectFail {
            bss: Box::new(bss),
            status_code,
            is_credential_rejected,
            timed_out: false,
            is_owe_transition: false,
            wake_lease: None,
        });

        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        let ssid_req = fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
            ssid: Some(vec![b'f', b'o', b'o']),
            ..Default::default()
        };
        network.set_ssid(&ssid_req).unwrap();
        network.clear_bssid().unwrap();
        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );
        assert_eq!(on_state_changed.bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(on_state_changed.id, Some(1));
        assert_eq!(on_state_changed.ssid, Some(vec![b'f', b'o', b'o']));

        let reject = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnAssociationRejected { payload, .. })) => payload
        );
        assert_eq!(reject.bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(reject.ssid, Some(vec![b'f', b'o', b'o']));
        assert_eq!(reject.status_code, Some(status_code));
        assert_eq!(reject.timed_out, Some(false));
    }

    #[fuchsia::test]
    fn test_supplicant_sta_disconnect_signal() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let (_sta_iface, _network, mut cb_stream, mut mcast_stream) =
            establish_open_connection(&mut test, &mut exec);
        // Metrics: for this test, we don't care about the contents of the ConnectResult
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ConnectResult { .. })
        );

        let connection_length_nanos: u16 = rand::random();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(connection_length_nanos.into()));

        *test.iface_manager.get_client_iface().connected_network.lock() =
            Some(ifaces::ConnectedNetwork {
                bssid: Bssid::from([42, 42, 42, 42, 42, 42]),
                rssi: -68,
                snr: Some(25),
            });

        let mocked_disconnect_source = fidl_sme::DisconnectSource::Ap(fidl_sme::DisconnectCause {
            mlme_event_name: fidl_sme::DisconnectMlmeEventName::DeauthenticateIndication,
            reason_code: fidl_fuchsia_wlan_ieee80211::ReasonCode::ReasonInactivity,
        });
        let mocked_is_sme_reconnecting = false;
        let (sme_wake_lease, sme_wake_lease_peer) = zx::EventPair::create();
        test.power_manager.watch_driver_lease(
            sme_wake_lease_peer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
        );
        {
            let client_iface = test.iface_manager.get_client_iface();
            let transaction_handle = client_iface.transaction_handle.lock();
            transaction_handle
                .as_ref()
                .expect("No control handle found")
                .send_on_disconnect(
                    &fidl_sme::DisconnectInfo {
                        is_sme_reconnecting: mocked_is_sme_reconnecting,
                        disconnect_source: mocked_disconnect_source,
                    },
                    Some(sme_wake_lease),
                )
                .expect("Failed to send OnDisconnect");
        }
        test.run_daemon_until_stalled(&mut exec);

        assert!(test.power_manager.was_driver_lease_alive_at_take(PROCESS_DISCONNECT_WAKE_LEASE));
        assert_eq!(
            sme_wake_lease_peer
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );
        assert!(
            test.power_manager.calls.lock().contains(&PROCESS_DISCONNECT_WAKE_LEASE.to_string())
        );
        assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(
                fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnDisconnected { payload, .. }
            )) if payload.wake_lease.is_some()
        );
        assert!(!test.power_manager.is_lease_dropped(PROCESS_DISCONNECT_WAKE_LEASE));

        let on_state_changed = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Disconnected)
        );
        assert!(on_state_changed.wake_lease.is_some());
        drop(on_state_changed);
        assert!(!test.power_manager.is_lease_dropped(PROCESS_DISCONNECT_WAKE_LEASE));

        let mcast_msg = test.run(&mut exec, next_mcast_message(&mut mcast_stream));
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::Disconnect);
        assert!(test.power_manager.is_lease_dropped(PROCESS_DISCONNECT_WAKE_LEASE));

        let iface_calls = test.iface_manager.get_iface_call_history();
        let mut iface_calls = iface_calls.lock();
        let (disconnect_bssid, disconnect_info) = assert_matches!(
            iface_calls.pop().expect("iface call history should not be empty"),
            ClientIfaceCall::OnDisconnect { bssid, info } => (bssid, info)
        );
        assert_eq!(disconnect_bssid, Bssid::from([42, 42, 42, 42, 42, 42]));
        assert_eq!(disconnect_info, mocked_disconnect_source);
        let (reported_bssid, reported_source, connected_duration) = assert_matches!(
            iface_calls.pop().expect("iface call history should include ReportDisconnect"),
            ClientIfaceCall::ReportDisconnect { bssid, source, connected_duration } => {
                (bssid, source, connected_duration)
            }
        );
        assert_eq!(reported_bssid, Bssid::from([42, 42, 42, 42, 42, 42]));
        assert_eq!(reported_source, mocked_disconnect_source);
        assert_eq!(
            connected_duration,
            zx::BootDuration::from_nanos(connection_length_nanos.into())
        );

        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::Disconnect { info }) => {
                assert_eq!(info.connected_duration, zx::BootDuration::from_nanos(connection_length_nanos.into()));
                assert_eq!(info.is_sme_reconnecting, mocked_is_sme_reconnecting);
                assert_eq!(info.disconnect_source, mocked_disconnect_source);
                assert_eq!(info.original_bss_desc.ssid, Ssid::try_from("foo").unwrap());
                assert_eq!(info.original_bss_desc.bssid, Bssid::from([42, 42, 42, 42, 42, 42]));
                assert_eq!(info.current_rssi_dbm, -68);
                assert_eq!(info.current_snr_db, Some(25));
            }
        );
    }

    #[test_case(fidl_sme::ConnectResult {
        code: fidl_fuchsia_wlan_ieee80211::StatusCode::Success,
        is_credential_rejected: false,
        is_reconnect: true,
    }, false; "Successful reconnect")]
    #[test_case(fidl_sme::ConnectResult {
        code: fidl_fuchsia_wlan_ieee80211::StatusCode::RefusedReasonUnspecified,
        is_credential_rejected: false,
        is_reconnect: true,
    }, true; "Failed reconnect")]
    #[test_case(fidl_sme::ConnectResult {
        code: fidl_fuchsia_wlan_ieee80211::StatusCode::RefusedReasonUnspecified,
        is_credential_rejected: false,
        is_reconnect: false,
    }, false; "Ignore non-reconnect result")]
    fn test_supplicant_sta_sme_reconnect(
        reconnect_result: fidl_sme::ConnectResult,
        expect_disconnect: bool,
    ) {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let (_sta_iface, _network, mut cb_stream, mut mcast_stream) =
            establish_open_connection(&mut test, &mut exec);
        // Metrics: for this test, we don't care about the contents of the ConnectResult
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ConnectResult { .. })
        );

        let connection_length_nanos: u16 = rand::random();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(connection_length_nanos.into()));

        let mocked_disconnect_source = fidl_sme::DisconnectSource::Ap(fidl_sme::DisconnectCause {
            mlme_event_name: fidl_sme::DisconnectMlmeEventName::DeauthenticateIndication,
            reason_code: fidl_fuchsia_wlan_ieee80211::ReasonCode::ReasonInactivity,
        });
        let mocked_is_sme_reconnecting = true;
        {
            let client_iface = test.iface_manager.get_client_iface();
            let transaction_handle = client_iface.transaction_handle.lock();
            transaction_handle
                .as_ref()
                .expect("No control handle found")
                .send_on_disconnect(
                    &fidl_sme::DisconnectInfo {
                        is_sme_reconnecting: mocked_is_sme_reconnecting,
                        disconnect_source: mocked_disconnect_source,
                    },
                    None,
                )
                .expect("Failed to send OnDisconnect");
        }

        // No callbacks for disconnect, since we're awaiting a reconnect result.
        test.run_daemon_until_stalled(&mut exec);
        let mut next_callback_fut = cb_stream.next();
        assert_matches!(exec.run_until_stalled(&mut next_callback_fut), Poll::Pending);
        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        // We should always log a disconnect to the metrics module, even if reconnect is pending
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::Disconnect { info }) => {
                assert_eq!(info.connected_duration, zx::BootDuration::from_nanos(connection_length_nanos.into()));
                assert_eq!(info.is_sme_reconnecting, mocked_is_sme_reconnecting);
                assert_eq!(info.disconnect_source, mocked_disconnect_source);
                assert_eq!(info.original_bss_desc.ssid, Ssid::try_from("foo").unwrap());
                assert_eq!(info.original_bss_desc.bssid, Bssid::from([42, 42, 42, 42, 42, 42]));
            }
        );

        // We should also report the disconnect to the scorer immediately, even while reconnecting.
        {
            let iface_calls = test.iface_manager.get_iface_call_history();
            let (reported_bssid, reported_source, connected_duration) = assert_matches!(
                iface_calls.lock().pop().expect("iface call history should include ReportDisconnect"),
                ClientIfaceCall::ReportDisconnect { bssid, source, connected_duration } => {
                    (bssid, source, connected_duration)
                }
            );
            assert_eq!(reported_bssid, Bssid::from([42, 42, 42, 42, 42, 42]));
            assert_eq!(reported_source, mocked_disconnect_source);
            assert_eq!(
                connected_duration,
                zx::BootDuration::from_nanos(connection_length_nanos.into())
            );
        }

        // Send and process the reconnect result.
        {
            let client_iface = test.iface_manager.get_client_iface();
            let locked_handle = client_iface.transaction_handle.lock();
            locked_handle
                .as_ref()
                .unwrap()
                .send_on_connect_result(&reconnect_result, None)
                .expect("Failed to send ConnectResult for reconnect");
        }
        test.run_daemon_until_stalled(&mut exec);

        let power_manager_calls = test.power_manager.calls.lock();
        assert!(power_manager_calls.contains(&"wlanix-process-disconnect".to_string()));
        assert!(power_manager_calls.contains(&"wlanix-process-connect-result".to_string()));
        drop(power_manager_calls);

        if expect_disconnect {
            assert_matches!(
                exec.run_until_stalled(&mut next_callback_fut),
                Poll::Ready(Some(Ok(
                    fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnDisconnected { .. }
                )))
            );
            let on_state_changed = assert_matches!(
                test.run(&mut exec, cb_stream.next()),
                Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. })) => payload
            );
            assert_eq!(
                on_state_changed.new_state,
                Some(fidl_wlanix::StaIfaceCallbackState::Disconnected)
            );

            let mcast_msg = test.run(&mut exec, next_mcast);
            assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::Disconnect);

            let iface_calls = test.iface_manager.get_iface_call_history();
            let mut iface_calls = iface_calls.lock();
            let (disconnect_bssid, disconnect_info) = assert_matches!(
                iface_calls.pop().expect("iface call history should not be empty"),
                ClientIfaceCall::OnDisconnect { bssid, info } => (bssid, info)
            );
            assert_eq!(disconnect_bssid, Bssid::from([42, 42, 42, 42, 42, 42]));
            assert_eq!(disconnect_info, mocked_disconnect_source);
            assert!(
                !iface_calls
                    .iter()
                    .any(|call| matches!(call, ClientIfaceCall::ReportDisconnect { .. })),
                "ReportDisconnect should not be called twice when SME reconnect fails"
            );
        } else {
            // Still no messages, since the reconnect was successful.
            assert_matches!(exec.run_until_stalled(&mut next_callback_fut), Poll::Pending);
            assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);
        }

        // Metrics: no further messages expected, regardless of if reconnect is successful
        assert_matches!(test.telemetry_receiver.try_recv(), Err(_));
    }

    #[fuchsia::test]
    fn test_supplicant_sta_rssi_threshold_breached() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let (_sta_iface, _network, _cb_stream, _mcast_stream) =
            establish_open_connection(&mut test, &mut exec);

        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let wifi_sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        let (callback_client, mut callback_stream) =
            create_request_stream::<fidl_wlanix::WifiStaIfaceEventCallbackMarker>();
        wifi_sta_iface
            .register_event_callback(fidl_wlanix::WifiStaIfaceRegisterEventCallbackRequest {
                callback: Some(callback_client),
                ..Default::default()
            })
            .expect("Failed to register event callback");

        let start_req = fidl_wlanix::WifiStaIfaceStartRssiMonitoringRequest {
            cmd_id: Some(42),
            max_rssi_dbm: Some(-40),
            min_rssi_dbm: Some(-80),
            ..Default::default()
        };
        assert_eq!(
            test.run(&mut exec, wifi_sta_iface.start_rssi_monitoring(&start_req)).unwrap(),
            Ok(())
        );

        let (sme_wake_lease, sme_wake_lease_peer) = zx::EventPair::create();
        test.power_manager.watch_driver_lease(
            sme_wake_lease_peer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
        );
        {
            let client_iface = test.iface_manager.get_client_iface();
            let transaction_handle = client_iface.transaction_handle.lock();
            transaction_handle
                .as_ref()
                .expect("No control handle found")
                .send_on_rssi_threshold_breached(-85, Some(sme_wake_lease))
                .expect("Failed to send OnRssiThresholdBreached");
        }
        test.run_daemon_until_stalled(&mut exec);

        assert!(
            test.power_manager
                .was_driver_lease_alive_at_take(PROCESS_RSSI_THRESHOLD_BREACHED_WAKE_LEASE)
        );
        assert_eq!(
            sme_wake_lease_peer
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );
        assert!(!test.power_manager.is_lease_dropped(PROCESS_RSSI_THRESHOLD_BREACHED_WAKE_LEASE));

        let iface_calls = test.iface_manager.get_iface_call_history();
        let rssi_dbm = assert_matches!(
            iface_calls.lock().pop().expect("iface call history should not be empty"),
            ClientIfaceCall::OnRssiThresholdBreached { rssi_dbm } => rssi_dbm
        );
        assert_eq!(rssi_dbm, -85);

        assert!(
            test.power_manager
                .calls
                .lock()
                .contains(&PROCESS_RSSI_THRESHOLD_BREACHED_WAKE_LEASE.to_string())
        );

        let event = assert_matches!(
            test.run(&mut exec, callback_stream.next()),
            Some(Ok(fidl_wlanix::WifiStaIfaceEventCallbackRequest::OnRssiThresholdBreached { payload, .. })) => payload
        );
        assert_eq!(event.cmd_id, Some(42));
        assert_eq!(event.curr_bssid, Some([42, 42, 42, 42, 42, 42]));
        assert_eq!(event.curr_rssi_dbm, Some(-85));
        assert!(event.wake_lease.is_some());
        drop(event);
        assert!(test.power_manager.is_lease_dropped(PROCESS_RSSI_THRESHOLD_BREACHED_WAKE_LEASE));
    }

    #[fuchsia::test]
    fn test_supplicant_get_signal_poll_results_success() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let (sta_iface, _network, _cb_stream, _mcast_stream) =
            establish_open_connection(&mut test, &mut exec);

        // Mock the signal report response
        let mock_report = fidl_fuchsia_wlan_stats::SignalReport {
            connection_signal_report: Some(fidl_fuchsia_wlan_stats::ConnectionSignalReport {
                rssi_dbm: Some(-53),
                tx_rate_500kbps: Some(300),
                rx_rate_500kbps: Some(144),
                primary: Some(fidl_fuchsia_wlan_ieee80211::ChannelNumber {
                    band: fidl_fuchsia_wlan_ieee80211::WlanBand::FiveGhz,
                    number: 36,
                }),
                bandwidth: Some(fidl_fuchsia_wlan_ieee80211::ChannelBandwidth::Cbw20),
                vht_secondary_80_channel: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        test.iface_manager.get_client_iface().signal_report.lock().replace(mock_report);

        let result = test.run(&mut exec, sta_iface.get_signal_poll_results()).unwrap().unwrap();
        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(iface_calls.lock().last(), Some(ClientIfaceCall::GetSignalReport));

        assert_eq!(result.current_rssi_dbm, Some(-53));
        assert_eq!(result.tx_bitrate_mbps, Some(150)); // 300 / 2
        assert_eq!(result.rx_bitrate_mbps, Some(72)); // 144 / 2
        assert_eq!(result.frequency_mhz, Some(5180)); // Channel 36 center freq

        // Also verify behavior when rx_rate_500kbps is None
        let mock_report_no_rx_rate = fidl_fuchsia_wlan_stats::SignalReport {
            connection_signal_report: Some(fidl_fuchsia_wlan_stats::ConnectionSignalReport {
                rssi_dbm: Some(-53),
                tx_rate_500kbps: Some(300),
                rx_rate_500kbps: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        test.iface_manager.get_client_iface().signal_report.lock().replace(mock_report_no_rx_rate);
        let result = test.run(&mut exec, sta_iface.get_signal_poll_results()).unwrap().unwrap();
        assert_eq!(result.tx_bitrate_mbps, Some(150));
        assert_eq!(result.rx_bitrate_mbps, Some(0));
    }

    #[fuchsia::test]
    fn test_supplicant_sta_roam_result() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let (_sta_iface, _network, _cb_stream, _mcast_stream) =
            establish_open_connection(&mut test, &mut exec);

        let mocked_roam_result = fidl_sme::RoamResult {
            bssid: [0; 6],
            status_code: fidl_fuchsia_wlan_ieee80211::StatusCode::Success,
            original_association_maintained: false,
            bss_description: None,
            disconnect_info: None,
            is_credential_rejected: false,
        };
        let (sme_wake_lease, sme_wake_lease_peer) = zx::EventPair::create();
        test.power_manager.watch_driver_lease(
            sme_wake_lease_peer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
        );
        {
            let client_iface = test.iface_manager.get_client_iface();
            let transaction_handle = client_iface.transaction_handle.lock();
            transaction_handle
                .as_ref()
                .expect("No control handle found")
                .send_on_roam_result(&mocked_roam_result, Some(sme_wake_lease))
                .expect("Failed to send OnRoamResult");
        }
        test.run_daemon_until_stalled(&mut exec);

        assert!(test.power_manager.was_driver_lease_alive_at_take(PROCESS_ROAM_RESULT_WAKE_LEASE));
        assert_eq!(
            sme_wake_lease_peer
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );
        assert!(
            test.power_manager.calls.lock().contains(&PROCESS_ROAM_RESULT_WAKE_LEASE.to_string())
        );
        assert!(test.power_manager.is_lease_dropped(PROCESS_ROAM_RESULT_WAKE_LEASE));
    }

    #[test_case(true)]
    #[test_case(false)]
    #[fuchsia::test(add_test_attr = false)]
    fn test_supplicant_set_power_save_mode(desired: bool) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);

        let req = fidl_wlanix::SupplicantStaIfaceSetPowerSaveRequest {
            enable: Some(desired),
            ..Default::default()
        };
        test.run(&mut exec, sta_iface.set_power_save(req)).unwrap();
        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(iface_calls.lock().last(), Some(ClientIfaceCall::SetPowerSaveMode(s)) if *s == desired);
    }

    #[test_case(true)]
    #[test_case(false)]
    #[fuchsia::test(add_test_attr = false)]
    fn test_supplicant_set_suspend_mode(desired: bool) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);

        let req = fidl_wlanix::SupplicantStaIfaceSetSuspendModeEnabledRequest {
            enable: Some(desired),
            ..Default::default()
        };
        test.run(&mut exec, sta_iface.set_suspend_mode_enabled(req)).unwrap();
        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(iface_calls.lock().last(), Some(ClientIfaceCall::SetSuspendMode(s)) if *s == desired);
    }

    async fn next_mcast_message(
        stream: &mut fidl_wlanix::Nl80211MulticastRequestStream,
    ) -> GenlMessage<Nl80211> {
        let req = stream
            .next()
            .await
            .expect("Failed to request multicast message")
            .expect("Multicast message stream terminated");
        let payload = assert_matches!(
            req,
            fidl_wlanix::Nl80211MulticastRequest::Message { payload, .. } => payload
        );
        let mcast_msg = payload.message.as_ref().expect("Missing message in multicast payload");
        let genl_msg = expect_nl80211_message(mcast_msg);
        match genl_msg.payload.cmd {
            Nl80211Cmd::NewScanResults
            | Nl80211Cmd::ScanAborted
            | Nl80211Cmd::SchedScanResults
            | Nl80211Cmd::Connect
            | Nl80211Cmd::Disconnect => {
                assert!(
                    payload.wake_lease.is_some(),
                    "Expected wake_lease on multicast {:?}",
                    genl_msg.payload.cmd
                );
            }
            _ => {}
        }
        genl_msg
    }

    #[fuchsia::test]
    fn get_nl80211() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let (nl_proxy, nl_server) = create_proxy::<fidl_wlanix::Nl80211Marker>();
        test.wlanix_proxy
            .get_nl80211(fidl_wlanix::WlanixGetNl80211Request {
                nl80211: Some(nl_server),
                ..Default::default()
            })
            .expect("Failed to get Nl80211");
        test.run_daemon_until_stalled(&mut exec);
        assert!(!nl_proxy.is_closed());
    }

    #[fuchsia::test]
    fn unsupported_mcast_group() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "doesnt_exist");
        // The stream should immediately terminate.
        assert_matches!(test.run(&mut exec, mcast_stream.next()), None);
        // serve_nl80211 should remain open and complete cleanly once dropped.
        assert!(!nl80211.is_closed());
        drop(nl80211);
        test.run_daemon_until_stalled(&mut exec);
    }

    #[fuchsia::test]
    fn unsupported_nl80211_command() {
        #[derive(Debug)]
        struct TestNl80211 {
            cmd: u8,
            attrs: Vec<Nl80211Attr>,
        }

        impl netlink_packet_generic::GenlFamily for TestNl80211 {
            fn family_name() -> &'static str {
                "nl80211"
            }

            fn command(&self) -> u8 {
                self.cmd
            }

            fn version(&self) -> u8 {
                1
            }
        }

        impl netlink_packet_utils::Emitable for TestNl80211 {
            fn emit(&self, buffer: &mut [u8]) {
                self.attrs.as_slice().emit(buffer)
            }

            fn buffer_len(&self) -> usize {
                self.attrs.as_slice().buffer_len()
            }
        }

        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();

        // Create an nl80211 message with invalid command
        let genl_message = GenlMessage::from_payload(TestNl80211 { cmd: 255, attrs: vec![] });
        let mut buffer = vec![0u8; genl_message.buffer_len()];
        genl_message.serialize(&mut buffer);
        let invalid_message =
            fidl_wlanix::Nl80211Message::Message(fidl_wlanix::Message { payload: buffer });

        assert_eq!(
            test.run(&mut exec, nl80211.message_v2(&invalid_message)).unwrap(),
            Err(zx::sys::ZX_ERR_INTERNAL)
        );
    }

    #[fuchsia::test]
    fn get_interface() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let get_interface_message = build_nl80211_message(Nl80211Cmd::GetInterface, vec![]);
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&get_interface_message)).unwrap().unwrap(),
        );

        assert_eq!(responses.len(), 2);
        let message = expect_nl80211_message(&responses[0]);
        assert_eq!(message.payload.cmd, Nl80211Cmd::NewInterface);
        assert!(
            message.payload.attrs.contains(&Nl80211Attr::Wiphy(
                ifaces::test_utils::FAKE_IFACE_RESPONSE.phy_id.into()
            ))
        );
        assert!(message.payload.attrs.iter().any(|attr| *attr
            == Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())));
        assert!(
            message
                .payload
                .attrs
                .contains(&Nl80211Attr::Mac(ifaces::test_utils::FAKE_IFACE_RESPONSE.sta_addr))
        );
        assert_matches!(responses[1], fidl_wlanix::Nl80211Message::Done(_));
    }

    #[fuchsia::test]
    fn get_station() {
        let mut exec = fasync::TestExecutor::new();
        let iface_manager = TestIfaceManager::new_with_client();

        let tx_packets = 100;
        let tx_failed = 5;
        let rx_packets = 200;
        let rssi = -53;
        let tx_rate_500kbps = 300;
        let expected_tx_bitrate = 1500; // 300 * 5 = 1500
        let rx_rate_500kbps = 144;
        let expected_rx_bitrate = 720; // 144 * 5 = 720

        // Build stats and signal report for testing iface to use
        {
            let client_iface = iface_manager.get_client_iface();
            let stats = fidl_fuchsia_wlan_stats::IfaceStats {
                connection_stats: Some(fidl_fuchsia_wlan_stats::ConnectionStats {
                    tx_total: Some(tx_packets.into()),
                    tx_drop: Some(tx_failed.into()),
                    rx_unicast_total: Some(rx_packets.into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            client_iface.iface_stats.lock().replace(stats);

            let signal_report = fidl_fuchsia_wlan_stats::SignalReport {
                connection_signal_report: Some(fidl_fuchsia_wlan_stats::ConnectionSignalReport {
                    rssi_dbm: Some(rssi),
                    tx_rate_500kbps: Some(tx_rate_500kbps),
                    rx_rate_500kbps: Some(rx_rate_500kbps),
                    bandwidth: Some(fidl_fuchsia_wlan_ieee80211::ChannelBandwidth::Cbw20),
                    vht_secondary_80_channel: None,
                    ..Default::default()
                }),
                ..Default::default()
            };
            client_iface.signal_report.lock().replace(signal_report);
        }

        let mut test = WlanixTestHelper::new(iface_manager);
        let nl80211 = test.get_nl80211();
        let get_station_message = build_nl80211_message(
            Nl80211Cmd::GetStation,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&get_station_message)).unwrap().unwrap(),
        );
        let message = assert_matches!(
            &responses[0],
            fidl_wlanix::Nl80211Message::Message(fidl_wlanix::Message { payload }) => payload
        );

        verify_get_station_response(
            message,
            tx_packets,
            tx_failed,
            rx_packets,
            rssi,
            expected_tx_bitrate,
            Some(expected_rx_bitrate),
        );

        // Also verify that NL80211_STA_INFO_RX_BITRATE is omitted when rx_rate_500kbps is None
        {
            let client_iface = test.iface_manager.get_client_iface();
            let signal_report = fidl_fuchsia_wlan_stats::SignalReport {
                connection_signal_report: Some(fidl_fuchsia_wlan_stats::ConnectionSignalReport {
                    rssi_dbm: Some(rssi),
                    tx_rate_500kbps: Some(tx_rate_500kbps),
                    rx_rate_500kbps: None,
                    bandwidth: Some(fidl_fuchsia_wlan_ieee80211::ChannelBandwidth::Cbw20),
                    vht_secondary_80_channel: None,
                    ..Default::default()
                }),
                ..Default::default()
            };
            client_iface.signal_report.lock().replace(signal_report);
        }
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&get_station_message)).unwrap().unwrap(),
        );
        let message = assert_matches!(
            &responses[0],
            fidl_wlanix::Nl80211Message::Message(fidl_wlanix::Message { payload }) => payload
        );
        verify_get_station_response(
            message,
            tx_packets,
            tx_failed,
            rx_packets,
            rssi,
            expected_tx_bitrate,
            None,
        );
    }

    fn verify_get_station_response(
        payload: &[u8],
        expected_tx_packets: u32,
        expected_tx_failed: u32,
        expected_rx_packets: u32,
        expected_rssi: i8,
        expected_tx_bitrate: u32,
        expected_rx_bitrate: Option<u32>,
    ) {
        // Constants are from `crate::nl80211::constants`, which isn't exposed
        // because they aren't meant to be used directly.
        const NL80211_ATTR_STA_INFO: u16 = 21;
        const NL80211_STA_INFO_SIGNAL: u16 = 7;
        const NL80211_STA_INFO_TX_BITRATE: u16 = 8;
        const NL80211_STA_INFO_RX_PACKETS: u16 = 9;
        const NL80211_STA_INFO_TX_PACKETS: u16 = 10;
        const NL80211_STA_INFO_TX_FAILED: u16 = 12;
        const NL80211_STA_INFO_RX_BITRATE: u16 = 14;
        const NL80211_RATE_INFO_BITRATE32: u16 = 5;

        // Verify that the response message type has type STA info.
        let sta_info = NlasIterator::new(&payload[4..])
            .find(|nla| nla.clone().expect("Failed to parse NLA").kind() == NL80211_ATTR_STA_INFO)
            .expect("Failed to find STA info in response")
            .expect("Failed to parse STA info");

        // Verify that the STA info has the expected values and no unexpected values.
        for nla in NlasIterator::new(sta_info.value()) {
            let nla = nla.expect("Failed to parse inner NLA");
            match nla.kind() {
                NL80211_STA_INFO_TX_PACKETS => {
                    assert_eq!(parse_u32(nla.value()).unwrap(), expected_tx_packets);
                }
                NL80211_STA_INFO_TX_FAILED => {
                    assert_eq!(parse_u32(nla.value()).unwrap(), expected_tx_failed);
                }
                NL80211_STA_INFO_RX_PACKETS => {
                    assert_eq!(parse_u32(nla.value()).unwrap(), expected_rx_packets);
                }
                NL80211_STA_INFO_SIGNAL => {
                    assert_eq!(nla.value()[0] as i8, expected_rssi);
                }
                NL80211_STA_INFO_TX_BITRATE => {
                    for rate_nla in NlasIterator::new(nla.value()) {
                        let rate_nla = rate_nla.unwrap();
                        if rate_nla.kind() == NL80211_RATE_INFO_BITRATE32 {
                            assert_eq!(parse_u32(rate_nla.value()).unwrap(), expected_tx_bitrate);
                        }
                    }
                }
                NL80211_STA_INFO_RX_BITRATE => {
                    let expected_rx =
                        expected_rx_bitrate.expect("Unexpected NL80211_STA_INFO_RX_BITRATE");
                    for rate_nla in NlasIterator::new(nla.value()) {
                        let rate_nla = rate_nla.unwrap();
                        if rate_nla.kind() == NL80211_RATE_INFO_BITRATE32 {
                            assert_eq!(parse_u32(rate_nla.value()).unwrap(), expected_rx);
                        }
                    }
                }
                _ => {
                    panic!("Unexpected NLA kind: {}", nla.kind());
                }
            }
        }

        // Verify that all attributes are included. The loop above checks the types and values but
        // would ignore missing values.
        let attrs = NlasIterator::new(sta_info.value())
            .collect::<Result<Vec<_>, _>>()
            .expect("Failed to make attrs iter into vec");
        assert!(attrs.iter().any(|nla| nla.kind() == NL80211_STA_INFO_TX_PACKETS));
        assert!(attrs.iter().any(|nla| nla.kind() == NL80211_STA_INFO_TX_FAILED));
        assert!(attrs.iter().any(|nla| nla.kind() == NL80211_STA_INFO_RX_PACKETS));
        assert!(attrs.iter().any(|nla| nla.kind() == NL80211_STA_INFO_SIGNAL));
        assert!(attrs.iter().any(|nla| nla.kind() == NL80211_STA_INFO_TX_BITRATE));
        assert_eq!(
            attrs.iter().any(|nla| nla.kind() == NL80211_STA_INFO_RX_BITRATE),
            expected_rx_bitrate.is_some()
        );

        let attr_kinds: HashSet<u16> = NlasIterator::new(sta_info.value())
            .map(|nla| nla.expect("Failed to parse NLA").kind())
            .collect();

        let mut expected_kinds: HashSet<u16> = [
            NL80211_STA_INFO_TX_PACKETS,
            NL80211_STA_INFO_TX_FAILED,
            NL80211_STA_INFO_RX_PACKETS,
            NL80211_STA_INFO_SIGNAL,
            NL80211_STA_INFO_TX_BITRATE,
        ]
        .into_iter()
        .collect();
        if expected_rx_bitrate.is_some() {
            expected_kinds.insert(NL80211_STA_INFO_RX_BITRATE);
        }

        assert_eq!(attr_kinds, expected_kinds);
    }

    #[fuchsia::test]
    fn trigger_scan() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "scan");
        test.run_daemon_until_stalled(&mut exec);

        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        let trigger_scan_message = build_nl80211_message(
            Nl80211Cmd::TriggerScan,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&trigger_scan_message)).unwrap().unwrap(),
        );
        assert_eq!(responses.len(), 1);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));

        assert_matches!(test.telemetry_receiver.try_recv(), Ok(TelemetryEvent::ScanStart));
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ScanResult { result: wlan_telemetry::ScanResult::Complete { .. } })
        );

        // Before the multicast receiver reads the channel, the duplicated wake lease baton keeps
        // `wlanix-trigger-scan` alive even after `TriggerScan` finishes in wlanix.
        assert!(!test.power_manager.is_lease_dropped("wlanix-trigger-scan"));

        // With our faked scan results we expect an immediate multicast notification.
        let mcast_msg =
            assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Ready(msg) => msg);
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::NewScanResults);

        // Verify that wlanix-trigger-scan was acquired and has been released.
        assert!(test.power_manager.calls.lock().contains(&"wlanix-trigger-scan".to_string()));
        assert!(test.power_manager.is_lease_dropped("wlanix-trigger-scan"));
    }

    #[fuchsia::test]
    fn test_handle_scheduled_scan_events_results_available() {
        let mut exec = fasync::TestExecutor::new();
        let state = Arc::new(Mutex::new(WifiState::default()));
        let (mcast_proxy, mut mcast_stream) =
            create_proxy_and_stream::<fidl_wlanix::Nl80211MulticastMarker>();
        state.lock().scan_multicast_proxies.add_proxy(mcast_proxy);
        let (sender, receiver) = mpsc::unbounded();
        let power_manager = Arc::new(TestPowerManager::new());
        let wake_lease = exec.run_singlethreaded(power_manager.take_wake_lease("test-lease"));

        let mut events_fut = pin!(handle_scheduled_scan_events(Arc::clone(&state), receiver));
        assert_matches!(exec.run_until_stalled(&mut events_fut), Poll::Pending);

        sender
            .unbounded_send(scheduled_scans::ScheduledScanEvent::ResultsAvailable {
                iface_id: 1,
                wake_lease,
            })
            .expect("Failed to send scheduled scan event");

        assert!(!power_manager.is_lease_dropped("test-lease"));
        assert_matches!(exec.run_until_stalled(&mut events_fut), Poll::Pending);
        // The duplicated wake lease baton in the multicast channel keeps the lease active until
        // the recipient reads and drops it.
        assert!(!power_manager.is_lease_dropped("test-lease"));

        let mut next_mcast = mcast_stream.next();
        let payload = assert_matches!(
            exec.run_until_stalled(&mut next_mcast),
            Poll::Ready(Some(Ok(fidl_wlanix::Nl80211MulticastRequest::Message { payload, .. }))) => payload
        );
        assert!(payload.wake_lease.is_some());
        drop(payload);
        assert!(power_manager.is_lease_dropped("test-lease"));
    }

    // Verifies that `handle_scheduled_scan_events` forwards a duplicated wake lease token on the
    // `Nl80211Multicast` message when `ScheduledScanEvent::Stopped` carries a wake lease, keeping
    // the underlying lease active until the multicast receiver drops the token.
    #[fuchsia::test]
    fn test_handle_scheduled_scan_events_stopped() {
        let mut exec = fasync::TestExecutor::new();
        let state = Arc::new(Mutex::new(WifiState::default()));
        let (mcast_proxy, mut mcast_stream) =
            create_proxy_and_stream::<fidl_wlanix::Nl80211MulticastMarker>();
        state.lock().scan_multicast_proxies.add_proxy(mcast_proxy);
        let (sender, receiver) = mpsc::unbounded();
        let power_manager = Arc::new(TestPowerManager::new());
        let wake_lease = exec.run_singlethreaded(power_manager.take_wake_lease("test-lease"));

        let mut events_fut = pin!(handle_scheduled_scan_events(Arc::clone(&state), receiver));
        assert_matches!(exec.run_until_stalled(&mut events_fut), Poll::Pending);

        // Send a `Stopped` event carrying `wake_lease` into `handle_scheduled_scan_events`.
        sender
            .unbounded_send(scheduled_scans::ScheduledScanEvent::Stopped {
                iface_id: 1,
                wake_lease,
            })
            .expect("Failed to send scheduled scan event");

        assert!(!power_manager.is_lease_dropped("test-lease"));
        assert_matches!(exec.run_until_stalled(&mut events_fut), Poll::Pending);
        // After `handle_scheduled_scan_events` processes the event and drops its own `WakeLease`,
        // the duplicated token queued on `mcast_stream` keeps the lease active.
        assert!(!power_manager.is_lease_dropped("test-lease"));

        // Reading and dropping the multicast message payload releases the duplicated token.
        let mut next_mcast = mcast_stream.next();
        let payload = assert_matches!(
            exec.run_until_stalled(&mut next_mcast),
            Poll::Ready(Some(Ok(fidl_wlanix::Nl80211MulticastRequest::Message { payload, .. }))) => payload
        );
        assert!(payload.wake_lease.is_some());
        drop(payload);
        assert!(power_manager.is_lease_dropped("test-lease"));
    }

    #[fuchsia::test]
    fn start_sched_scan() {
        use crate::nl80211::{Nl80211SchedScanMatchAttr, Nl80211SchedScanPlanAttr};
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let client_iface = test.iface_manager.get_client_iface();
        let nl80211 = test.get_nl80211();

        let start_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StartSchedScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanSsids(vec![b"TestSSID".to_vec(), b"".to_vec()]),
                Nl80211Attr::SchedScanMatch(vec![vec![
                    Nl80211SchedScanMatchAttr::Ssid(b"TestMatchSSID".to_vec()),
                    Nl80211SchedScanMatchAttr::Rssi(-50),
                    Nl80211SchedScanMatchAttr::RelativeRssi(10),
                    Nl80211SchedScanMatchAttr::RssiAdjust(5120), // band: 0 (2GHz), delta: 20
                ]]),
                Nl80211Attr::Ie(vec![1, 2, 3]),
                Nl80211Attr::RelativeRssi(5),
                Nl80211Attr::RssiAdjust(62977), // band: 1 (5GHz), delta: -10
                Nl80211Attr::SchedScanDelay(30),
                Nl80211Attr::SchedScanMulti(true),
                Nl80211Attr::SchedScanInterval(40000), // 40 seconds
                Nl80211Attr::SchedScanPlans(vec![vec![
                    Nl80211SchedScanPlanAttr::Interval(20), // 20 seconds
                    Nl80211SchedScanPlanAttr::Iterations(5),
                ]]),
            ],
        );
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message)).unwrap().unwrap(),
        );
        assert_eq!(responses.len(), 1);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));

        let calls = client_iface.calls.lock();
        assert_eq!(calls.len(), 1);
        let request =
            assert_matches!(&calls[0], ClientIfaceCall::StartSchedScan { _request } => _request);

        assert_eq!(request.ssids.as_ref().unwrap().len(), 2);
        assert_eq!(request.ssids.as_ref().unwrap()[0], b"TestSSID".to_vec());
        assert_eq!(request.ssids.as_ref().unwrap()[1], b"".to_vec());

        assert_eq!(request.match_sets.as_ref().unwrap().len(), 1);
        assert_eq!(request.match_sets.as_ref().unwrap()[0].ssid, Some(b"TestMatchSSID".to_vec()));
        assert_eq!(request.match_sets.as_ref().unwrap()[0].min_rssi_threshold, Some(-50));
        assert_eq!(request.match_sets.as_ref().unwrap()[0].relative_rssi_threshold, Some(10));
        assert_eq!(
            request.match_sets.as_ref().unwrap()[0].band_rssi_adjustments,
            Some(vec![fidl_common::BandRssiAdjustment {
                band: fidl_ieee80211::WlanBand::TwoGhz,
                rssi_adjustment: 20
            }])
        );

        let scan_plans = request.scan_plans.as_ref().unwrap();
        assert_eq!(scan_plans.len(), 2);
        assert_eq!(scan_plans[0].interval, 20);
        assert_eq!(scan_plans[0].iterations, 5);
        assert_eq!(scan_plans[1].interval, 40);
        assert_eq!(scan_plans[1].iterations, 0);

        assert_eq!(request.relative_rssi_threshold, Some(5));
        assert_eq!(
            request.band_rssi_adjustments,
            Some(vec![fidl_common::BandRssiAdjustment {
                band: fidl_ieee80211::WlanBand::FiveGhz,
                rssi_adjustment: -10
            }])
        );
    }

    #[fuchsia::test]
    fn stop_sched_scan() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let client_iface = test.iface_manager.get_client_iface();
        let nl80211 = test.get_nl80211();

        let stop_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StopSchedScan,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&stop_sched_scan_message)).unwrap().unwrap(),
        );
        assert_eq!(responses.len(), 1);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));
        assert!(client_iface.calls.lock().is_empty());
    }

    #[fuchsia::test]
    fn restart_sched_scan_holds_wake_lease_until_started() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let client_iface = test.iface_manager.get_client_iface();
        let nl80211 = test.get_nl80211();
        let power_manager = Arc::clone(&test.power_manager);
        let leases_taken = || {
            power_manager.calls.lock().iter().filter(|c| *c == "wlanix-start-sched-scan").count()
        };

        let start_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StartSchedScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanSsids(vec![b"TestSSID".to_vec()]),
                Nl80211Attr::SchedScanInterval(40000),
            ],
        );

        // Start a first scheduled scan.
        assert_matches!(
            test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message)),
            Ok(Ok(_))
        );
        assert_matches!(
            test.scheduled_scan_controller.states.lock().get(&1),
            Some(ScheduledScanState::FirmwareScansActive { .. })
        );
        assert_eq!(leases_taken(), 1);
        assert!(test.power_manager.is_lease_dropped("wlanix-start-sched-scan"));

        // Start a second one, which replaces the first, and keep its start pending.
        let (mut yield_sender, yielding_rx) = mpsc::channel(1);
        *client_iface.start_sched_scan_yielding_rx.lock() = Some(yielding_rx);
        let mut second_start_fut = pin!(nl80211.message_v2(&start_sched_scan_message));
        test.run_daemon_until_stalled(&mut exec);
        assert_matches!(exec.run_until_stalled(&mut second_start_fut), Poll::Pending);

        // The first scan is already gone, and the wake lease covers the pending start.
        assert_matches!(
            test.scheduled_scan_controller.states.lock().get(&1),
            Some(ScheduledScanState::Starting)
        );
        assert_eq!(leases_taken(), 2);
        assert!(!test.power_manager.is_lease_dropped("wlanix-start-sched-scan"));

        // Once the start completes, the wake lease is dropped.
        yield_sender.try_send(()).expect("Failed to resume start_sched_scan");
        let responses = deserialize(test.run(&mut exec, &mut second_start_fut).unwrap().unwrap());
        assert_eq!(responses.len(), 1);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));
        assert_matches!(
            test.scheduled_scan_controller.states.lock().get(&1),
            Some(ScheduledScanState::FirmwareScansActive { .. })
        );
        assert!(test.power_manager.is_lease_dropped("wlanix-start-sched-scan"));
    }

    #[fuchsia::test]
    fn test_start_sched_scan_fallback_to_software_scheduled_scan() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        // Make start_sched_scan fail with NOT_SUPPORTED
        *test.iface_manager.get_client_iface().fail_start_sched_scan.lock() = true;
        let nl80211 = test.get_nl80211();
        // Set charging to true to trigger the loop
        test.scheduled_scan_controller.set_charging_state(true);

        let attrs = vec![
            Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
            Nl80211Attr::ScanSsids(vec![b"TestSSID".to_vec()]),
            Nl80211Attr::SchedScanInterval(40),
        ];
        let start_sched_scan_message = build_nl80211_message(Nl80211Cmd::StartSchedScan, attrs);
        assert_matches!(
            test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message)),
            Ok(Ok(_))
        );
        // Verify that state transitioned to SoftwareScansActive
        assert_matches!(
            test.scheduled_scan_controller.states.lock().get(&1),
            Some(ScheduledScanState::SoftwareScansActive { .. })
        );

        // The failed firmware start still took a wake lease, and dropped it once it was done.
        assert!(test.power_manager.calls.lock().contains(&"wlanix-start-sched-scan".to_string()));
        assert!(test.power_manager.is_lease_dropped("wlanix-start-sched-scan"));
    }

    #[fuchsia::test]
    fn test_stop_sched_scan_clears_software_scheduled_scan() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let iface = test.iface_manager.get_client_iface();
        let nl80211 = test.get_nl80211();

        // Setup pending request and task
        test.scheduled_scan_controller.states.lock().insert(
            1,
            ScheduledScanState::SoftwareScansActive {
                request: fidl_common::ScheduledScanRequest::default(),
                iface: iface as Arc<dyn ClientIface>,
                task: fasync::Task::spawn(async {}),
            },
        );

        let attrs =
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())];
        let stop_sched_scan_message = build_nl80211_message(Nl80211Cmd::StopSchedScan, attrs);
        assert_matches!(
            test.run(&mut exec, nl80211.message_v2(&stop_sched_scan_message)),
            Ok(Ok(_))
        );
        // Verify that state transitioned to empty map
        assert!(test.scheduled_scan_controller.states.lock().is_empty());
    }

    #[fuchsia::test]
    fn test_start_sched_scan_spawns_task() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();

        let start_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StartSchedScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanSsids(vec![b"TestSSID".to_vec()]),
                Nl80211Attr::SchedScanInterval(40),
            ],
        );
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message)).unwrap().unwrap(),
        );
        assert_eq!(responses.len(), 1);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));
        assert_matches!(
            test.scheduled_scan_controller.states.lock().get(&1),
            Some(ScheduledScanState::FirmwareScansActive { .. })
        );
    }

    #[fuchsia::test]
    fn test_stop_sched_scan_clears_state() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();

        // Start it first
        let start_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StartSchedScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanSsids(vec![b"TestSSID".to_vec()]),
                Nl80211Attr::SchedScanInterval(40),
            ],
        );
        let _ = test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message));

        // Stop it
        let stop_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StopSchedScan,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&stop_sched_scan_message)).unwrap().unwrap(),
        );
        assert_eq!(responses.len(), 1);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));
        assert!(test.scheduled_scan_controller.states.lock().is_empty());
    }

    #[fuchsia::test]
    fn test_on_scheduled_scan_stopped() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let client_iface = test.iface_manager.get_client_iface();
        let nl80211 = test.get_nl80211();
        // Setup multicast channel
        let mut stream = test.get_nl80211_multicast(&nl80211, "scan");
        test.run_daemon_until_stalled(&mut exec);

        // Start it
        let start_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StartSchedScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanSsids(vec![b"TestSSID".to_vec()]),
                Nl80211Attr::SchedScanInterval(40),
            ],
        );
        let _ = test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message));

        // Get control handle and send Epitaph instead of event
        let control_handle = client_iface.pno_transaction_handle.lock().take().unwrap();
        control_handle.shutdown_with_epitaph(Ok(()));
        test.run_daemon_until_stalled(&mut exec);

        // Verify state cleaned up and multicast message sent
        assert!(test.scheduled_scan_controller.states.lock().is_empty());
        let genl_msg = test.run(&mut exec, next_mcast_message(&mut stream));
        assert_eq!(genl_msg.header.cmd, Nl80211Cmd::SchedScanStopped as u8);
    }

    #[fuchsia::test]
    fn restart_and_explicit_stop_sched_scan_multicast_and_wake_lease() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let mut stream = test.get_nl80211_multicast(&nl80211, "scan");
        test.run_daemon_until_stalled(&mut exec);

        let start_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StartSchedScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanSsids(vec![b"TestSSID".to_vec()]),
                Nl80211Attr::SchedScanInterval(40000),
            ],
        );

        // Start a scheduled scan, then replace it with a second StartSchedScan.
        for _ in 0..2 {
            let responses = deserialize(
                test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message))
                    .unwrap()
                    .unwrap(),
            );
            assert_eq!(responses.len(), 1);
            assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));
        }

        // Replacing a scheduled scan does not emit SchedScanStopped or acquire a stop wake lease.
        let mut next_mcast_raw = stream.next();
        assert_matches!(exec.run_until_stalled(&mut next_mcast_raw), Poll::Pending);
        assert!(
            !test.power_manager.calls.lock().contains(&"wlanix-sched-scan-stopped".to_string())
        );

        // An explicit StopSchedScan sends the unicast ACK and emits SchedScanStopped with a
        // wake lease.
        let stop_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StopSchedScan,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let stop_responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&stop_sched_scan_message)).unwrap().unwrap(),
        );
        assert_eq!(stop_responses.len(), 1);
        assert_matches!(stop_responses[0], fidl_wlanix::Nl80211Message::Ack(_));

        let payload = assert_matches!(
            exec.run_until_stalled(&mut next_mcast_raw),
            Poll::Ready(Some(Ok(fidl_wlanix::Nl80211MulticastRequest::Message { payload, .. }))) => payload
        );
        assert!(payload.wake_lease.is_some());
        let mcast_msg = payload.message.as_ref().expect("Expected multicast message");
        let genl_msg = expect_nl80211_message(mcast_msg);
        assert_eq!(genl_msg.header.cmd, Nl80211Cmd::SchedScanStopped as u8);
        assert!(test.power_manager.calls.lock().contains(&"wlanix-sched-scan-stopped".to_string()));

        // A second StopSchedScan when no scan is active ACKs without emitting SchedScanStopped.
        let idle_stop_responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&stop_sched_scan_message)).unwrap().unwrap(),
        );
        assert_eq!(idle_stop_responses.len(), 1);
        assert_matches!(idle_stop_responses[0], fidl_wlanix::Nl80211Message::Ack(_));
        let mut next_mcast_raw = stream.next();
        assert_matches!(exec.run_until_stalled(&mut next_mcast_raw), Poll::Pending);
    }

    #[fuchsia::test]
    fn test_on_scheduled_scan_results() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let client_iface = test.iface_manager.get_client_iface();
        let nl80211 = test.get_nl80211();
        // Setup multicast channel
        let mut stream = test.get_nl80211_multicast(&nl80211, "scan");
        test.run_daemon_until_stalled(&mut exec);

        // Start it
        let start_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StartSchedScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanSsids(vec![b"TestSSID".to_vec()]),
                Nl80211Attr::SchedScanInterval(40),
            ],
        );
        let _ = test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message));

        // Get control handle, create a fake VMO with scan results, and send event
        let control_handle = client_iface.pno_transaction_handle.lock().take().unwrap();
        let results = vec![ifaces::test_utils::fake_scan_result()];
        let vmo = wlan_common::scan::write_vmo(results).unwrap();
        control_handle.send_on_scheduled_scan_matches_available(vmo, None).unwrap();
        test.run_daemon_until_stalled(&mut exec);

        // Verify cache updated
        let calls = client_iface.calls.lock();
        assert!(calls.iter().any(|c| matches!(c, ClientIfaceCall::UpdateLastScanResults(_))));
        drop(calls);

        // Verify multicast message sent
        let genl_msg = test.run(&mut exec, next_mcast_message(&mut stream));
        assert_eq!(genl_msg.header.cmd, Nl80211Cmd::SchedScanResults as u8);
    }

    #[fuchsia::test]
    fn test_start_sched_scan_only_when_charging() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let client_calls = test.iface_manager.get_iface_call_history();

        // Not charging, scheduled scans should be rejected.
        test.scheduled_scan_controller.set_charging_state(false);

        let start_sched_scan_message = build_nl80211_message(
            Nl80211Cmd::StartSchedScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::SchedScanInterval(10000),
            ],
        );

        // Check that the scan is rejected.
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message)).unwrap().unwrap(),
        );
        assert_eq!(responses.len(), 1);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));

        // Verify the iface_manager did receive a StartSchedScan call inside its history
        assert!(
            client_calls.lock().iter().any(|c| matches!(c, ClientIfaceCall::StartSchedScan { .. }))
        );

        // Case 2: is_charging is true
        test.scheduled_scan_controller.set_charging_state(true);
        // It should ack successfully
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message)).unwrap().unwrap(),
        );
        assert_eq!(responses.len(), 1);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));

        // It should have called start_sched_scan on the client interface mock
        assert!(
            client_calls.lock().iter().any(|c| matches!(c, ClientIfaceCall::StartSchedScan { .. }))
        );
    }

    #[fuchsia::test]
    fn test_start_sched_scan_sends_results_workaround() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let client_iface = test.iface_manager.get_client_iface();
        // Make start_sched_scan fail with NOT_SUPPORTED to trigger workaround
        *client_iface.fail_start_sched_scan.lock() = true;

        // Populate scan results in the mock
        let scan_result = fidl_sme::ScanResult {
            bss_description: fake_fidl_bss_description!(protection => FakeProtectionCfg::Open,
                ssid: Ssid::try_from(b"TestMatchSSID".to_vec()).unwrap(),
                bssid: [1, 2, 3, 4, 5, 6],
                rssi_dbm: -30,
            ),
            compatibility: fidl_sme::Compatibility::Compatible(fidl_sme::Compatible {
                mutual_security_protocols: vec![],
            }),
            timestamp_nanos: 0,
        };
        client_iface.scan_results.lock().push(scan_result);

        let nl80211 = test.get_nl80211();
        // Set the scan multicast channel for sched scan results to be sent over
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "scan");
        test.run_daemon_until_stalled(&mut exec);
        // Set charging to true so scan starts
        test.scheduled_scan_controller.set_charging_state(true);

        // Add match set for TestMatchSSID
        let attrs = vec![
            Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
            Nl80211Attr::SchedScanInterval(10000),
            Nl80211Attr::SchedScanMatch(vec![vec![Nl80211SchedScanMatchAttr::Ssid(
                b"TestMatchSSID".to_vec(),
            )]]),
        ];
        let start_sched_scan_message = build_nl80211_message(Nl80211Cmd::StartSchedScan, attrs);
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&start_sched_scan_message)).unwrap().unwrap(),
        );
        // Verify that the sched scan command was acked.
        assert_eq!(responses.len(), 1);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));

        // Check if we received the multicast message
        let genl_msg = test.run(&mut exec, next_mcast_message(&mut mcast_stream));
        assert_eq!(genl_msg.payload.cmd, Nl80211Cmd::SchedScanResults);
    }

    // This test verifies the software scheduled scan workaround behavior when battery info changes.
    // TODO(b/498247761): Remove once firmware scheduled scans are supported.
    #[fuchsia::test]
    fn test_software_scheduled_scan_report_battery_updates() {
        use fidl_fuchsia_power_battery::{BatteryInfo, ChargeStatus};
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let watcher = test.enable_battery_manager(&mut exec);

        // Run battery updates stream and verify charging state transitions
        for (status, expected) in
            [(ChargeStatus::Charging, true), (ChargeStatus::Discharging, false)]
        {
            let info = BatteryInfo { charge_status: Some(status), ..Default::default() };
            test.run(&mut exec, watcher.on_change_battery_info(&info, None))
                .expect("OnChangeBatteryInfo failed");
            assert_eq!(test.scheduled_scan_controller.is_charging(), expected);
        }
    }

    #[fuchsia::test]
    fn get_station_during_scan() {
        let mut exec = fasync::TestExecutor::new();
        let (iface_manager, scan_end_sender) =
            TestIfaceManager::new_with_client_and_scan_end_sender();
        let mut test = WlanixTestHelper::new(iface_manager);
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "scan");
        test.run_daemon_until_stalled(&mut exec);

        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        let trigger_scan_message = build_nl80211_message(
            Nl80211Cmd::TriggerScan,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let trigger_scan_fut = nl80211.message_v2(&trigger_scan_message);
        test.run_daemon_until_stalled(&mut exec);
        assert_matches!(test.telemetry_receiver.try_recv(), Ok(TelemetryEvent::ScanStart));

        // While the scan is running, handle a GetStation request.
        let get_station_message = build_nl80211_message(
            Nl80211Cmd::GetStation,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let station_responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&get_station_message)).unwrap().unwrap(),
        );
        assert_eq!(station_responses.len(), 1);
        assert_matches!(station_responses[0], fidl_wlanix::Nl80211Message::Message(_));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        // Now the scan can wrap up.
        scan_end_sender.send(Ok(ScanEnd::Complete)).expect("Failed to send scan result");
        let responses = deserialize(test.run(&mut exec, trigger_scan_fut).unwrap().unwrap());
        assert_eq!(responses.len(), 1);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Ack(_));

        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ScanResult { result: wlan_telemetry::ScanResult::Complete { .. } })
        );

        // With our faked scan results we expect an immediate multicast notification.
        let mcast_msg =
            assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Ready(msg) => msg);
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::NewScanResults);
    }

    #[fuchsia::test]
    fn trigger_scan_no_iface_arg() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let trigger_scan_message = build_nl80211_message(Nl80211Cmd::TriggerScan, vec![]);
        assert_eq!(
            test.run(&mut exec, nl80211.message_v2(&trigger_scan_message)).unwrap(),
            Err(zx::sys::ZX_ERR_INVALID_ARGS)
        );
    }

    #[fuchsia::test]
    fn trigger_scan_invalid_iface() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let trigger_scan_message =
            build_nl80211_message(Nl80211Cmd::TriggerScan, vec![Nl80211Attr::IfaceIndex(123)]);
        assert_eq!(
            test.run(&mut exec, nl80211.message_v2(&trigger_scan_message)).unwrap(),
            Err(zx::sys::ZX_ERR_NOT_FOUND)
        );
    }

    #[test_case(vec![2412, 5180, 2412], vec![1, 36]; "deduplicated and sorted frequencies")]
    #[test_case(vec![2412, 99999], vec![1]; "mixed valid and invalid frequencies")]
    fn trigger_scan_with_frequencies(frequencies: Vec<u32>, expected_channels: Vec<u8>) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();

        let trigger_scan_message = build_nl80211_message(
            Nl80211Cmd::TriggerScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanFrequencies(frequencies),
            ],
        );
        assert_matches!(test.run(&mut exec, nl80211.message_v2(&trigger_scan_message)), Ok(Ok(_)));

        let calls = test.iface_manager.get_iface_call_history();
        assert!(calls.lock().iter().any(|c| matches!(
            c,
            ClientIfaceCall::TriggerScan { ssids, channels }
                if ssids.is_empty() && *channels == expected_channels
        )));
    }

    #[test_case(
        vec![b"TargetNetwork".to_vec()],
        vec![Ssid::try_from("TargetNetwork").unwrap()];
        "named ssid"
    )]
    #[test_case(vec![vec![]], vec![Ssid::empty()]; "wildcard ssid")]
    #[test_case(vec![], vec![]; "empty ssid list")]
    fn trigger_scan_ssids(raw_ssids: Vec<Vec<u8>>, expected_ssids: Vec<Ssid>) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();

        let trigger_scan_message = build_nl80211_message(
            Nl80211Cmd::TriggerScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanSsids(raw_ssids),
                Nl80211Attr::ScanFrequencies(vec![2412]),
            ],
        );
        assert_matches!(test.run(&mut exec, nl80211.message_v2(&trigger_scan_message)), Ok(Ok(_)));

        let calls = test.iface_manager.get_iface_call_history();
        assert!(calls.lock().iter().any(|c| matches!(
            c,
            ClientIfaceCall::TriggerScan { ssids, channels }
                if *ssids == expected_ssids && *channels == vec![1]
        )));
    }

    #[test]
    fn trigger_scan_invalid_ssid_len_rejected() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();

        let invalid_ssid = vec![b'a'; 33];
        let trigger_scan_message = build_nl80211_message(
            Nl80211Cmd::TriggerScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanSsids(vec![invalid_ssid]),
            ],
        );
        assert_eq!(
            test.run(&mut exec, nl80211.message_v2(&trigger_scan_message)).unwrap(),
            Err(zx::sys::ZX_ERR_INVALID_ARGS)
        );
    }

    #[test]
    fn trigger_scan_too_many_ssids_rejected() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();

        let ssids = (0..=MAX_SCAN_SSIDS).map(|i| format!("ssid{i}").into_bytes()).collect();
        let trigger_scan_message = build_nl80211_message(
            Nl80211Cmd::TriggerScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanSsids(ssids),
            ],
        );
        assert_eq!(
            test.run(&mut exec, nl80211.message_v2(&trigger_scan_message)).unwrap(),
            Err(zx::sys::ZX_ERR_INVALID_ARGS)
        );
    }

    #[test_case(vec![]; "empty frequencies")]
    #[test_case(vec![99999]; "all invalid frequencies")]
    fn trigger_scan_empty_or_invalid_frequencies_rejected(frequencies: Vec<u32>) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();

        let trigger_scan_message = build_nl80211_message(
            Nl80211Cmd::TriggerScan,
            vec![
                Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into()),
                Nl80211Attr::ScanFrequencies(frequencies),
            ],
        );
        assert_eq!(
            test.run(&mut exec, nl80211.message_v2(&trigger_scan_message)).unwrap(),
            Err(zx::sys::ZX_ERR_INVALID_ARGS)
        );
    }

    #[test_case(Ok(ScanEnd::Cancelled), wlan_telemetry::ScanResult::Cancelled; "Scan cancelled by user")]
    #[test_case(Err(format_err!("scan ended unexpectedly")), wlan_telemetry::ScanResult::Failed; "Scan fails with error")]
    fn trigger_scan_failed_or_cancelled(
        scan_result: Result<ScanEnd, Error>,
        expected_telemetry_result: wlan_telemetry::ScanResult,
    ) {
        let mut exec = fasync::TestExecutor::new();
        let (iface_manager, scan_end_sender) =
            TestIfaceManager::new_with_client_and_scan_end_sender();
        let mut test = WlanixTestHelper::new(iface_manager);
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "scan");
        test.run_daemon_until_stalled(&mut exec);

        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        let trigger_scan_message = build_nl80211_message(
            Nl80211Cmd::TriggerScan,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let _ = test.run(&mut exec, nl80211.message_v2(&trigger_scan_message)).unwrap();
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);
        assert_matches!(test.telemetry_receiver.try_recv(), Ok(TelemetryEvent::ScanStart));

        // After ending the scan we expect wlanix to broadcast the scan abort.
        scan_end_sender.send(scan_result).expect("Failed to send scan result");
        let message = test.run(&mut exec, next_mcast);
        assert_eq!(message.payload.cmd, Nl80211Cmd::ScanAborted);

        let scan_result = assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ScanResult { result }) => result
        );
        assert_eq!(scan_result, expected_telemetry_result);
    }

    #[fuchsia::test]
    fn abort_scan_sends_telemetry() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "scan");
        test.run_daemon_until_stalled(&mut exec);

        let mut next_mcast = pin!(next_mcast_message(&mut mcast_stream));
        assert_matches!(exec.run_until_stalled(&mut next_mcast), Poll::Pending);

        let abort_scan_message = build_nl80211_message(
            Nl80211Cmd::AbortScan,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let _ = test.run(&mut exec, nl80211.message_v2(&abort_scan_message)).unwrap();

        let scan_result = assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::ScanResult { result }) => result
        );
        assert_eq!(scan_result, wlan_telemetry::ScanResult::Cancelled);
    }

    #[fuchsia::test]
    fn get_scan_results() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let get_scan_message = build_nl80211_message(
            Nl80211Cmd::GetScan,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&get_scan_message)).unwrap().unwrap(),
        );
        assert_eq!(responses.len(), 2);
        assert_matches!(responses[0], fidl_wlanix::Nl80211Message::Message(_));
        assert_matches!(responses[1], fidl_wlanix::Nl80211Message::Done(_));
    }

    #[fuchsia::test]
    fn get_scan_results_with_invalid_channel() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let client_iface = test.iface_manager.get_client_iface();

        let mut valid_scan = ifaces::test_utils::fake_scan_result();
        let valid_bssid = [1, 1, 1, 1, 1, 1];
        valid_scan.bss_description.bssid = valid_bssid;
        valid_scan.bss_description.primary.number = 1;

        let mut invalid_scan = ifaces::test_utils::fake_scan_result();
        invalid_scan.bss_description.bssid = [2, 2, 2, 2, 2, 2];
        // Channel 197 is invalid but could be a valid channel one day.
        invalid_scan.bss_description.primary.number = 197;

        *client_iface.scan_results.lock() = vec![valid_scan, invalid_scan];

        let nl80211 = test.get_nl80211();
        let get_scan_message = build_nl80211_message(
            Nl80211Cmd::GetScan,
            vec![Nl80211Attr::IfaceIndex(ifaces::test_utils::FAKE_IFACE_RESPONSE.id.into())],
        );
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&get_scan_message)).unwrap().unwrap(),
        );

        // We expect only the valid result and the "Done" message. One "NewScanResults" message is
        // sent for each scan result.
        assert_eq!(responses.len(), 2);
        let message = expect_nl80211_message(&responses[0]);
        assert_eq!(message.payload.cmd, Nl80211Cmd::NewScanResults);
        assert!(message.payload.attrs.iter().any(|attr| matches!(attr, Nl80211Attr::Bss(bss_attrs)
            if bss_attrs.iter().any(|bss_attr| matches!(bss_attr, crate::nl80211::Nl80211BssAttr::Bssid(bssid) if *bssid == valid_bssid))
        )));
        assert_matches!(responses[1], fidl_wlanix::Nl80211Message::Done(_));
    }

    #[fuchsia::test]
    fn get_scan_results_no_iface_args() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let get_scan_message = build_nl80211_message(Nl80211Cmd::GetScan, vec![]);
        assert_eq!(
            test.run(&mut exec, nl80211.message_v2(&get_scan_message)).unwrap(),
            Err(zx::sys::ZX_ERR_INVALID_ARGS)
        );
    }

    fn deserialize(vmo: zx::Vmo) -> Vec<fidl_wlanix::Nl80211Message> {
        let value = vmo.read_to_vec(0, vmo.get_content_size().unwrap()).unwrap();
        fidl::unpersist::<fidl_wlanix::Nl80211MessageArray>(&value).unwrap().messages
    }

    #[fuchsia::test]
    fn get_reg() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let get_reg_message =
            build_nl80211_message(Nl80211Cmd::GetReg, vec![Nl80211Attr::Wiphy(TEST_PHY_ID.into())]);
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&get_reg_message)).unwrap().unwrap(),
        );

        assert_eq!(responses.len(), 1);
        let message = expect_nl80211_message(&responses[0]);
        assert_eq!(message.payload.cmd, Nl80211Cmd::GetReg);
        // The default for the test class is XX
        assert!(message.payload.attrs.contains(&Nl80211Attr::RegulatoryRegionAlpha2(*b"XX")));
    }

    #[test_case(COUNTRY_CODE_WORLDWIDE_FUCHSIA; "WW")]
    #[test_case(COUNTRY_CODE_WORLDWIDE_COMMON; "00")]
    fn get_reg_worldwide_is_zeroes(country_code: [u8; 2]) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        // Set the Fake IfaceManager to return country code WW
        exec.run_singlethreaded(test.iface_manager.set_country(0, country_code)).unwrap();
        let nl80211 = test.get_nl80211();

        let get_reg_message =
            build_nl80211_message(Nl80211Cmd::GetReg, vec![Nl80211Attr::Wiphy(TEST_PHY_ID.into())]);
        let responses = deserialize(
            test.run(&mut exec, nl80211.message_v2(&get_reg_message)).unwrap().unwrap(),
        );

        assert_eq!(responses.len(), 1);
        let message = expect_nl80211_message(&responses[0]);
        assert_eq!(message.payload.cmd, Nl80211Cmd::GetReg);
        // The country code 00 should be returned instead of WW
        assert!(
            message
                .payload
                .attrs
                .contains(&Nl80211Attr::RegulatoryRegionAlpha2(COUNTRY_CODE_WORLDWIDE_COMMON))
        );
    }

    #[fuchsia::test]
    fn test_serve_phy_events_on_country_code_change() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "regulatory");
        test.run_daemon_until_stalled(&mut exec);

        // There should be no multicast messages when there have been no events.
        assert_matches!(
            exec.run_until_stalled(&mut pin!(next_mcast_message(&mut mcast_stream))),
            Poll::Pending
        );

        for code in [b"US", b"CA"] {
            // Send the code up from the phy and verify we see a multicast message.
            test.phy_events.send_on_country_code_change(1, code).expect("Failed to send event");
            let message = test.run(&mut exec, next_mcast_message(&mut mcast_stream));
            assert_eq!(message.payload.cmd, Nl80211Cmd::RegChange);
            assert!(message.payload.attrs.contains(&Nl80211Attr::RegulatoryRegionAlpha2(*code)));
            assert!(message.payload.attrs.contains(&Nl80211Attr::RegulatoryRegionType(0)));
            // There should be no more messages to get.
            assert_matches!(
                exec.run_until_stalled(&mut pin!(next_mcast_message(&mut mcast_stream))),
                Poll::Pending
            );
        }
    }

    #[test_case(COUNTRY_CODE_WORLDWIDE_FUCHSIA; "WW")]
    #[test_case(COUNTRY_CODE_WORLDWIDE_COMMON; "00")]
    fn test_on_country_code_change_world_wide_ww(country_code: [u8; 2]) {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "regulatory");
        test.run_daemon_until_stalled(&mut exec);

        // Send up WW from the phy for worldwide mode
        test.phy_events
            .send_on_country_code_change(1, &country_code)
            .expect("Failed to send event");
        // We should see a multicast message.
        let message = test.run(&mut exec, next_mcast_message(&mut mcast_stream));

        // Wlanix should send up 00 with the "country" domain type. 00 should be sent up as
        // is or if WW is sent up, it will be replaced with 00.
        assert_eq!(message.payload.cmd, Nl80211Cmd::RegChange);
        assert!(message.payload.attrs.contains(&Nl80211Attr::RegulatoryRegionAlpha2(*b"00")));
        assert!(message.payload.attrs.contains(&Nl80211Attr::RegulatoryRegionType(1)));
    }

    #[fuchsia::test]
    fn test_reset_tx_power_scenario_succeeds() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, TEST_PHY_ID.into());

        test.run(&mut exec, chip.reset_tx_power_scenario()).expect("ResetTxPowerScenario failed");
        // The TestIfaceManager should have a reset request logged
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![IfaceManagerCall::ResetTxPowerScenario(TEST_PHY_ID)]
        );
    }

    #[fuchsia::test]
    fn test_reset_tx_power_scenario_fails() {
        let mut exec = fasync::TestExecutor::new();
        // Configure the reset Tx power scenario call to fail.
        let mut test =
            WlanixTestHelper::new(TestIfaceManager::new().mock_reset_tx_power_scenario_failure());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, TEST_PHY_ID.into());

        test.run(&mut exec, chip.reset_tx_power_scenario()).expect("ResetTxPowerScenario failed");
        // The TestIfaceManager should have a reset request logged
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![IfaceManagerCall::ResetTxPowerScenario(TEST_PHY_ID)]
        );
    }

    #[fuchsia::test]
    fn test_set_tx_power_scenario_succeeds() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, TEST_PHY_ID.into());

        test.run(
            &mut exec,
            chip.select_tx_power_scenario(fidl_wlanix::WifiChipTxPowerScenario::OnBodyCellOff),
        )
        .expect("SelectTxPowerScenario failed");
        // The TestIfaceManager should have a set request logged
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![IfaceManagerCall::SetTxPowerScenario {
                phy_id: TEST_PHY_ID,
                scenario: fidl_internal::TxPowerScenario::BodyCellOff,
            }]
        );
    }

    #[fuchsia::test]
    fn test_set_tx_power_scenario_fails() {
        let mut exec = fasync::TestExecutor::new();
        // Configure the set Tx power scenario call to fail.
        let mut test =
            WlanixTestHelper::new(TestIfaceManager::new().mock_set_tx_power_scenario_failure());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, TEST_PHY_ID.into());

        test.run(
            &mut exec,
            chip.select_tx_power_scenario(fidl_wlanix::WifiChipTxPowerScenario::VoiceCall),
        )
        .expect("SelectTxPowerScenario failed");
        // The TestIfaceManager should have a set request logged
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![IfaceManagerCall::SetTxPowerScenario {
                phy_id: TEST_PHY_ID,
                scenario: fidl_internal::TxPowerScenario::VoiceCall,
            }]
        );
    }

    #[test_case(fidl_wlanix::WifiChipTxPowerScenario::VoiceCall, Some(fidl_internal::TxPowerScenario::VoiceCall); "Voice Call")]
    #[test_case(fidl_wlanix::WifiChipTxPowerScenario::OnBodyCellOff, Some(fidl_internal::TxPowerScenario::BodyCellOff); "Body Cell Off")]
    #[test_case(fidl_wlanix::WifiChipTxPowerScenario::OnBodyCellOn, Some(fidl_internal::TxPowerScenario::BodyCellOn); "Body Cell On")]
    #[test_case(fidl_wlanix::WifiChipTxPowerScenario::OnHeadCellOff, Some(fidl_internal::TxPowerScenario::HeadCellOff); "Head Cell Off")]
    #[test_case(fidl_wlanix::WifiChipTxPowerScenario::OnHeadCellOn, Some(fidl_internal::TxPowerScenario::HeadCellOn); "Head Cell On")]
    fn test_scenario_conversion(
        wifi_chip_scenario: fidl_wlanix::WifiChipTxPowerScenario,
        internal_scenario: Option<fidl_internal::TxPowerScenario>,
    ) {
        assert_eq!(wifi_chip_tx_power_scenario_to_internal(wifi_chip_scenario), internal_scenario)
    }

    #[test]
    fn test_legacy_hardware_scenario_conversion_invalid() {
        assert_eq!(
            legacy_hal_tx_power_scenario_to_internal(
                fidl_wlanix::WifiLegacyHalTxPowerScenario::Invalid
            ),
            None
        )
    }

    #[test]
    fn test_legacy_hardware_scenario_conversion_default() {
        assert_eq!(
            legacy_hal_tx_power_scenario_to_internal(
                fidl_wlanix::WifiLegacyHalTxPowerScenario::Default
            ),
            Some(fidl_internal::TxPowerScenario::Default)
        )
    }

    #[test]
    fn test_legacy_hardware_scenario_conversion_voice_call() {
        assert_eq!(
            legacy_hal_tx_power_scenario_to_internal(
                fidl_wlanix::WifiLegacyHalTxPowerScenario::VoiceCallLegacy
            ),
            Some(fidl_internal::TxPowerScenario::VoiceCall)
        )
    }

    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOn; "cell on")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOnUnfolded; "cell on unfolded")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOnUnfoldedCap; "cell on unfolded cap")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOnBt; "cell on BT")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOnBtUnfolded; "cell on BT unfolded")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOnBtUnfoldedCap; "cell on BT unfolded cap")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspot; "hotspot")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotBt; "hotspot BT")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotMmw; "hotspot mmw")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotBtMmw; "hotspot BT mmw")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotUnfolded; "hotspot unfolded")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotBtUnfolded; "hotspot BT unfolded")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotMmwUnfolded; "hotspot mmw unfolded")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyHotspotBtMmwUnfolded; "hotspot BT mmw unfolded")]
    fn test_legacy_hardware_scenario_conversion_on_body_cell_on(
        scenario: fidl_wlanix::WifiLegacyHalTxPowerScenario,
    ) {
        assert_eq!(
            legacy_hal_tx_power_scenario_to_internal(scenario),
            Some(fidl_internal::TxPowerScenario::BodyCellOn)
        )
    }

    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOff; "cell off")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOffUnfolded; "unfolded")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyCellOffUnfoldedCap; "unfolded cap")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyRearCamera; "rear camera")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnBodyVideoRecording; "video recording")]
    fn test_legacy_hardware_scenario_conversion_on_body_cell_off(
        scenario: fidl_wlanix::WifiLegacyHalTxPowerScenario,
    ) {
        assert_eq!(
            legacy_hal_tx_power_scenario_to_internal(scenario),
            Some(fidl_internal::TxPowerScenario::BodyCellOff)
        )
    }

    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadCellOn; "cell on")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadCellOnUnfolded; "unfolded")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadHotspot; "hotspot")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadHotspotMmw; "hotspot mmw")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadHotspotUnfolded; "hotspot unfolded")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadHotspotMmwUnfolded; "hotspot mmw unfolded")]
    fn test_legacy_hardware_scenario_conversion_on_head_cell_on(
        scenario: fidl_wlanix::WifiLegacyHalTxPowerScenario,
    ) {
        assert_eq!(
            legacy_hal_tx_power_scenario_to_internal(scenario),
            Some(fidl_internal::TxPowerScenario::HeadCellOn)
        )
    }

    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadCellOff; "cell off")]
    #[test_case(fidl_wlanix::WifiLegacyHalTxPowerScenario::OnHeadCellOffUnfolded; "unfolded")]
    fn test_legacy_hardware_scenario_conversion_on_head_cell_off(
        scenario: fidl_wlanix::WifiLegacyHalTxPowerScenario,
    ) {
        assert_eq!(
            legacy_hal_tx_power_scenario_to_internal(scenario),
            Some(fidl_internal::TxPowerScenario::HeadCellOff)
        )
    }

    #[fuchsia::test]
    fn test_reset_tx_power_scenario_no_phys() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new().mock_no_phys_available());
        let legacy_hal = test.get_wifi_legacy_hal();

        assert_eq!(
            test.run(&mut exec, legacy_hal.reset_tx_power_scenario()).unwrap(),
            Err(WifiLegacyHalStatus::Internal)
        );
        // Verify that the list PHYs request was the only call to the IfaceManager.
        assert_eq!(*test.iface_manager.calls.lock(), vec![IfaceManagerCall::ListPhys]);
    }

    #[fuchsia::test]
    fn test_reset_tx_power_scenario_list_phys_fails() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new().mock_list_phys_failure());
        let legacy_hal = test.get_wifi_legacy_hal();

        assert_eq!(
            test.run(&mut exec, legacy_hal.reset_tx_power_scenario()).unwrap(),
            Err(WifiLegacyHalStatus::Internal)
        );
        // Verify that the list PHYs request was the only call to the IfaceManager.
        assert_eq!(*test.iface_manager.calls.lock(), vec![IfaceManagerCall::ListPhys]);
    }

    #[fuchsia::test]
    fn test_reset_tx_power_scenario_reset_fails() {
        let mut exec = fasync::TestExecutor::new();
        let mut test =
            WlanixTestHelper::new(TestIfaceManager::new().mock_reset_tx_power_scenario_failure());
        let legacy_hal = test.get_wifi_legacy_hal();

        assert_eq!(
            test.run(&mut exec, legacy_hal.reset_tx_power_scenario()).unwrap(),
            Err(WifiLegacyHalStatus::Internal)
        );
        // Verify the calls made to the IfaceManager.
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![IfaceManagerCall::ListPhys, IfaceManagerCall::ResetTxPowerScenario(1)]
        );
    }

    #[fuchsia::test]
    fn test_reset_tx_power_scenario_reset_succeeds() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let legacy_hal = test.get_wifi_legacy_hal();

        assert_eq!(test.run(&mut exec, legacy_hal.reset_tx_power_scenario()).unwrap(), Ok(()));
        // Verify the calls made to the IfaceManager.
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![IfaceManagerCall::ListPhys, IfaceManagerCall::ResetTxPowerScenario(1)]
        );
    }

    #[fuchsia::test]
    fn test_select_tx_power_scenario_invalid_request() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let legacy_hal = test.get_wifi_legacy_hal();

        let req = fidl_wlanix::WifiLegacyHalSelectTxPowerScenarioRequest {
            scenario: None,
            ..Default::default()
        };
        assert_eq!(
            test.run(&mut exec, legacy_hal.select_tx_power_scenario(req)).unwrap(),
            Err(WifiLegacyHalStatus::InvalidArgument)
        );
        // There should not have been any interaction with the IfaceManager.
        assert!(test.iface_manager.calls.lock().is_empty());
    }

    #[fuchsia::test]
    fn test_select_tx_power_scenario_unsupported_scenario() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let legacy_hal = test.get_wifi_legacy_hal();

        let req = fidl_wlanix::WifiLegacyHalSelectTxPowerScenarioRequest {
            scenario: Some(fidl_wlanix::WifiLegacyHalTxPowerScenario::unknown()),
            ..Default::default()
        };
        assert_eq!(
            test.run(&mut exec, legacy_hal.select_tx_power_scenario(req)).unwrap(),
            Err(WifiLegacyHalStatus::InvalidArgument)
        );
        // There should not have been any interaction with the IfaceManager.
        assert!(test.iface_manager.calls.lock().is_empty());
    }

    #[fuchsia::test]
    fn test_select_tx_power_scenario_no_phys_available() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new().mock_no_phys_available());
        let legacy_hal = test.get_wifi_legacy_hal();

        let req = fidl_wlanix::WifiLegacyHalSelectTxPowerScenarioRequest {
            scenario: Some(fidl_wlanix::WifiLegacyHalTxPowerScenario::Default),
            ..Default::default()
        };
        assert_eq!(
            test.run(&mut exec, legacy_hal.select_tx_power_scenario(req)).unwrap(),
            Err(WifiLegacyHalStatus::Internal)
        );
        // Verify that the list PHYs request was the only call to the IfaceManager.
        assert_eq!(*test.iface_manager.calls.lock(), vec![IfaceManagerCall::ListPhys]);
    }

    #[fuchsia::test]
    fn test_select_tx_power_scenario_list_phys_fails() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new().mock_list_phys_failure());
        let legacy_hal = test.get_wifi_legacy_hal();

        let req = fidl_wlanix::WifiLegacyHalSelectTxPowerScenarioRequest {
            scenario: Some(fidl_wlanix::WifiLegacyHalTxPowerScenario::Default),
            ..Default::default()
        };
        assert_eq!(
            test.run(&mut exec, legacy_hal.select_tx_power_scenario(req)).unwrap(),
            Err(WifiLegacyHalStatus::Internal)
        );
        // Verify that the list PHYs request was the only call to the IfaceManager.
        assert_eq!(*test.iface_manager.calls.lock(), vec![IfaceManagerCall::ListPhys]);
    }

    #[fuchsia::test]
    fn test_select_tx_power_scenario_request_fails() {
        let mut exec = fasync::TestExecutor::new();
        let mut test =
            WlanixTestHelper::new(TestIfaceManager::new().mock_set_tx_power_scenario_failure());
        let legacy_hal = test.get_wifi_legacy_hal();

        let req = fidl_wlanix::WifiLegacyHalSelectTxPowerScenarioRequest {
            scenario: Some(fidl_wlanix::WifiLegacyHalTxPowerScenario::Default),
            ..Default::default()
        };
        assert_eq!(
            test.run(&mut exec, legacy_hal.select_tx_power_scenario(req)).unwrap(),
            Err(WifiLegacyHalStatus::Internal)
        );
        // Verify the calls made to the IfaceManager.
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![
                IfaceManagerCall::ListPhys,
                IfaceManagerCall::SetTxPowerScenario {
                    phy_id: 1,
                    scenario: fidl_internal::TxPowerScenario::Default,
                },
            ]
        );
    }

    #[fuchsia::test]
    fn test_select_tx_power_scenario_request_succeeds() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let legacy_hal = test.get_wifi_legacy_hal();

        let req = fidl_wlanix::WifiLegacyHalSelectTxPowerScenarioRequest {
            scenario: Some(fidl_wlanix::WifiLegacyHalTxPowerScenario::Default),
            ..Default::default()
        };
        assert_eq!(test.run(&mut exec, legacy_hal.select_tx_power_scenario(req)).unwrap(), Ok(()));
        // Verify the calls made to the IfaceManager.
        assert_eq!(
            *test.iface_manager.calls.lock(),
            vec![
                IfaceManagerCall::ListPhys,
                IfaceManagerCall::SetTxPowerScenario {
                    phy_id: 1,
                    scenario: fidl_internal::TxPowerScenario::Default,
                },
            ]
        );
    }

    #[test]
    fn test_report_battery_updates() {
        let mut exec = fasync::TestExecutor::new();

        let (battery_manager_proxy, mut battery_manager_stream) =
            create_proxy_and_stream::<fidl_fuchsia_power_battery::BatteryManagerMarker>();
        let (telemetry_sender, mut telemetry_receiver) = mpsc::channel::<TelemetryEvent>(100);
        let telemetry_sender = TelemetrySender::new(telemetry_sender);
        let wifi_state = Arc::new(Mutex::new(WifiState::default()));
        let iface_manager = Arc::new(TestIfaceManager::new());
        let (scheduled_scan_event_sender, _) = mpsc::unbounded();
        let power_manager = Arc::new(TestPowerManager::new());
        let scheduled_scan_controller = Arc::new(ScheduledScanController::new(
            telemetry_sender.clone(),
            scheduled_scan_event_sender,
            power_manager,
        ));
        // Instantiate a mapped test client interface to catch StopSchedScan calls from the loop
        let _ = exec.run_singlethreaded(iface_manager.create_client_iface(0));

        let test_fut = report_battery_updates_helper(
            battery_manager_proxy,
            Arc::clone(&wifi_state),
            telemetry_sender,
            scheduled_scan_controller,
        );
        let mut test_fut = pin!(test_fut);
        assert_matches!(exec.run_until_stalled(&mut test_fut), Poll::Pending);

        // Verify that `BatteryManagerProxy::watch` is called
        let mut next_fut = battery_manager_stream.next();
        let battery_watcher_proxy = assert_matches!(
            exec.run_until_stalled(&mut next_fut),
            Poll::Ready(Some(Ok(fidl_fuchsia_power_battery::BatteryManagerRequest::Watch { watcher, .. }))) => watcher.into_proxy());

        // Verify that `BatteryManagerProxy::get_battery_info` is called
        let mut next_fut: futures::stream::Next<
            '_,
            fidl_fuchsia_power_battery::BatteryManagerRequestStream,
        > = battery_manager_stream.next();
        let responder = assert_matches!(
            exec.run_until_stalled(&mut next_fut),
            Poll::Ready(Some(Ok(fidl_fuchsia_power_battery::BatteryManagerRequest::GetBatteryInfo { responder, .. }))) => responder);

        // Respond with a charge status to proceed with the test
        assert_matches!(
            responder.send(&fidl_fuchsia_power_battery::BatteryInfo {
                charge_status: Some(fidl_fuchsia_power_battery::ChargeStatus::Charging),
                ..Default::default()
            }),
            Ok(())
        );
        assert_matches!(exec.run_until_stalled(&mut test_fut), Poll::Pending);

        // Verify such charge status is logged to telemetry
        assert_matches!(
            telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::BatteryChargeStatus(
                fidl_fuchsia_power_battery::ChargeStatus::Charging
            ))
        );

        // Send battery info through watcher
        let battery_info = fidl_fuchsia_power_battery::BatteryInfo {
            charge_status: Some(fidl_fuchsia_power_battery::ChargeStatus::Discharging),
            ..Default::default()
        };
        let mut on_change_battery_fut =
            battery_watcher_proxy.on_change_battery_info(&battery_info, None);
        assert_matches!(exec.run_until_stalled(&mut on_change_battery_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut test_fut), Poll::Pending);

        // Verify such charge status is logged to telemetry
        assert_matches!(
            telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::BatteryChargeStatus(
                fidl_fuchsia_power_battery::ChargeStatus::Discharging
            ))
        );

        let client_calls = iface_manager.get_iface_call_history();

        // Transition back to charging and verify that stop_sched_scan is NOT called again
        let battery_info = fidl_fuchsia_power_battery::BatteryInfo {
            charge_status: Some(fidl_fuchsia_power_battery::ChargeStatus::Charging),
            ..Default::default()
        };
        let mut on_change_battery_fut =
            battery_watcher_proxy.on_change_battery_info(&battery_info, None);
        assert_matches!(exec.run_until_stalled(&mut on_change_battery_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut test_fut), Poll::Pending);

        let client_calls_len_after_recharge = client_calls.lock().len();

        let battery_info = fidl_fuchsia_power_battery::BatteryInfo {
            charge_status: Some(fidl_fuchsia_power_battery::ChargeStatus::Full),
            charge_source: Some(fidl_fuchsia_power_battery::ChargeSource::AcAdapter),
            ..Default::default()
        };
        let mut on_change_battery_fut =
            battery_watcher_proxy.on_change_battery_info(&battery_info, None);
        assert_matches!(exec.run_until_stalled(&mut on_change_battery_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut test_fut), Poll::Pending);

        // Ensure length of client calls has not increased (StopSchedScan was NOT called)
        assert_eq!(client_calls.lock().len(), client_calls_len_after_recharge);
    }

    #[fuchsia::test]
    fn test_serve_phy_events_on_critical_error() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new());
        let wifi = test.get_wifi();
        let mut callback_stream = test.register_wifi_event_callback(&wifi);
        test.run_daemon_until_stalled(&mut exec);

        // Simulate an OnCriticalError event.
        test.phy_events
            .send_on_critical_error(1, fidl_internal::CriticalErrorReason::FwCrash)
            .expect("Failed to send event");

        // We should see a callback.
        let callback = assert_matches!(
            test.run(&mut exec, callback_stream.next()),
            Some(Ok(callback)) => callback
        );
        assert_matches!(
            callback,
            fidl_wlanix::WifiEventCallbackRequest::OnSubsystemRestart { payload, .. } => {
                assert_eq!(payload.status, Some(zx::sys::ZX_ERR_INTERNAL));
            }
        );
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_set_mac_address() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        let mac: [u8; 6] = [1, 2, 3, 4, 5, 6];
        assert_eq!(test.run(&mut exec, sta_iface.set_mac_address(&mac)).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(&iface_calls.lock()[0], ClientIfaceCall::SetMacAddress(addr) if *addr == mac);
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_get_factory_mac_address() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        assert_eq!(
            test.run(&mut exec, sta_iface.get_factory_mac_address()).unwrap(),
            Ok(FAKE_FACTORY_ADDR)
        );

        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(&iface_calls.lock()[0], ClientIfaceCall::Query);
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_get_factory_mac_address_error() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);
        *test.iface_manager.client_iface.lock().as_ref().unwrap().fail_query.lock() = true;

        assert_eq!(
            test.run(&mut exec, sta_iface.get_factory_mac_address()).unwrap(),
            Err(zx::sys::ZX_ERR_INTERNAL)
        );
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_get_apf_packet_filter_support() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        let response =
            test.run(&mut exec, sta_iface.get_apf_packet_filter_support()).unwrap().unwrap();
        assert_eq!(response.version, Some(1));
        assert_eq!(response.max_filter_length, Some(1));
        assert_matches!(
            test.iface_manager.calls.lock().last(),
            Some(IfaceManagerCall::QueryIfaceCapabilities(_))
        );
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_install_apf_packet_filter() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        let expected_filter = vec![1, 2, 3, 4];
        let req = fidl_wlanix::WifiStaIfaceInstallApfPacketFilterRequest {
            program: Some(expected_filter.clone()),
            ..Default::default()
        };
        assert_eq!(test.run(&mut exec, sta_iface.install_apf_packet_filter(&req)).unwrap(), Ok(()));

        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(
            &iface_calls.lock()[0],
            ClientIfaceCall::InstallApfPacketFilter(filter) if *filter == expected_filter
        );
    }

    #[fuchsia::test]
    fn test_wifi_sta_iface_read_apf_packet_filter_data() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let wifi = test.get_wifi();
        let chip = test.get_wifi_chip(&mut exec, &wifi, CHIP_ID);
        let sta_iface = test.get_wifi_sta_iface(&mut exec, &chip, IFACE_NAME);

        let response = test.run(&mut exec, sta_iface.read_apf_packet_filter_data()).unwrap();
        assert_eq!(response.unwrap().memory, Some(vec![2, 2, 2, 2]));

        let iface_calls = test.iface_manager.get_iface_call_history();
        assert_matches!(&iface_calls.lock()[0], ClientIfaceCall::ReadApfPacketFilterData);
    }

    #[fuchsia::test]
    fn test_wifi_stop_failure_logs_telemetry() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(
            TestIfaceManager::new_with_client().mock_destroy_client_iface_failure(),
        );
        let wifi = test.get_wifi();

        assert_eq!(test.run(&mut exec, wifi.stop()).unwrap(), Ok(()));
        assert_matches!(
            test.telemetry_receiver.try_recv(),
            Ok(TelemetryEvent::IfaceDestructionFailure)
        );
    }

    #[fuchsia::test]
    fn test_multiple_multicast_clients() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let nl80211 = test.get_nl80211();
        let mut stream1 = test.get_nl80211_multicast(&nl80211, "scan");
        let mut stream2 = test.get_nl80211_multicast(&nl80211, "scan");
        test.run_daemon_until_stalled(&mut exec);
        assert_eq!(test.wifi_state.lock().scan_multicast_proxies.len(), 2);

        // Send a multicast message and verify both clients receive it.
        test.wifi_state.lock().scan_multicast_proxies.send_new_scan_results(0, None);
        assert_matches!(
            test.run(&mut exec, stream1.next()),
            Some(Ok(fidl_wlanix::Nl80211MulticastRequest::Message { .. }))
        );
        assert_matches!(
            test.run(&mut exec, stream2.next()),
            Some(Ok(fidl_wlanix::Nl80211MulticastRequest::Message { .. }))
        );

        // Drop Client 1; sending another message prunes Client 1 and delivers to Client 2.
        drop(stream1);
        test.run_daemon_until_stalled(&mut exec);
        test.wifi_state.lock().scan_multicast_proxies.send_new_scan_results(0, None);
        assert_eq!(test.wifi_state.lock().scan_multicast_proxies.len(), 1);
        assert_matches!(
            test.run(&mut exec, stream2.next()),
            Some(Ok(fidl_wlanix::Nl80211MulticastRequest::Message { .. }))
        );
    }

    #[fuchsia::test]
    fn test_serve_lifecycle_stop_destroys_ifaces_and_stops_wifi() {
        let mut exec = fasync::TestExecutor::new();
        let iface_manager = Arc::new(TestIfaceManager::new_with_client());
        let (sta_cb_proxy, _sta_cb_stream) =
            create_proxy_and_stream::<fidl_wlanix::WifiStaIfaceEventCallbackMarker>();
        let wifi_state = Arc::new(Mutex::new(WifiState {
            started: true,
            rssi_monitor_cmd_id: Some(42),
            sta_iface_callback: Some(sta_cb_proxy),
            power_dependency_leases: HashMap::from([(
                1,
                (zx::Event::create(), zx::EventPair::create().0),
            )]),
            ..Default::default()
        }));

        let (main_tx, main_rx) = futures::channel::oneshot::channel::<Result<(), Error>>();
        let main_fut =
            async move { main_rx.await.unwrap_or_else(|_| Err(format_err!("canceled"))) };

        let (lifecycle_proxy, lifecycle_stream) =
            create_proxy_and_stream::<flifecycle::LifecycleMarker>();
        let mut lifecycle_fut = pin!(serve_lifecycle(
            lifecycle_stream,
            Arc::clone(&wifi_state),
            Arc::clone(&iface_manager),
            main_fut,
        ));
        assert_matches!(exec.run_until_stalled(&mut lifecycle_fut), Poll::Pending);
        assert!(!main_tx.is_canceled());

        lifecycle_proxy.stop().expect("failed to send stop request");
        assert_matches!(exec.run_until_stalled(&mut lifecycle_fut), Poll::Ready(Ok(())));

        assert!(main_tx.is_canceled());
        assert_eq!(
            *iface_manager.calls.lock(),
            vec![
                ifaces::test_utils::IfaceManagerCall::ListIfaces,
                ifaces::test_utils::IfaceManagerCall::DestroyIface(1),
            ]
        );
        let state = wifi_state.lock();
        assert!(!state.started);
        assert!(state.rssi_monitor_cmd_id.is_none());
        assert!(state.sta_iface_callback.is_none());
        assert!(state.power_dependency_leases.is_empty());
        assert!(lifecycle_proxy.is_closed());
    }

    #[fuchsia::test]
    fn test_serve_lifecycle_stop_when_destroy_iface_fails() {
        let mut exec = fasync::TestExecutor::new();
        let iface_manager =
            Arc::new(TestIfaceManager::new_with_client().mock_destroy_client_iface_failure());
        let wifi_state = Arc::new(Mutex::new(WifiState {
            started: true,
            power_dependency_leases: HashMap::from([(
                1,
                (zx::Event::create(), zx::EventPair::create().0),
            )]),
            ..Default::default()
        }));

        let (lifecycle_proxy, lifecycle_stream) =
            create_proxy_and_stream::<flifecycle::LifecycleMarker>();
        let mut lifecycle_fut = pin!(serve_lifecycle(
            lifecycle_stream,
            Arc::clone(&wifi_state),
            Arc::clone(&iface_manager),
            future::pending(),
        ));

        lifecycle_proxy.stop().expect("failed to send stop request");
        assert_matches!(exec.run_until_stalled(&mut lifecycle_fut), Poll::Ready(Ok(())));

        assert_eq!(
            *iface_manager.calls.lock(),
            vec![
                ifaces::test_utils::IfaceManagerCall::ListIfaces,
                ifaces::test_utils::IfaceManagerCall::DestroyIface(1),
            ]
        );
        let state = wifi_state.lock();
        assert!(!state.started);
        assert!(state.power_dependency_leases.is_empty());
        assert!(lifecycle_proxy.is_closed());
    }

    #[fuchsia::test]
    fn test_serve_lifecycle_propagates_main_fut_error() {
        let mut exec = fasync::TestExecutor::new();
        let iface_manager = Arc::new(TestIfaceManager::new_with_client());
        let wifi_state = Arc::new(Mutex::new(WifiState::default()));

        let (_lifecycle_proxy, lifecycle_stream) =
            create_proxy_and_stream::<flifecycle::LifecycleMarker>();
        let mut lifecycle_fut = pin!(serve_lifecycle(
            lifecycle_stream,
            wifi_state,
            Arc::clone(&iface_manager),
            future::ready(Err(format_err!("main_fut failed"))),
        ));

        assert_matches!(exec.run_until_stalled(&mut lifecycle_fut), Poll::Ready(Err(_)));
        assert!(iface_manager.calls.lock().is_empty());
    }

    #[fuchsia::test]
    fn test_serve_lifecycle_waits_indefinitely_when_stream_closes_without_stop() {
        let mut exec = fasync::TestExecutor::new();
        let iface_manager = Arc::new(TestIfaceManager::new_with_client());
        let wifi_state = Arc::new(Mutex::new(WifiState { started: true, ..Default::default() }));

        let (main_tx, main_rx) = futures::channel::oneshot::channel::<Result<(), Error>>();
        let main_fut =
            async move { main_rx.await.unwrap_or_else(|_| Err(format_err!("canceled"))) };
        let (lifecycle_proxy, lifecycle_stream) =
            create_proxy_and_stream::<flifecycle::LifecycleMarker>();
        drop(lifecycle_proxy);

        let mut lifecycle_fut = pin!(serve_lifecycle(
            lifecycle_stream,
            Arc::clone(&wifi_state),
            Arc::clone(&iface_manager),
            main_fut,
        ));
        assert_matches!(exec.run_until_stalled(&mut lifecycle_fut), Poll::Pending);
        assert!(iface_manager.calls.lock().is_empty());
        assert!(wifi_state.lock().started);

        main_tx.send(Err(format_err!("main_fut error"))).expect("failed to send main_fut result");
        assert_matches!(exec.run_until_stalled(&mut lifecycle_fut), Poll::Ready(Err(_)));
    }

    #[fuchsia::test]
    fn test_select_returns_before_connect_finishes() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let (_sta_iface, network, mut cb_stream, _mcast_stream) =
            establish_open_connection(&mut test, &mut exec);

        // Setup the connect mock to block until we send a signal
        let (mut tx, rx) = futures::channel::mpsc::channel(1);
        *test.iface_manager.get_client_iface().connect_yielding_rx.lock() = Some(rx);

        // Issue a select request and assert it is pending before the daemon processes it
        let mut network_select_fut = network.select();
        assert_matches!(exec.run_until_stalled(&mut network_select_fut), Poll::Pending);

        // Settle the daemon so Select replies Ok(()) while connect_to_network blocks on rx
        test.run_daemon_until_stalled(&mut exec);
        // Assert that the FIDL call returned before connect finished!
        assert_matches!(exec.run_until_stalled(&mut network_select_fut), Poll::Ready(Ok(Ok(()))));

        // Verify that Associating is emitted once connect starts, while Completed is not sent yet
        let mut next_callback_fut = cb_stream.next();
        let on_state_changed = assert_matches!(
            exec.run_until_stalled(&mut next_callback_fut),
            Poll::Ready(Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. }))) => payload
        );
        assert_eq!(
            on_state_changed.new_state,
            Some(fidl_wlanix::StaIfaceCallbackState::Associating)
        );
        let mut next_callback_fut = cb_stream.next();
        assert_matches!(exec.run_until_stalled(&mut next_callback_fut), Poll::Pending);

        // Unblock connect_to_network and settle the daemon so the callback is emitted
        tx.try_send(()).unwrap();
        test.run_daemon_until_stalled(&mut exec);

        // Verify the callback arrived!
        let on_state_changed = assert_matches!(
            exec.run_until_stalled(&mut next_callback_fut),
            Poll::Ready(Some(Ok(fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. }))) => payload
        );
        assert_eq!(on_state_changed.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Completed));
    }

    #[fuchsia::test]
    fn test_serve_suspend_blocker_sends_suspend_imminent() {
        let mut exec = fasync::TestExecutor::new();
        let wifi_state = Arc::new(Mutex::new(WifiState {
            power_dependency_leases: HashMap::from([(
                1,
                (zx::Event::create(), zx::EventPair::create().0),
            )]),
            ..Default::default()
        }));
        let power_manager = Arc::new(TestPowerManager::new());
        let (telemetry_tx, mut telemetry_rx) = mpsc::channel(10);
        let telemetry_sender = TelemetrySender::new(telemetry_tx);
        let (blocker_proxy, blocker_stream) =
            create_proxy_and_stream::<fsystem::SuspendBlockerMarker>();

        let mut serve_fut = pin!(serve_suspend_blocker(
            Arc::clone(&wifi_state),
            Arc::clone(&power_manager),
            telemetry_sender,
            blocker_stream,
        ));
        assert_matches!(exec.run_until_stalled(&mut serve_fut), Poll::Pending);

        let mut before_suspend_fut = blocker_proxy.before_suspend();
        assert_matches!(exec.run_until_stalled(&mut before_suspend_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut serve_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut before_suspend_fut), Poll::Ready(Ok(())));
        assert_matches!(telemetry_rx.try_recv(), Ok(TelemetryEvent::SuspendImminent));

        let mut after_resume_fut = blocker_proxy.after_resume();
        assert_matches!(exec.run_until_stalled(&mut after_resume_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut serve_fut), Poll::Pending);
        assert_matches!(exec.run_until_stalled(&mut after_resume_fut), Poll::Ready(Ok(())));
        assert_matches!(telemetry_rx.try_recv(), Err(_));
    }

    #[fuchsia::test]
    fn test_select_connect_failure_forwards_wake_lease() {
        let mut exec = fasync::TestExecutor::new();
        let mut test = WlanixTestHelper::new(TestIfaceManager::new_with_client());
        let supplicant = test.get_supplicant();
        let nl80211 = test.get_nl80211();
        let mut mcast_stream = test.get_nl80211_multicast(&nl80211, "mlme");
        let sta_iface = test.get_supplicant_sta_iface(&supplicant, FAKE_IFACE_NAME);
        let mut cb_stream = test.register_supplicant_sta_iface_callback(&sta_iface);
        let network = test.add_supplicant_sta_network(&sta_iface);
        test.run_daemon_until_stalled(&mut exec);

        *test.iface_manager.get_client_iface().connect_success.lock() = false;
        let (sme_wake_lease, sme_wake_lease_peer) = zx::EventPair::create();
        *test.iface_manager.get_client_iface().connect_wake_lease.lock() =
            Some(WakeLease::from_token(sme_wake_lease));

        network
            .set_ssid(&fidl_wlanix::SupplicantStaNetworkSetSsidRequest {
                ssid: Some(vec![b'f', b'o', b'o']),
                ..Default::default()
            })
            .expect("set_ssid failed");
        assert_eq!(test.run(&mut exec, network.select()).unwrap(), Ok(()));

        assert_eq!(
            sme_wake_lease_peer
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST),
            zx::WaitResult::Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );
        assert!(!test.power_manager.is_lease_dropped(SELECT_CONNECT_WAKE_LEASE));

        let associating = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(
                fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnStateChanged { payload, .. }
            )) => payload
        );
        assert_eq!(associating.new_state, Some(fidl_wlanix::StaIfaceCallbackState::Associating));
        assert!(associating.wake_lease.is_some());
        drop(associating);
        assert!(!test.power_manager.is_lease_dropped(SELECT_CONNECT_WAKE_LEASE));

        let reject = assert_matches!(
            test.run(&mut exec, cb_stream.next()),
            Some(Ok(
                fidl_wlanix::SupplicantStaIfaceCallbackRequest::OnAssociationRejected {
                    payload,
                    ..
                }
            )) => payload
        );
        assert!(reject.wake_lease.is_some());
        drop(reject);

        // Still held by the unread Nl80211Multicast notification.
        assert!(!test.power_manager.is_lease_dropped(SELECT_CONNECT_WAKE_LEASE));

        let mcast_msg = test.run(&mut exec, next_mcast_message(&mut mcast_stream));
        assert_eq!(mcast_msg.payload.cmd, Nl80211Cmd::Connect);

        assert!(test.power_manager.is_lease_dropped(SELECT_CONNECT_WAKE_LEASE));
    }
}
