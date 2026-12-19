// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Turn on additional lints that could lead to unexpected crashes in production code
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

mod convert;
pub mod device;
mod logger;
mod mlme_main_loop;
mod wlan_fullmac_impl_ifc_request_handler;

use crate::convert::fullmac_to_mlme;
use crate::device::DeviceOps;
use crate::mlme_main_loop::create_mlme_main_loop;
use anyhow::bail;
use fidl_fuchsia_wlan_common as fidl_common;
use fidl_fuchsia_wlan_internal as fidl_internal;
use fidl_fuchsia_wlan_mlme as fidl_mlme;
use fidl_fuchsia_wlan_sme as fidl_sme;
use fuchsia_async as fasync;
use fuchsia_inspect::Inspector;
use futures::StreamExt;
use futures::channel::{mpsc, oneshot};
use futures::future::BoxFuture;
use log::{error, info, warn};
use std::sync::Arc;
use wlan_common::sink::UnboundedSink;
use wlan_ffi_transport::completers::Completer;
use wlan_power_manager::SyncPowerManager;
use wlan_sme::serve::create_sme;

#[derive(thiserror::Error, Debug)]
pub enum FullmacMlmeError {
    #[error("device.start failed: {0}")]
    DeviceStartFailed(zx::Status),
    #[error("Failed to get usme bootstrap stream: {0}")]
    FailedToGetUsmeBootstrapStream(fidl::Error),
    #[error("USME bootstrap stream failed: {0}")]
    UsmeBootstrapStreamFailed(fidl::Error),
    #[error("USME bootstrap stream terminated")]
    UsmeBootstrapStreamTerminated,
    #[error("Failed to duplicate inspect VMO")]
    FailedToDuplicateInspectVmo,
    #[error("Failed to respond to usme bootstrap request: {0}")]
    FailedToRespondToUsmeBootstrapRequest(fidl::Error),
    #[error("Failed to get generic SME stream: {0}")]
    FailedToGetGenericSmeStream(fidl::Error),
    #[error("Invalid MAC implementation type: {0:?}")]
    InvalidMacImplementationType(fidl_common::MacImplementationType),
    #[error("Invalid data plane type: {0:?}")]
    InvalidDataPlaneType(fidl_common::DataPlaneType),
    #[error("Failed to query vendor driver: {0:?}")]
    FailedToQueryVendorDriver(anyhow::Error),
    #[error("Failed to convert query from vendor driver: {0:?}")]
    FailedToConvertVendorDriverQuery(anyhow::Error),
    #[error("Failed to create sme: {0}")]
    FailedToCreateSme(anyhow::Error),
    #[error("Failed to create WlanFullmacImplIfcRequestStream: {0}")]
    FailedToCreateIfcRequestStream(fidl::Error),
}

#[derive(Debug)]
struct FullmacDriverEventSink(pub UnboundedSink<FullmacDriverEvent>);

#[derive(Debug)]
enum FullmacDriverEvent {
    Stop,
    OnScanResult { result: fidl_mlme::ScanResult },
    OnScanEnd { end: fidl_mlme::ScanEnd },
    OnScheduledScanMatchesAvailable { txn_id: u64, wake_lease: Option<zx::EventPair> },
    OnScheduledScanStoppedByFirmware { txn_id: u64 },
    ConnectConf { resp: fidl_mlme::ConnectConfirm },
    RoamConf { conf: fidl_mlme::RoamConfirm },
    RoamStartInd { ind: fidl_mlme::RoamStartIndication, wake_lease: Option<zx::EventPair> },
    RoamResultInd { ind: fidl_mlme::RoamResultIndication, wake_lease: Option<zx::EventPair> },
    AuthInd { ind: fidl_mlme::AuthenticateIndication },
    DeauthConf { resp: fidl_mlme::DeauthenticateConfirm },
    DeauthInd { ind: fidl_mlme::DeauthenticateIndication, wake_lease: Option<zx::EventPair> },
    AssocInd { ind: fidl_mlme::AssociateIndication },
    DisassocConf { resp: fidl_mlme::DisassociateConfirm },
    DisassocInd { ind: fidl_mlme::DisassociateIndication, wake_lease: Option<zx::EventPair> },
    StartConf { resp: fidl_mlme::StartConfirm },
    StopConf { resp: fidl_mlme::StopConfirm },
    EapolConf { resp: fidl_mlme::EapolConfirm },
    OnChannelSwitch { resp: fidl_internal::ChannelSwitchInfo },
    OnMichaelMicFailure { ind: fidl_mlme::MichaelMicFailureIndication },
    SignalReport { ind: fidl_internal::SignalReportIndication },
    OnRssiThresholdBreached { cur_rssi_dbm: i8, wake_lease: Option<zx::EventPair> },
    EapolInd { ind: fidl_mlme::EapolIndication, wake_lease: Option<zx::EventPair> },
    OnPmkAvailable { info: fidl_mlme::PmkInfo },
    SaeHandshakeInd { ind: fidl_mlme::SaeHandshakeIndication },
    SaeFrameRx { frame: fidl_mlme::SaeFrame },
    OnWmmStatusResp { status: i32, resp: fidl_internal::WmmStatusResponse },
}

enum DriverState {
    Running,
    Stopping,
}

pub struct FullmacMlmeHandle {
    driver_event_sender: mpsc::UnboundedSender<FullmacDriverEvent>,
    mlme_loop_join_handle: Option<std::thread::JoinHandle<()>>,
    stop_requested: bool,
}

impl FullmacMlmeHandle {
    pub fn request_stop(&mut self) {
        info!("Requesting MLME stop...");
        if let Err(e) = self.driver_event_sender.unbounded_send(FullmacDriverEvent::Stop) {
            error!("Cannot signal MLME event loop thread: {}", e);
        } else {
            // Only set this to true if sending the Stop event succeeded. Most likely, this means
            // that the receiver was dropped and the MLME thread has already exited. But just in
            // case sending can result in a different error, this will let us retry sending the
            // Stop event in |Self::delete|. If it fails again, then we only emit another error
            // log.
            self.stop_requested = true;
        }
    }

    pub fn delete(mut self) {
        if !self.stop_requested {
            warn!("Called delete on FullmacMlmeHandle before calling stop.");
            self.request_stop()
        }

        match self.mlme_loop_join_handle.take() {
            Some(join_handle) => {
                if let Err(e) = join_handle.join() {
                    error!("MLME event loop thread panicked: {:?}", e);
                }
            }
            None => warn!("Called stop on already stopped MLME"),
        }
        info!("MLME main loop thread has shutdown.");
    }
}

const INSPECT_VMO_SIZE_BYTES: usize = 1000 * 1024;

/// Starts and serves the FullMAC MLME on a separate thread.
///
/// This will block until the FullMAC MLME has been initialized. MLME is considered "initialized"
/// after it bootstraps USME, queries the vendor driver for supported hardware features, and
/// creates the SME and MLME main loop futures. See the `start` function in this file for details.
///
/// Returns a handle to MLME on success, and an error if MLME failed to initialize.
pub async fn start_and_serve_on_separate_thread<F, D: DeviceOps + Send + 'static>(
    device: D,
    shutdown_completer: Completer<F>,
    power_manager: Arc<dyn SyncPowerManager>,
) -> anyhow::Result<FullmacMlmeHandle>
where
    F: FnOnce(zx::sys::zx_status_t) + 'static,
{
    logger::init();

    let (driver_event_sender, driver_event_stream) = mpsc::unbounded();
    let driver_event_sender_clone = driver_event_sender.clone();
    let inspector =
        Inspector::new(fuchsia_inspect::InspectorConfig::default().size(INSPECT_VMO_SIZE_BYTES));

    let (startup_sender, startup_receiver) = oneshot::channel();
    let mlme_loop_join_handle = std::thread::spawn(move || {
        // NOTE: Until MLME can be made async, MLME needs two threads to be able to
        // send requests to the vendor driver and receive requests from the vendor driver
        // simultaneously.
        let mut executor = fasync::SendExecutorBuilder::new().num_threads(2).build();

        info!("Starting WLAN MLME main loop");
        let future = start_and_serve(
            device,
            driver_event_sender_clone,
            driver_event_stream,
            inspector,
            startup_sender,
            power_manager,
        );
        let result = executor.run(future);
        shutdown_completer.reply(result);
    });

    match startup_receiver.await {
        Ok(Ok(())) => (),
        Ok(Err(err)) => bail!(
            "MLME failed to start with error {}. MLME main loop returned {:?}.",
            err,
            mlme_loop_join_handle.join()
        ),
        Err(oneshot::Canceled) => bail!(
            "MLME thread dropped startup_sender. MLME main loop returned {:?}",
            mlme_loop_join_handle.join()
        ),
    };

    Ok(FullmacMlmeHandle {
        driver_event_sender,
        mlme_loop_join_handle: Some(mlme_loop_join_handle),
        stop_requested: false,
    })
}

/// Contains the initialized MLME main loop and SME futures.
///
/// Both futures do not hold references, so they should satisfy the 'static lifetime.
struct StartedDriver {
    mlme_main_loop_fut: BoxFuture<'static, anyhow::Result<()>>,
    sme_fut: BoxFuture<'static, anyhow::Result<()>>,
}

/// This initializes the MLME and SME, then on successful initialization runs the MLME main loop
/// future and SME futures concurrently until completion.
///
/// Notifies when startup is complete through |startup_sender|.
///
/// If initialization fails, then this exits immediately.
///
/// # Panics
///
/// This panics if sending over |startup_sender| returns an error. This probably means the
/// thread that owns |startup_sender| already exited to an error/panic.
async fn start_and_serve<D: DeviceOps + Send + 'static>(
    device: D,
    driver_event_sender: mpsc::UnboundedSender<FullmacDriverEvent>,
    driver_event_stream: mpsc::UnboundedReceiver<FullmacDriverEvent>,
    inspector: Inspector,
    startup_sender: oneshot::Sender<Result<(), FullmacMlmeError>>,
    power_manager: Arc<dyn SyncPowerManager>,
) -> Result<(), zx::Status> {
    let StartedDriver { mlme_main_loop_fut, sme_fut } =
        match start(device, driver_event_stream, driver_event_sender, inspector, power_manager)
            .await
        {
            Ok(initialized_mlme) => {
                if let Err(e) = startup_sender.send(Ok(())) {
                    error!("Failed to send startup response: {:?}", e);
                    return Err(zx::Status::INTERNAL);
                }
                initialized_mlme
            }
            Err(e) => {
                if let Err(e) = startup_sender.send(Err(e)) {
                    error!("Failed to send startup response: {:?}", e);
                }
                return Err(zx::Status::INTERNAL);
            }
        };

    match futures::try_join!(mlme_main_loop_fut, sme_fut) {
        Ok(_) => {
            info!("MLME and/or SME event loop exited gracefully");
            Ok(())
        }
        Err(e) => {
            error!("MLME and/or SME event loop exited with error: {:?}", e);
            Err(zx::Status::INTERNAL)
        }
    }
}

/// Starts the MLME and SME.
///
/// This:
/// - Handles the channel exchange over WlanFullmacImpl::Start().
/// - Retrieves the generic SME channel over the USME bootstrap channel.
/// - Creates the SME future.
/// - Creates the MLME main loop future.
///
/// On success, returns a `StartedDriver` that contains the MLME main loop and SME futures.
async fn start<D: DeviceOps + Send + 'static>(
    mut device: D,
    driver_event_stream: mpsc::UnboundedReceiver<FullmacDriverEvent>,
    driver_event_sender: mpsc::UnboundedSender<FullmacDriverEvent>,
    inspector: Inspector,
    power_manager: Arc<dyn SyncPowerManager>,
) -> Result<StartedDriver, FullmacMlmeError> {
    let (fullmac_ifc_client_end, fullmac_ifc_request_stream) =
        fidl::endpoints::create_request_stream();

    let usme_bootstrap_protocol_channel =
        device.init(fullmac_ifc_client_end).map_err(FullmacMlmeError::DeviceStartFailed)?;

    let server = fidl::endpoints::ServerEnd::<fidl_sme::UsmeBootstrapMarker>::new(
        usme_bootstrap_protocol_channel,
    );

    let mut usme_bootstrap_stream = server.into_stream();

    let fidl_sme::UsmeBootstrapRequest::Start {
        generic_sme_server,
        legacy_privacy_support,
        network_identifier_redaction,
        responder,
        ..
    } = usme_bootstrap_stream
        .next()
        .await
        .ok_or(FullmacMlmeError::UsmeBootstrapStreamTerminated)?
        .map_err(FullmacMlmeError::UsmeBootstrapStreamFailed)?;

    // Install the redactor before the SME can format any network identifiers.
    wlan_sme::install_network_identifier_redaction(network_identifier_redaction.as_deref());

    let inspect_vmo =
        inspector.duplicate_vmo().ok_or(FullmacMlmeError::FailedToDuplicateInspectVmo)?;

    responder.send(inspect_vmo).map_err(FullmacMlmeError::FailedToRespondToUsmeBootstrapRequest)?;

    let generic_sme_stream = generic_sme_server.into_stream();

    // Create SME
    let cfg = wlan_sme::Config {
        wep_supported: legacy_privacy_support.wep_supported,
        wpa1_supported: legacy_privacy_support.wpa1_supported,
    };

    let (mlme_event_sender, mlme_event_receiver) = mpsc::unbounded();
    let mlme_event_sink = UnboundedSink::new(mlme_event_sender);

    let device_info =
        device.query_device_info().map_err(FullmacMlmeError::FailedToQueryVendorDriver)?;
    let device_info = fullmac_to_mlme::convert_device_info(device_info)
        .map_err(FullmacMlmeError::FailedToConvertVendorDriverQuery)?;

    let security_support =
        device.query_security_support().map_err(FullmacMlmeError::FailedToQueryVendorDriver)?;

    let spectrum_management_support = device
        .query_spectrum_management_support()
        .map_err(FullmacMlmeError::FailedToQueryVendorDriver)?;

    let (mlme_request_stream, sme_fut) = create_sme(
        cfg.into(),
        mlme_event_receiver,
        &device_info,
        security_support,
        spectrum_management_support,
        inspector,
        generic_sme_stream,
        Arc::clone(&power_manager),
    )
    .map_err(FullmacMlmeError::FailedToCreateSme)?;

    let driver_event_sink = FullmacDriverEventSink(UnboundedSink::new(driver_event_sender));
    let mlme_main_loop_fut = create_mlme_main_loop(
        device,
        mlme_request_stream,
        mlme_event_sink,
        driver_event_stream,
        driver_event_sink,
        fullmac_ifc_request_stream,
        power_manager,
    );

    Ok(StartedDriver { mlme_main_loop_fut, sme_fut })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::test_utils::{DriverCall, FakeFullmacDevice, FakeFullmacDeviceMocks};
    use assert_matches::assert_matches;
    use fidl_fuchsia_wlan_fullmac as fidl_fullmac;
    use fidl_fuchsia_wlan_ieee80211 as fidl_ieee80211;
    use fuchsia_async as fasync;
    use fuchsia_sync::Mutex;
    use futures::Future;
    use futures::task::Poll;
    use std::pin::Pin;
    use std::sync::Arc;
    use wlan_common::fake_fidl_bss_description;
    use wlan_common::test_utils::fake_stas::FakeProtectionCfg;
    use wlan_power_manager_testing::{
        FakeSyncPowerManager, assert_lease_alive, assert_sole_lease_handle,
    };

    #[test]
    fn test_happy_path() {
        let (mut h, mut test_fut) = TestHelper::set_up();
        assert_matches!(h.exec.run_until_stalled(&mut test_fut), Poll::Pending);

        let startup_result =
            assert_matches!(h.startup_receiver.try_recv(), Ok(Some(result)) => result);
        assert_matches!(startup_result, Ok(()));

        let (client_sme_proxy, client_sme_server) =
            fidl::endpoints::create_proxy::<fidl_sme::ClientSmeMarker>();

        let mut client_sme_response_fut =
            h.generic_sme_proxy.as_ref().unwrap().get_client_sme(client_sme_server);
        assert_matches!(h.exec.run_until_stalled(&mut client_sme_response_fut), Poll::Pending);
        assert_matches!(h.exec.run_until_stalled(&mut test_fut), Poll::Pending);
        assert_matches!(
            h.exec.run_until_stalled(&mut client_sme_response_fut),
            Poll::Ready(Ok(Ok(())))
        );

        let mut status_fut = client_sme_proxy.status();
        assert_matches!(h.exec.run_until_stalled(&mut status_fut), Poll::Pending);
        assert_matches!(h.exec.run_until_stalled(&mut test_fut), Poll::Pending);
        let status_result = assert_matches!(h.exec.run_until_stalled(&mut status_fut), Poll::Ready(result) => result);
        assert_matches!(status_result, Ok(fidl_sme::ClientStatusResponse::Idle(_)));
    }

    #[test]
    fn test_mlme_exits_due_to_driver_event() {
        let (mut h, mut test_fut) = TestHelper::set_up();
        assert_matches!(h.exec.run_until_stalled(&mut test_fut), Poll::Pending);

        let startup_result =
            assert_matches!(h.startup_receiver.try_recv(), Ok(Some(result)) => result);
        assert_matches!(startup_result, Ok(()));

        h.driver_event_sender
            .unbounded_send(FullmacDriverEvent::Stop)
            .expect("expect sending driver Stop event to succeed");
        assert_matches!(h.exec.run_until_stalled(&mut test_fut), Poll::Ready(Ok(())));
    }

    #[test]
    fn test_mlme_startup_fails_due_to_device_start() {
        let (mut h, mut test_fut) = TestHelper::set_up();
        h.fake_device.lock().start_fn_status_mock = Some(zx::sys::ZX_ERR_BAD_STATE);
        assert_matches!(
            h.exec.run_until_stalled(&mut test_fut),
            Poll::Ready(Err(zx::Status::INTERNAL))
        );

        let startup_result =
            assert_matches!(h.startup_receiver.try_recv(), Ok(Some(result)) => result);
        assert_matches!(startup_result, Err(FullmacMlmeError::DeviceStartFailed(_)))
    }

    #[test]
    fn test_mlme_startup_fails_due_to_usme_bootstrap_terminated() {
        let bootstrap = false;
        let (mut h, mut test_fut) = TestHelper::set_up_with_usme_bootstrap(bootstrap);
        h.usme_bootstrap_proxy.take();
        assert_matches!(
            h.exec.run_until_stalled(&mut test_fut),
            Poll::Ready(Err(zx::Status::INTERNAL))
        );

        let startup_result =
            assert_matches!(h.startup_receiver.try_recv(), Ok(Some(result)) => result);
        assert_matches!(startup_result, Err(FullmacMlmeError::UsmeBootstrapStreamTerminated));
    }

    #[test]
    fn test_mlme_startup_fails_due_to_query_device_info_error() {
        let (mut h, mut test_fut) = TestHelper::set_up();
        h.fake_device.lock().query_device_info_mock = None;
        assert_matches!(
            h.exec.run_until_stalled(&mut test_fut),
            Poll::Ready(Err(zx::Status::INTERNAL))
        );

        let startup_result =
            assert_matches!(h.startup_receiver.try_recv(), Ok(Some(result)) => result);
        assert_matches!(startup_result, Err(FullmacMlmeError::FailedToQueryVendorDriver(_)));
    }

    #[test]
    fn test_mlme_startup_fails_due_to_query_security_support_error() {
        let (mut h, mut test_fut) = TestHelper::set_up();
        h.fake_device.lock().query_security_support_mock = None;
        assert_matches!(
            h.exec.run_until_stalled(&mut test_fut),
            Poll::Ready(Err(zx::Status::INTERNAL))
        );

        let startup_result =
            assert_matches!(h.startup_receiver.try_recv(), Ok(Some(result)) => result);
        assert_matches!(startup_result, Err(FullmacMlmeError::FailedToQueryVendorDriver(_)));
    }

    #[test]
    fn test_mlme_startup_fails_due_to_query_spectrum_management_support_error() {
        let (mut h, mut test_fut) = TestHelper::set_up();
        h.fake_device.lock().query_spectrum_management_support_mock = None;
        assert_matches!(
            h.exec.run_until_stalled(&mut test_fut),
            Poll::Ready(Err(zx::Status::INTERNAL))
        );

        let startup_result =
            assert_matches!(h.startup_receiver.try_recv(), Ok(Some(result)) => result);
        assert_matches!(startup_result, Err(FullmacMlmeError::FailedToQueryVendorDriver(_)));
    }

    #[test]
    fn test_mlme_startup_fails_due_to_failure_to_convert_query_device_info() {
        let (mut h, mut test_fut) = TestHelper::set_up();
        h.fake_device.lock().query_device_info_mock.as_mut().unwrap().role = None;
        assert_matches!(
            h.exec.run_until_stalled(&mut test_fut),
            Poll::Ready(Err(zx::Status::INTERNAL))
        );

        let startup_result =
            assert_matches!(h.startup_receiver.try_recv(), Ok(Some(result)) => result);
        assert_matches!(startup_result, Err(FullmacMlmeError::FailedToConvertVendorDriverQuery(_)));
    }

    #[test]
    fn test_mlme_startup_exits_due_to_sme_channel_closure() {
        let (mut h, mut test_fut) = TestHelper::set_up();
        assert_matches!(h.exec.run_until_stalled(&mut test_fut), Poll::Pending);
        assert_matches!(h.startup_receiver.try_recv(), Ok(Some(Ok(()))));

        std::mem::drop(h.generic_sme_proxy.take());
        assert_matches!(
            h.exec.run_until_stalled(&mut test_fut),
            Poll::Ready(Err(zx::Status::INTERNAL))
        );
    }

    #[test]
    fn test_mlme_startup_exits_due_to_wlan_fullmac_impl_ifc_channel_closure() {
        let (mut h, mut test_fut) = TestHelper::set_up();
        assert_matches!(h.exec.run_until_stalled(&mut test_fut), Poll::Pending);
        assert_matches!(h.startup_receiver.try_recv(), Ok(Some(Ok(()))));

        std::mem::drop(h.fake_device.lock().fullmac_ifc_client_end.take());
        assert_matches!(
            h.exec.run_until_stalled(&mut test_fut),
            Poll::Ready(Err(zx::Status::INTERNAL))
        );
    }

    const SME_CONNECTING_WAKE_LEASE: &str = "sme-connecting";
    const SME_ROAMING_WAKE_LEASE: &str = "sme-roaming";
    const LINK_STATE_WAKE_LEASE: &str = "wlan-link-state-changed";

    struct WakeLeaseTestFixture<F> {
        power_manager: Arc<FakeSyncPowerManager>,
        test_fut: Pin<Box<F>>,
        bss: fidl_ieee80211::BssDescription,
        fullmac_ifc_proxy: fidl_fullmac::WlanFullmacImplIfcProxy,
        client_sme_proxy: fidl_sme::ClientSmeProxy,
        // Declared last so the future and FIDL proxies drop before `TestExecutor`.
        h: TestHelper,
    }

    fn set_up_wake_lease_test() -> WakeLeaseTestFixture<impl Future<Output = Result<(), zx::Status>>>
    {
        let power_manager = Arc::new(FakeSyncPowerManager::new());
        let (mut h, mut test_fut) =
            TestHelper::set_up_with_options(true, Arc::clone(&power_manager) as _);

        // Configure an open 2.4 GHz channel-1 BSS matching the fake device's advertised band caps.
        let bss = fake_fidl_bss_description!(
            protection => FakeProtectionCfg::Open,
            channel: wlan_common::channel::Channel::new(
                1,
                wlan_common::channel::Bandwidth::Cbw20,
                fidl_ieee80211::WlanBand::TwoGhz,
            ),
            rates: vec![2, 4, 11],
        );
        h.fake_device.lock().query_device_info_mock.as_mut().unwrap().band_caps =
            Some(vec![fidl_fullmac::BandCapability {
                band: Some(fidl_ieee80211::WlanBand::TwoGhz),
                basic_rates: Some(vec![2, 4, 11]),
                primary_channels: Some(vec![fidl_ieee80211::ChannelNumber {
                    band: fidl_ieee80211::WlanBand::TwoGhz,
                    number: 1,
                }]),
                ..Default::default()
            }]);

        // Boot MLME/SME and extract the driver-to-MLME indication proxy plus the ClientSme proxy.
        assert_matches!(h.exec.run_until_stalled(&mut test_fut), Poll::Pending);
        assert_matches!(h.startup_receiver.try_recv(), Ok(Some(Ok(()))));

        let fullmac_ifc_proxy =
            h.fake_device.lock().fullmac_ifc_client_end.take().unwrap().into_proxy();
        let (client_sme_proxy, client_sme_server) =
            fidl::endpoints::create_proxy::<fidl_sme::ClientSmeMarker>();
        let mut get_client_sme_fut =
            h.generic_sme_proxy.as_ref().unwrap().get_client_sme(client_sme_server);
        assert_matches!(h.exec.run_until_stalled(&mut test_fut), Poll::Pending);
        assert_matches!(h.exec.run_until_stalled(&mut get_client_sme_fut), Poll::Ready(Ok(Ok(()))));

        WakeLeaseTestFixture {
            power_manager,
            h,
            test_fut,
            bss,
            fullmac_ifc_proxy,
            client_sme_proxy,
        }
    }

    impl<F: Future<Output = Result<(), zx::Status>>> WakeLeaseTestFixture<F> {
        fn expect_link_state_changed(&mut self, expected_online: bool) -> zx::EventPair {
            while let Ok(call) = self.h.driver_calls.try_recv() {
                if let DriverCall::OnLinkStateChanged { req } = call {
                    assert_eq!(req.online, Some(expected_online));
                    return req.wake_lease.expect("OnLinkStateChanged should carry a wake_lease");
                }
            }
            panic!("expected DriverCall::OnLinkStateChanged(online={expected_online})");
        }

        fn connect_open_bss(&mut self) -> fidl_sme::ConnectTransactionEventStream {
            let (connect_txn, connect_txn_server) =
                fidl::endpoints::create_proxy::<fidl_sme::ConnectTransactionMarker>();
            let mut connect_txn_stream = connect_txn.take_event_stream();
            let connect_req = fidl_sme::ConnectRequest {
                ssid: b"foo".to_vec(),
                bss_description: self.bss.clone(),
                multiple_bss_candidates: false,
                authentication: fidl_internal::Authentication {
                    protocol: fidl_internal::Protocol::Open,
                    credentials: None,
                },
                deprecated_scan_type: fidl_common::ScanType::Passive,
            };
            // Issue Connect and confirm SME immediately acquires its "sme-connecting" lease.
            self.client_sme_proxy.connect(&connect_req, Some(connect_txn_server)).unwrap();
            assert_matches!(self.h.exec.run_until_stalled(&mut self.test_fut), Poll::Pending);
            assert_eq!(self.power_manager.active_leases.lock().len(), 1);
            assert_eq!(self.power_manager.active_leases.lock()[0].0, SME_CONNECTING_WAKE_LEASE);

            // Confirm association and verify the lease remains held while OnConnectResult is queued
            // and MLME acquires a fresh lease for OnLinkStateChanged(online=true).
            let mut connect_conf_fut = self.fullmac_ifc_proxy.connect_conf(
                &fidl_fullmac::WlanFullmacImplIfcConnectConfRequest {
                    peer_sta_address: Some(self.bss.bssid),
                    result_code: Some(fidl_ieee80211::StatusCode::Success),
                    association_id: Some(1),
                    association_ies: Some(vec![]),
                    ..Default::default()
                },
            );
            assert_matches!(self.h.exec.run_until_stalled(&mut self.test_fut), Poll::Pending);
            assert_matches!(
                self.h.exec.run_until_stalled(&mut connect_conf_fut),
                Poll::Ready(Ok(()))
            );
            assert_eq!(self.power_manager.active_leases.lock().len(), 2);
            assert_eq!(self.power_manager.active_leases.lock()[1].0, LINK_STATE_WAKE_LEASE);
            let link_up_lease = self.expect_link_state_changed(true);
            assert_sole_lease_handle(link_up_lease, &self.power_manager.active_leases.lock()[1].1);
            assert_lease_alive(&self.power_manager.active_leases.lock()[0].1);

            // Receive OnConnectResult, match its token to "sme-connecting", and verify dropping it
            // closes the server peer (SME released its own handle upon leaving Connecting).
            let received_connect_lease = assert_matches!(
                self.h.exec.run_until_stalled(&mut connect_txn_stream.next()),
                Poll::Ready(Some(Ok(fidl_sme::ConnectTransactionEvent::OnConnectResult {
                    result,
                    wake_lease: Some(lease),
                }))) => {
                    assert_eq!(result.code, fidl_ieee80211::StatusCode::Success);
                    lease
                }
            );
            assert_sole_lease_handle(
                received_connect_lease,
                &self.power_manager.active_leases.lock()[0].1,
            );
            connect_txn_stream
        }
    }

    // Verifies SME duplicates its "sme-connecting" lease onto OnConnectResult and drops its own
    // handle upon leaving Connecting.
    #[test]
    fn test_wake_lease_connect_result() {
        let mut f = set_up_wake_lease_test();
        let _ = f.connect_open_bss();
    }

    // Verifies RoamStartInd holds the driver wake_lease while SME acquires "sme-roaming", forwards
    // a duplicate on OnLinkStateChanged(online=false), then immediately releases SME's handle
    // (one-hop handoff) and forwards a duplicate of "sme-roaming" on OnRoamResult when
    // RoamResultInd completes.
    #[test]
    fn test_wake_lease_roam_handoff() {
        let mut f = set_up_wake_lease_test();
        let mut connect_txn_stream = f.connect_open_bss();

        // Watch the driver lease to verify make-before-break ordering: it must still be open at the
        // moment SME requests "sme-roaming" from the power manager.
        let (roam_start_lease, roam_start_peer) = zx::EventPair::create();
        f.power_manager
            .watch_driver_lease(roam_start_peer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap());

        // Deliver RoamStartInd and verify the driver lease is forwarded on OnLinkStateChanged and
        // released by SME once "sme-roaming" is held.
        let mut roam_start_fut = f.fullmac_ifc_proxy.roam_start_ind(
            fidl_fullmac::WlanFullmacImplIfcRoamStartIndRequest {
                selected_bss: Some(f.bss.clone()),
                selected_bssid: Some(f.bss.bssid),
                original_association_maintained: Some(true),
                wake_lease: Some(roam_start_lease),
                ..Default::default()
            },
        );
        assert_matches!(f.h.exec.run_until_stalled(&mut f.test_fut), Poll::Pending);
        assert_matches!(f.h.exec.run_until_stalled(&mut roam_start_fut), Poll::Ready(Ok(())));
        assert_eq!(f.power_manager.active_leases.lock().len(), 3);
        assert_eq!(f.power_manager.active_leases.lock()[2].0, SME_ROAMING_WAKE_LEASE);
        assert!(f.power_manager.was_driver_lease_alive_at_take(SME_ROAMING_WAKE_LEASE));
        let link_down_lease = f.expect_link_state_changed(false);
        assert_sole_lease_handle(link_down_lease, &roam_start_peer);
        assert_lease_alive(&f.power_manager.active_leases.lock()[2].1);

        // Complete the roam with a separate driver lease; MLME forwards a duplicate on
        // OnLinkStateChanged(online=true), while SME drops its handle immediately because
        // "sme-roaming" already covers the transition and stays queued on OnRoamResult.
        let (roam_result_lease, roam_result_peer) = zx::EventPair::create();
        let mut roam_result_fut = f.fullmac_ifc_proxy.roam_result_ind(
            fidl_fullmac::WlanFullmacImplIfcRoamResultIndRequest {
                selected_bssid: Some(f.bss.bssid),
                status_code: Some(fidl_ieee80211::StatusCode::Success),
                original_association_maintained: Some(false),
                target_bss_authenticated: Some(true),
                association_id: Some(2),
                association_ies: Some(vec![]),
                wake_lease: Some(roam_result_lease),
                ..Default::default()
            },
        );
        assert_matches!(f.h.exec.run_until_stalled(&mut f.test_fut), Poll::Pending);
        assert_matches!(f.h.exec.run_until_stalled(&mut roam_result_fut), Poll::Ready(Ok(())));
        let link_up_lease = f.expect_link_state_changed(true);
        assert_sole_lease_handle(link_up_lease, &roam_result_peer);
        assert_lease_alive(&f.power_manager.active_leases.lock()[2].1);

        // Receive OnRoamResult, verify it duplicates "sme-roaming", and confirm drop closes it.
        let received_roam_result_lease = assert_matches!(
            f.h.exec.run_until_stalled(&mut connect_txn_stream.next()),
            Poll::Ready(Some(Ok(fidl_sme::ConnectTransactionEvent::OnRoamResult {
                result,
                wake_lease: Some(lease),
            }))) => {
                assert_eq!(result.status_code, fidl_ieee80211::StatusCode::Success);
                lease
            }
        );
        assert_sole_lease_handle(
            received_roam_result_lease,
            &f.power_manager.active_leases.lock()[2].1,
        );
    }

    // Verifies DisassocInd holds the driver wake_lease while SME acquires its reconnect
    // "sme-connecting" lease, forwards a duplicate on OnLinkStateChanged(online=false), releases
    // SME's handle, and duplicates "sme-connecting" onto both
    // OnDisconnect { is_sme_reconnecting: true } and OnConnectResult { is_reconnect: true }.
    #[test]
    fn test_wake_lease_disassoc_reconnect_handoff() {
        let mut f = set_up_wake_lease_test();
        let mut connect_txn_stream = f.connect_open_bss();

        // Watch disassoc_lease to verify it remains alive while SME acquires the reconnect lease.
        let (disassoc_lease, disassoc_peer) = zx::EventPair::create();
        f.power_manager
            .watch_driver_lease(disassoc_peer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap());

        // Send DisassocInd and verify the driver lease is forwarded on OnLinkStateChanged and
        // released by SME after handoff to "sme-connecting".
        let mut disassoc_fut =
            f.fullmac_ifc_proxy.disassoc_ind(fidl_fullmac::WlanFullmacImplIfcDisassocIndRequest {
                peer_sta_address: Some(f.bss.bssid),
                reason_code: Some(fidl_ieee80211::ReasonCode::ReasonInactivity),
                locally_initiated: Some(false),
                wake_lease: Some(disassoc_lease),
                ..Default::default()
            });
        assert_matches!(f.h.exec.run_until_stalled(&mut f.test_fut), Poll::Pending);
        assert_matches!(f.h.exec.run_until_stalled(&mut disassoc_fut), Poll::Ready(Ok(())));
        assert_eq!(f.power_manager.active_leases.lock().len(), 3);
        assert_eq!(f.power_manager.active_leases.lock()[2].0, SME_CONNECTING_WAKE_LEASE);
        assert!(f.power_manager.was_driver_lease_alive_at_take(SME_CONNECTING_WAKE_LEASE));
        let link_down_lease = f.expect_link_state_changed(false);
        assert_sole_lease_handle(link_down_lease, &disassoc_peer);
        let sme_reconnect_server_koid = f.power_manager.active_leases.lock()[2].1.koid().unwrap();

        // Confirm OnDisconnect carries a duplicate of the reconnect "sme-connecting" lease.
        let received_disassoc_lease = assert_matches!(
            f.h.exec.run_until_stalled(&mut connect_txn_stream.next()),
            Poll::Ready(Some(Ok(fidl_sme::ConnectTransactionEvent::OnDisconnect {
                info: fidl_sme::DisconnectInfo { is_sme_reconnecting: true, .. },
                wake_lease: Some(lease),
            }))) => lease
        );
        assert_eq!(
            received_disassoc_lease.basic_info().unwrap().related_koid,
            sme_reconnect_server_koid
        );
        drop(received_disassoc_lease);
        // SME's own "sme-connecting" lease remains alive across the ongoing reconnect attempt.
        assert_lease_alive(&f.power_manager.active_leases.lock()[2].1);

        // Finish reconnecting and verify OnLinkStateChanged(online=true) carries a fresh link-state
        // lease while OnConnectResult carries a duplicate of that same reconnect lease, which
        // closes once the receiver drops it.
        let mut reconnect_conf_fut =
            f.fullmac_ifc_proxy.connect_conf(&fidl_fullmac::WlanFullmacImplIfcConnectConfRequest {
                peer_sta_address: Some(f.bss.bssid),
                result_code: Some(fidl_ieee80211::StatusCode::Success),
                association_id: Some(2),
                association_ies: Some(vec![]),
                ..Default::default()
            });
        assert_matches!(f.h.exec.run_until_stalled(&mut f.test_fut), Poll::Pending);
        assert_matches!(f.h.exec.run_until_stalled(&mut reconnect_conf_fut), Poll::Ready(Ok(())));
        assert_eq!(f.power_manager.active_leases.lock().len(), 4);
        assert_eq!(f.power_manager.active_leases.lock()[3].0, LINK_STATE_WAKE_LEASE);
        let link_up_lease = f.expect_link_state_changed(true);
        assert_sole_lease_handle(link_up_lease, &f.power_manager.active_leases.lock()[3].1);
        let received_reconnect_lease = assert_matches!(
            f.h.exec.run_until_stalled(&mut connect_txn_stream.next()),
            Poll::Ready(Some(Ok(fidl_sme::ConnectTransactionEvent::OnConnectResult {
                result: fidl_sme::ConnectResult {
                    code: fidl_ieee80211::StatusCode::Success,
                    is_reconnect: true,
                    ..
                },
                wake_lease: Some(lease),
            }))) => lease
        );
        assert_sole_lease_handle(
            received_reconnect_lease,
            &f.power_manager.active_leases.lock()[2].1,
        );
    }

    struct TestHelper {
        fake_device: Arc<Mutex<FakeFullmacDeviceMocks>>,
        driver_event_sender: mpsc::UnboundedSender<FullmacDriverEvent>,
        usme_bootstrap_proxy: Option<fidl_sme::UsmeBootstrapProxy>,
        _usme_bootstrap_result: Option<fidl::client::QueryResponseFut<zx::Vmo>>,
        generic_sme_proxy: Option<fidl_sme::GenericSmeProxy>,
        startup_receiver: oneshot::Receiver<Result<(), FullmacMlmeError>>,
        driver_calls: mpsc::UnboundedReceiver<DriverCall>,
        exec: fasync::TestExecutor,
    }

    impl TestHelper {
        pub fn set_up() -> (Self, Pin<Box<impl Future<Output = Result<(), zx::Status>>>>) {
            let bootstrap = true;
            Self::set_up_with_usme_bootstrap(bootstrap)
        }

        pub fn set_up_with_usme_bootstrap(
            bootstrap: bool,
        ) -> (Self, Pin<Box<impl Future<Output = Result<(), zx::Status>>>>) {
            Self::set_up_with_options(bootstrap, Arc::new(()))
        }

        pub fn set_up_with_options(
            bootstrap: bool,
            power_manager: Arc<dyn SyncPowerManager>,
        ) -> (Self, Pin<Box<impl Future<Output = Result<(), zx::Status>>>>) {
            let exec = fasync::TestExecutor::new();

            let (mut fake_device, driver_calls) = FakeFullmacDevice::new();
            let usme_bootstrap_proxy =
                fake_device.usme_bootstrap_client_end.take().unwrap().into_proxy();

            let (generic_sme_proxy, generic_sme_server_end) =
                fidl::endpoints::create_proxy::<fidl_sme::GenericSmeMarker>();
            let usme_bootstrap_result = if bootstrap {
                Some(usme_bootstrap_proxy.start(
                    generic_sme_server_end,
                    &fidl_sme::LegacyPrivacySupport { wep_supported: false, wpa1_supported: false },
                    None,
                ))
            } else {
                None
            };

            let (driver_event_sender, driver_event_stream) = mpsc::unbounded();
            let inspector = Inspector::default();
            let (startup_sender, startup_receiver) = oneshot::channel();

            let mocks = fake_device.mocks.clone();

            let test_fut = Box::pin(start_and_serve(
                fake_device,
                driver_event_sender.clone(),
                driver_event_stream,
                inspector,
                startup_sender,
                power_manager,
            ));

            let test_helper = TestHelper {
                fake_device: mocks,
                driver_event_sender,
                usme_bootstrap_proxy: Some(usme_bootstrap_proxy),
                _usme_bootstrap_result: usme_bootstrap_result,
                generic_sme_proxy: Some(generic_sme_proxy),
                startup_receiver,
                driver_calls,
                exec,
            };
            (test_helper, test_fut)
        }
    }
}
