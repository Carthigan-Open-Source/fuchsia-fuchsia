// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;

use super::host_to_thread::NETSTACK_PACKET_ORIGIN;
use assert_matches::assert_matches;
use fuchsia_sync::Mutex;
use futures::prelude::*;
use lowpan_driver_common::Driver as _;
use lowpan_driver_common::lowpan_fidl::{
    BorderRoutingFavoredPrefixes, ConnectivityState, Credential,
    DeviceTestAddSrpClientServiceRequest, DeviceTestSetSrpClientLeaseConfigRequest,
    DeviceTestSetSrpServerLeaseConfigRequest, Identity, NET_TYPE_THREAD_1_X, ProvisioningParams,
    SrpClientItemState, SrpClientServiceInfo, SrpServerState,
};
use lowpan_driver_common::net::*;
use lowpan_driver_common::spinel::mock::*;
use lowpan_driver_common::spinel::*;
use openthread::ot::{Ip6 as _, MessageBuffer as _, Nat64 as _, Trel};
use openthread_fuchsia::Platform;
use packet::{
    InnerPacketBuilder as _, NestableSerializer as _, NoOpSerializationContext, Serializer as _,
};
use packet_formats::ip::{IpProto, Ipv6Proto};
use packet_formats::ipv6::Ipv6PacketBuilder;
use packet_formats::udp::UdpPacketBuilder;
use std::num::NonZeroU16;
use std::pin::pin;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

static TEST_HARNESS_SINGLETON_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

static TEST_IDENTITY: LazyLock<Identity> = LazyLock::new(|| Identity {
    raw_name: Some("MyNetwork".as_bytes().to_vec()),
    xpanid: Some([0, 1, 2, 3, 4, 5, 6, 7]),
    net_type: Some(NET_TYPE_THREAD_1_X.to_string()),
    channel: Some(13),
    panid: Some(0x1234),
    ..Default::default()
});

static TEST_CREDENTIAL: LazyLock<Credential> = LazyLock::new(|| {
    Credential::NetworkKey(vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15])
});

const DEFAULT_TEST_TIMEOUT: MonotonicDuration = MonotonicDuration::from_seconds(45);

/// The link mode that production uses (the CML default `rdn`): a router-capable FTD.
const ROUTER_LINK_MODE: LinkMode = LinkMode(
    ot::LinkModeConfig::RX_ON_WHEN_IDLE
        .union(ot::LinkModeConfig::IS_FTD)
        .union(ot::LinkModeConfig::NETWORK_DATA),
);

/// Runs the fake Spinel NCP future on a dedicated background thread so synchronous OpenThread
/// Spinel initialization and requests cannot deadlock against the test executor.
struct BackgroundNcp {
    shutdown_tx: Option<futures::channel::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    exited_rx: futures::channel::oneshot::Receiver<()>,
}

impl BackgroundNcp {
    fn spawn(ncp_task: BoxFuture<'static, ()>) -> Self {
        let (shutdown_tx, shutdown_rx) = futures::channel::oneshot::channel();
        let (exited_tx, exited_rx) = futures::channel::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("fake-spinel-ncp".to_string())
            .spawn(move || {
                fasync::LocalExecutor::default().run_singlethreaded(async move {
                    let mut ncp_fut = pin!(ncp_task.fuse());
                    let mut shutdown_rx = shutdown_rx.fuse();
                    futures::select! {
                        _ = shutdown_rx => {}
                        _ = ncp_fut => {
                            // Ignore send errors: `BackgroundNcp` may already have been dropped.
                            let _ = exited_tx.send(());
                        }
                    }
                });
            })
            .expect("spawn fake-spinel-ncp thread");
        Self { shutdown_tx: Some(shutdown_tx), thread: Some(thread), exited_rx }
    }
}

impl Drop for BackgroundNcp {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            // Ignore send errors: the fake NCP thread may already have exited.
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            handle.join().expect("join fake-spinel-ncp thread");
        }
    }
}

/// This method is our test harness for all of our individual tests.
/// It sets up a fake radio and fake network interface and allows
/// the program flow to be tested in a fairly straightforward manner.
fn test_harness<'a, Fun, Fut>(fun: Fun) -> impl Future<Output = ()> + Send + 'a
where
    Fun: FnOnce(Arc<OtDriver<OtInstanceBox, DummyNetworkInterface, DummyBackboneInterface>>) -> Fut,
    Fut: Future<Output = ()> + Send + 'a,
{
    // Since OpenThread is a singleton, we can't create more than once instance at a time.
    // This lock makes sure that we only run a single test at a time so we don't panic.
    let _singleton_lock = TEST_HARNESS_SINGLETON_LOCK.lock();

    let (sink, stream, ncp_task) = new_fake_spinel_pair();

    let ncp = BackgroundNcp::spawn(ncp_task);

    let network_interface = DummyNetworkInterface::default();
    let backbone_interface = DummyBackboneInterface::default();

    // Queue a network event that indicates we are enabled.
    network_interface.set_enabled(true).now_or_never().unwrap().unwrap();

    let instance = ot::Instance::new(Platform::build().init(move || (sink, stream)));

    // Ignore all persistent storage.
    instance.erase_persistent_info().unwrap();

    // Explicitly turn off services like TREL and SRP by default for tests.
    // If needed, it can be enabled in the individual tests.
    instance.trel_set_enabled(false);
    instance.srp_server_set_enabled(false);
    instance.srp_server_set_auto_enable_mode(false);

    ot::set_logging_level(ot::LogLevel::Crit);

    // Create a publisher proxy and server end.  The server end behavior is not currently tested,
    // so simply drop it.
    let (publisher, _) =
        fidl::endpoints::create_proxy::<fidl_fuchsia_net_mdns::ServiceInstancePublisherMarker>();
    let (sender, receiver) = mpsc::channel(100);
    let (border_agent_sender, border_agent_receiver) = mpsc::channel(10);

    let driver = Arc::new(OtDriver::new(
        instance,
        network_interface,
        backbone_interface,
        ProductMetadata::default(),
        sender,
        border_agent_sender,
        DriverOptions { channel_monitor: true, link_mode: ROUTER_LINK_MODE },
    ));

    // Note that we cannot move this into an async block because
    // `fun` itself doesn't implement `Send`.
    let app_task = fun(driver.clone());

    let driver_clone = driver.clone();
    let app_task = async move {
        // Wait for the driver to handle the call to `network_interface.set_enabled(true)`
        // before moving on.
        driver_clone
            .wait_for_state(DriverState::is_active)
            .on_timeout(fasync::MonotonicInstant::after(DEFAULT_TEST_TIMEOUT), || {
                panic!("Initialization timed out");
            })
            .await;
        app_task
            .on_timeout(fasync::MonotonicInstant::after(DEFAULT_TEST_TIMEOUT), || {
                panic!("App task timed out");
            })
            .await;
    };

    async move {
        let mut ncp = ncp;
        let driver = driver;
        let driver_stream = driver.main_loop_stream(receiver, border_agent_receiver, publisher);

        let mut driver_stream_count = 0u32;
        futures::select_biased! {
            ret = driver_stream.try_for_each(move |_| {
                driver_stream_count += 1;
                assert!(driver_stream_count < 1000, "STUCK: Driver stream had 10^3 iterations");
                futures::future::ready(Ok(()))
            }).fuse()
                => panic!("Driver stream error: {ret:?}"),
            ret = (&mut ncp.exited_rx).fuse()
                => panic!("NCP task error: {ret:?}"),
            _ = app_task.boxed().fuse() => (),
        }

        // Turn off OpenThread logging so that we don't see
        // the useless errors that crop up when we shutdown.
        ot::set_logging_level(ot::LogLevel::None);
        drop(driver);
        drop(ncp);
    }
}

/// This is just a simple test where we bring everything up and
/// immediately tear it down. If this fails there are fundamental problems.
#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_driver_setup_and_teardown() {
    test_harness(|_| async move {}).await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_initial_device_state() {
    test_harness(|driver| async move {
        let mut device_state_stream = driver.watch_device_state();
        let mut identity_stream = driver.watch_identity();

        assert_eq!(
            device_state_stream
                .try_next()
                .await
                .expect("Error in device state stream")
                .expect("Device state stream ended unexpectedly")
                .connectivity_state
                .expect("Connectivity state missing from device state"),
            ConnectivityState::Offline
        );

        assert!(device_state_stream.next().now_or_never().is_none());

        let new_identity = identity_stream
            .try_next()
            .await
            .expect("Error in identity stream")
            .expect("Identity stream ended unexpectedly");
        assert_eq!(new_identity, Identity::default());

        assert!(identity_stream.next().now_or_never().is_none());
    })
    .await;
}

#[fuchsia::test(threads = 10)]
#[ignore] // TODO: Re-enable once scan support is added to test RCP
async fn test_network_scan() {
    test_harness(|driver| async move {
        let network_scan_stream = driver.start_network_scan(
            &lowpan_driver_common::lowpan_fidl::NetworkScanParameters::default(),
        );
        assert_eq!(network_scan_stream.try_collect::<Vec<_>>().await.unwrap().len(), 3);
    })
    .await;
}

#[fuchsia::test(threads = 10)]
#[ignore] // TODO: Re-enable once joiner support is added to test RCP
async fn test_joiner() {
    use lowpan_driver_common::lowpan_fidl::{JoinParams, JoinerCommissioningParams};

    test_harness(|driver| async move {
        let join_stream =
            driver.join_network(JoinParams::JoinerParameter(JoinerCommissioningParams {
                pskd: Some("ABCDEFG".to_string()),
                ..Default::default()
            }));
        join_stream.try_collect::<Vec<_>>().await.unwrap();
    })
    .await;
}

#[fuchsia::test(threads = 10)]
#[ignore] // TODO: Re-enable once scan support is added to test RCP
async fn test_energy_scan() {
    test_harness(|driver| async move {
        let energy_scan_stream = driver
            .start_energy_scan(&lowpan_driver_common::lowpan_fidl::EnergyScanParameters::default());
        assert_eq!(energy_scan_stream.try_collect::<Vec<_>>().await.unwrap().len(), 3);
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_supported_channels() {
    test_harness(|driver| async move {
        let channels = driver.get_supported_channels().await;
        assert_eq!(channels.map(|_| ()), Ok(()));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_factory_mac_address() {
    test_harness(|driver| async move {
        let fact_mac = driver.get_factory_mac_address().await;
        assert_eq!(fact_mac.map(|_| ()), Ok(()));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_current_mac_address() {
    test_harness(|driver| async move {
        let fact_mac = driver.get_current_mac_address().await;
        assert_eq!(fact_mac.map(|_| ()), Ok(()));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_supported_network_types() {
    test_harness(|driver| async move {
        let network_types = driver.get_supported_network_types().await;
        assert_eq!(
            network_types,
            Ok(vec![lowpan_driver_common::lowpan_fidl::NET_TYPE_THREAD_1_X.to_string()])
        );
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_current_channel() {
    test_harness(|driver| async move {
        let curr_chan = driver.get_current_channel().await;
        assert_eq!(curr_chan.map(|_| ()), Ok(()));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_partition_id() {
    test_harness(|driver| async move {
        let part_id = driver.get_partition_id().await;
        assert_eq!(part_id.map(|_| ()), Ok(()));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_current_rssi() {
    test_harness(|driver| async move {
        let curr_rssi = driver.get_current_rssi().await;
        assert_eq!(curr_rssi.map(|_| ()), Ok(()));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_thread_rloc16() {
    test_harness(|driver| async move {
        let thread_rloc16 = driver.get_thread_rloc16().await;
        assert_eq!(thread_rloc16.map(|_| ()), Ok(()));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_thread_router_id() {
    test_harness(|driver| async move {
        let thread_router_id = driver.get_thread_router_id().await;
        assert_eq!(thread_router_id.map(|_| ()), Ok(()));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_neighbor_table_offline() {
    test_harness(|driver| async move {
        let thread_neighbor_table = driver.get_neighbor_table().await;
        assert_eq!(thread_neighbor_table, Ok(vec![]));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_get_counters() {
    test_harness(|driver| async move {
        let thread_counters = driver.get_counters().await;
        assert!(thread_counters.is_ok());
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_provision_network_offline() {
    test_harness(|driver| async move {
        let mut identity_stream = driver.watch_identity();

        assert_eq!(driver.set_active(false).await, Ok(()));

        assert_eq!(
            driver
                .provision_network(ProvisioningParams {
                    identity: TEST_IDENTITY.clone(),
                    credential: Some(Box::new(TEST_CREDENTIAL.clone())),
                })
                .await,
            Ok(())
        );

        assert_eq!(
            driver
                .watch_device_state()
                .try_next()
                .await
                .expect("Error in device state stream")
                .expect("Device state stream ended unexpectedly")
                .connectivity_state
                .expect("Connectivity state missing from device state"),
            ConnectivityState::Ready
        );

        let new_identity = identity_stream
            .try_next()
            .await
            .expect("Error in identity stream")
            .expect("Identity stream ended unexpectedly");
        assert_eq!(
            new_identity.raw_name.map(ot::NetworkName::try_from),
            TEST_IDENTITY.raw_name.clone().map(ot::NetworkName::try_from)
        );
        assert_eq!(new_identity.xpanid, TEST_IDENTITY.xpanid);
        assert_eq!(new_identity.panid, TEST_IDENTITY.panid);
        assert_eq!(new_identity.channel, TEST_IDENTITY.channel);
        assert_eq!(new_identity.net_type, TEST_IDENTITY.net_type);

        assert_eq!(driver.get_credential().await, Ok(Some(TEST_CREDENTIAL.clone())));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
async fn test_provision_network_online() {
    test_harness(|driver| async move {
        let mut device_state_stream = driver.watch_device_state();
        let mut identity_stream = driver.watch_identity();

        assert_eq!(
            device_state_stream
                .try_next()
                .await
                .expect("Error in device state stream")
                .expect("Device state stream ended unexpectedly")
                .connectivity_state
                .expect("Connectivity state missing from device state"),
            ConnectivityState::Offline
        );

        assert_eq!(
            driver
                .provision_network(ProvisioningParams {
                    identity: TEST_IDENTITY.clone(),
                    credential: Some(Box::new(TEST_CREDENTIAL.clone())),
                })
                .await,
            Ok(())
        );

        info!("Waiting to become 'Attaching'");
        assert_eq!(
            device_state_stream
                .try_next()
                .await
                .expect("Error in device state stream")
                .expect("Device state stream ended unexpectedly")
                .connectivity_state
                .expect("Connectivity state missing from device state"),
            ConnectivityState::Attaching
        );

        info!("Waiting to become 'Attached'");
        assert_eq!(
            device_state_stream
                .try_next()
                .await
                .expect("Error in device state stream")
                .expect("Device state stream ended unexpectedly")
                .connectivity_state
                .expect("Connectivity state missing from device state"),
            ConnectivityState::Attached
        );

        let new_identity = identity_stream
            .try_next()
            .await
            .expect("Error in identity stream")
            .expect("Identity stream ended unexpectedly");
        assert_eq!(
            new_identity.raw_name.map(ot::NetworkName::try_from),
            TEST_IDENTITY.raw_name.clone().map(ot::NetworkName::try_from)
        );
        assert_eq!(new_identity.xpanid, TEST_IDENTITY.xpanid);
        assert_eq!(new_identity.panid, TEST_IDENTITY.panid);
        assert_eq!(new_identity.channel, TEST_IDENTITY.channel);
        assert_eq!(new_identity.net_type, TEST_IDENTITY.net_type);

        assert_eq!(driver.get_credential().await, Ok(Some(TEST_CREDENTIAL.clone())));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
#[allow(clippy::or_fun_call)]
async fn test_add_on_mesh_prefix() {
    test_harness(|driver| async move {
        assert_eq!(
            driver
                .provision_network(ProvisioningParams {
                    identity: TEST_IDENTITY.clone(),
                    credential: Some(Box::new(TEST_CREDENTIAL.clone())),
                })
                .await,
            Ok(())
        );

        assert_eq!(driver.set_active(true).await, Ok(()));

        driver.wait_for_state(DriverState::is_active_and_ready).await;

        let on_mesh_prefix_subnet: lowpan_driver_common::lowpan_fidl::Ipv6Subnet =
            Subnet { addr: std::net::Ipv6Addr::from_str("2001:DB8::").unwrap(), prefix_len: 64 }
                .into();
        let x = lowpan_driver_common::lowpan_fidl::OnMeshPrefix {
            subnet: Some(on_mesh_prefix_subnet),
            slaac_preferred: Some(true),
            slaac_valid: Some(true),
            ..Default::default()
        };
        assert_eq!(driver.register_on_mesh_prefix(x.clone()).await, Ok(()));

        assert_eq!(
            driver
                .get_local_on_mesh_prefixes()
                .map(|x| x.context("get_local_on_mesh_prefixes"))
                .and_then(|x| futures::future::ready(
                    x.first().ok_or(format_err!("on-mesh-prefixes is empty")).map(|x| x.subnet)
                ))
                .await
                .unwrap(),
            x.subnet
        );
        assert_eq!(driver.unregister_on_mesh_prefix(on_mesh_prefix_subnet).await, Ok(()));
        assert_eq!(driver.get_local_on_mesh_prefixes().await, Ok(vec![]));
    })
    .await;
}

#[ignore]
#[fuchsia::test(threads = 10)]
#[allow(clippy::or_fun_call)]
async fn test_add_external_route() {
    test_harness(|driver| async move {
        assert_eq!(
            driver
                .provision_network(ProvisioningParams {
                    identity: TEST_IDENTITY.clone(),
                    credential: Some(Box::new(TEST_CREDENTIAL.clone())),
                })
                .await,
            Ok(())
        );

        driver.wait_for_state(DriverState::is_active_and_ready).await;

        let external_route_subnet: lowpan_driver_common::lowpan_fidl::Ipv6Subnet =
            Subnet { addr: std::net::Ipv6Addr::from_str("2001:DB8::").unwrap(), prefix_len: 64 }
                .into();
        let x = lowpan_driver_common::lowpan_fidl::ExternalRoute {
            subnet: Some(external_route_subnet),
            route_preference: Some(lowpan_driver_common::lowpan_fidl::RoutePreference::Medium),
            stable: Some(true),
            ..Default::default()
        };
        assert_eq!(driver.register_external_route(x.clone()).await, Ok(()));

        fuchsia_async::Timer::new(fuchsia_async::MonotonicDuration::from_millis(50)).await;

        assert_eq!(
            driver
                .get_local_external_routes()
                .map(|x| x.context("get_local_external_routes"))
                .and_then(|x| futures::future::ready(
                    x.first()
                        .ok_or(format_err!("local_external_routes is empty"))
                        .map(|x| x.subnet)
                ))
                .await
                .unwrap(),
            x.subnet
        );
        assert_eq!(driver.unregister_external_route(external_route_subnet).await, Ok(()));
        assert_eq!(driver.get_local_external_routes().await, Ok(vec![]));
    })
    .await;
}

#[fuchsia::test(threads = 10)]
#[ignore] // TODO(fxrev.dev/92419): Remove this once <fxrev.dev/92419> is fixed.
#[allow(clippy::or_fun_call)]
async fn test_grind_lowpan_ot_driver() {
    test_harness(|driver| async move {
        let mut device_state_stream = driver.watch_device_state();
        let mut identity_stream = driver.watch_identity();

        assert_eq!(
            device_state_stream.try_next().await.unwrap().unwrap().connectivity_state.unwrap(),
            ConnectivityState::Offline
        );

        debug!("app_task: Making sure it only vends one state when nothing has changed.");
        assert!(device_state_stream.next().now_or_never().is_none());

        for i in 1u8..32 {
            debug!("app_task: Starting Iteration {}", i);

            debug!("app_task: Setting disabled...");
            assert_eq!(driver.set_active(false).await, Ok(()));
            debug!("app_task: Did disable!");

            let channels = driver.get_supported_channels().await;
            debug!("app_task: Supported channels: {:?}", channels);
            assert_eq!(channels.map(|_| ()), Ok(()));

            let fact_mac = driver.get_factory_mac_address().await;
            debug!("app_task: Factory MAC: {:?}", fact_mac);
            assert_eq!(fact_mac.map(|_| ()), Ok(()));

            let curr_mac = driver.get_current_mac_address().await;
            debug!("app_task: Current MAC: {:?}", curr_mac);
            assert_eq!(curr_mac.map(|_| ()), Ok(()));

            let ncp_ver = driver.get_ncp_version().await;
            debug!("app_task: NCP Version: {:?}", ncp_ver);
            assert_eq!(ncp_ver.map(|_| ()), Ok(()));

            let network_types = driver.get_supported_network_types().await;
            debug!("app_task: Supported Network Types: {:?}", network_types);
            assert_eq!(
                network_types,
                Ok(vec![lowpan_driver_common::lowpan_fidl::NET_TYPE_THREAD_1_X.to_string()])
            );

            let curr_chan = driver.get_current_channel().await;
            debug!("app_task: Current Channel: {:?}", curr_chan);
            assert_eq!(curr_chan.map(|_| ()), Ok(()));

            let curr_rssi = driver.get_current_rssi().await;
            debug!("app_task: Current RSSI: {:?}", curr_rssi);
            assert_eq!(curr_rssi.map(|_| ()), Ok(()));

            let part_id = driver.get_partition_id().await;
            debug!("app_task: partition id: {:?}", part_id);
            assert_eq!(part_id.map(|_| ()), Ok(()));

            let thread_rloc16 = driver.get_thread_rloc16().await;
            debug!("app_task: thread_rloc16: {:?}", thread_rloc16);
            assert_eq!(thread_rloc16.map(|_| ()), Ok(()));

            let thread_router_id = driver.get_thread_router_id().await;
            debug!("app_task: thread_router_id: {:?}", thread_router_id);
            assert_eq!(thread_router_id.map(|_| ()), Ok(()));

            let thread_neighbor_table = driver.get_neighbor_table().await;
            debug!("app_task: thread_neighbor_table: {:?}", thread_neighbor_table);
            let _thread_neighbor_entry_vec = thread_neighbor_table.unwrap();

            debug!("app_task: Attempting a reset...");
            assert_eq!(driver.reset().await, Ok(()));
            debug!("app_task: Did reset!");

            debug!("app_task: Checking device state... (Should be Inactive) (1)");
            assert_eq!(
                driver
                    .watch_device_state()
                    .try_next()
                    .await
                    .expect("Error in device state stream")
                    .expect("Device state stream ended unexpectedly")
                    .connectivity_state
                    .expect("Connectivity state missing from device state"),
                ConnectivityState::Inactive
            );

            debug!("app_task: Setting identity...");
            assert_eq!(
                driver
                    .provision_network(ProvisioningParams {
                        identity: TEST_IDENTITY.clone(),
                        credential: Some(Box::new(TEST_CREDENTIAL.clone())),
                    })
                    .await,
                Ok(())
            );
            debug!("app_task: Did provision!");

            debug!("app_task: Checking device state... (Should be Ready)");
            assert_eq!(
                driver
                    .watch_device_state()
                    .try_next()
                    .await
                    .expect("Error in device state stream")
                    .expect("Device state stream ended unexpectedly")
                    .connectivity_state
                    .expect("Connectivity state missing from device state"),
                ConnectivityState::Ready
            );

            debug!("app_task: Checking identity...");
            let new_identity = identity_stream
                .try_next()
                .await
                .expect("Error in identity stream")
                .expect("Identity stream ended unexpectedly");
            assert_eq!(
                new_identity.raw_name.map(ot::NetworkName::try_from),
                TEST_IDENTITY.raw_name.clone().map(ot::NetworkName::try_from)
            );
            assert_eq!(new_identity.xpanid, TEST_IDENTITY.xpanid);
            assert_eq!(new_identity.panid, TEST_IDENTITY.panid);
            assert_eq!(new_identity.channel, TEST_IDENTITY.channel);
            assert_eq!(new_identity.net_type, TEST_IDENTITY.net_type);
            debug!("app_task: Identity is correct!");

            debug!("app_task: Checking credential...");
            assert_eq!(driver.get_credential().await, Ok(Some(TEST_CREDENTIAL.clone())));
            debug!("app_task: Credential is correct!");

            debug!("app_task: Setting enabled...");
            assert_eq!(driver.set_active(true).await, Ok(()));
            debug!("app_task: Did enable!");

            debug!("app_task: Checking on-mesh prefixes to make sure it is empty...");
            assert_eq!(driver.get_local_on_mesh_prefixes().await, Ok(vec![]));
            debug!("app_task: Is empty!");

            debug!("app_task: Adding an on-mesh prefix...");
            let on_mesh_prefix_subnet: lowpan_driver_common::lowpan_fidl::Ipv6Subnet = Subnet {
                addr: std::net::Ipv6Addr::from_str("2001:DB8::").unwrap(),
                prefix_len: 64,
            }
            .into();
            let x = lowpan_driver_common::lowpan_fidl::OnMeshPrefix {
                subnet: Some(on_mesh_prefix_subnet),
                slaac_preferred: Some(true),
                slaac_valid: Some(true),
                ..Default::default()
            };
            assert_eq!(driver.register_on_mesh_prefix(x.clone()).await, Ok(()));
            debug!("app_task: Registered!");

            debug!("app_task: Checking on-mesh prefixes...");
            assert_eq!(
                driver
                    .get_local_on_mesh_prefixes()
                    .map(|x| x.context("get_local_on_mesh_prefixes"))
                    .and_then(|x| futures::future::ready(
                        x.first().ok_or(format_err!("on-mesh-prefixes is empty")).map(|x| x.subnet)
                    ))
                    .await
                    .unwrap(),
                x.subnet
            );
            debug!("app_task: Populated!");

            debug!("app_task: Removing an on-mesh prefix...");
            assert_eq!(driver.unregister_on_mesh_prefix(on_mesh_prefix_subnet).await, Ok(()));
            debug!("app_task: Unregistered!");

            debug!("app_task: Checking on-mesh prefixes to make sure it is empty...");
            assert_eq!(driver.get_local_on_mesh_prefixes().await, Ok(vec![]));
            debug!("app_task: Is empty!");

            debug!("app_task: Checking device state... (Should be Attaching)");
            assert_eq!(
                device_state_stream
                    .try_next()
                    .await
                    .expect("Error in device state stream")
                    .expect("Device state stream ended unexpectedly")
                    .connectivity_state
                    .unwrap(),
                ConnectivityState::Attaching
            );

            debug!("app_task: Setting disabled...");
            assert_eq!(driver.set_active(false).await, Ok(()));
            debug!("app_task: Did disable!");

            debug!("app_task: Checking device state... (Should be Ready)");
            assert_eq!(
                device_state_stream
                    .try_next()
                    .await
                    .expect("Error in device state stream")
                    .expect("Device state stream ended unexpectedly")
                    .connectivity_state
                    .unwrap(),
                ConnectivityState::Ready
            );

            debug!("app_task: Leaving network...");
            assert_eq!(driver.leave_network().await, Ok(()));
            debug!("app_task: Did leave!");

            debug!("app_task: Checking device state... (Should be Inactive)");
            assert_eq!(
                device_state_stream.try_next().await.unwrap().unwrap().connectivity_state.unwrap(),
                ConnectivityState::Inactive
            );

            debug!("app_task: Setting enabled...");
            assert_eq!(driver.set_active(true).await, Ok(()));
            debug!("app_task: Did enable!");

            debug!("app_task: Checking device state... (Should be Offline)");
            assert_eq!(
                device_state_stream.try_next().await.unwrap().unwrap().connectivity_state.unwrap(),
                ConnectivityState::Offline
            );

            debug!("app_task: Setting disabled...");
            assert_eq!(driver.set_active(false).await, Ok(()));
            debug!("app_task: Did disable!");

            debug!("app_task: Checking device state... (Should be Inactive) (2)");
            assert_eq!(
                device_state_stream.try_next().await.unwrap().unwrap().connectivity_state.unwrap(),
                ConnectivityState::Inactive
            );

            debug!("app_task: Finished Iteration {}", i);
        }
    })
    .await;
}

// Tests for the host-to-Thread trust boundary (https://fxbug.dev/521638028).
//
// Packets that netstack writes to the Thread TUN interface may have been forwarded
// from the untrusted infrastructure link, so OpenThread must treat them as
// `OT_MESSAGE_ORIGIN_HOST_UNTRUSTED`. These tests send such packets through the
// same `ip6_send_data` helper, with the same `NETSTACK_PACKET_ORIGIN`, used by
// `on_netstack_packet_for_thread` and check that OpenThread receives them with
// that origin.

/// Default hop limit used for the synthesized IPv6 packets.
const TEST_HOP_LIMIT: u8 = 64;

/// IPv6 next-header value for an encapsulated IPv6 packet (IPv6-in-IPv6).
const IPV6_IN_IPV6_NEXT_HEADER: u8 = 41;

/// UDP port used by the Thread Management Framework (TMF).
const TMF_UDP_PORT: NonZeroU16 = NonZeroU16::new(61631).unwrap();

/// Arbitrary UDP port that is not the TMF port.
const NON_TMF_UDP_PORT: NonZeroU16 = NonZeroU16::new(5683).unwrap();

/// Payload carried by the synthesized UDP datagrams.
const UDP_TEST_PAYLOAD: [u8; 4] = [0; 4];

/// Address of a host on the infrastructure (Wi-Fi/Ethernet) link.
const LAN_HOST_ADDR: net_types::ip::Ipv6Addr = net_declare::net_ip_v6!("2001:db8:1::1");

/// Off-mesh-routable style address of a remote Thread node.
const REMOTE_NODE_ADDR: net_types::ip::Ipv6Addr = net_declare::net_ip_v6!("2001:db8:2::1");

/// Link-local address used as the inner source of an encapsulated TMF request.
const INNER_SRC_LINK_LOCAL_ADDR: net_types::ip::Ipv6Addr = net_declare::net_ip_v6!("fe80::1");

/// Link-local address of a Thread neighbor.
const NEIGHBOR_LINK_LOCAL_ADDR: net_types::ip::Ipv6Addr = net_declare::net_ip_v6!("fe80::2");

/// Builds an IPv6 packet from `src` to `dst` whose payload is `body`, where
/// `proto` identifies the type of `body`.
fn build_ipv6_packet(
    src: net_types::ip::Ipv6Addr,
    dst: net_types::ip::Ipv6Addr,
    proto: Ipv6Proto,
    body: &[u8],
) -> Vec<u8> {
    body.into_serializer()
        .wrap_in(Ipv6PacketBuilder::new(src, dst, TEST_HOP_LIMIT, proto))
        .serialize_vec_outer(&mut NoOpSerializationContext)
        .expect("failed to serialize IPv6 packet")
        .as_ref()
        .to_vec()
}

/// Builds an IPv6 packet from `src` to `dst` carrying a UDP datagram that uses
/// `port` as both its source and destination port.
fn build_udp_packet(
    src: net_types::ip::Ipv6Addr,
    dst: net_types::ip::Ipv6Addr,
    port: NonZeroU16,
) -> Vec<u8> {
    UDP_TEST_PAYLOAD
        .into_serializer()
        .wrap_in(UdpPacketBuilder::new(src, dst, Some(port), port))
        .wrap_in(Ipv6PacketBuilder::new(src, dst, TEST_HOP_LIMIT, Ipv6Proto::Proto(IpProto::Udp)))
        .serialize_vec_outer(&mut NoOpSerializationContext)
        .expect("failed to serialize UDP packet")
        .as_ref()
        .to_vec()
}

/// Runs `fun` with an owned OpenThread instance backed by the fake spinel RCP.
///
/// Unlike `test_harness`, this does not start the driver loop. `fun` hands the
/// instance back so that it is finalized after OpenThread logging is turned off.
fn with_ot_instance_box(fun: impl FnOnce(OtInstanceBox) -> OtInstanceBox) {
    // OpenThread is a singleton, so only one instance may exist at a time.
    let _singleton_lock = TEST_HARNESS_SINGLETON_LOCK.lock();

    let (sink, stream, ncp_task) = new_fake_spinel_pair();

    // The fake RCP must be serviced on a dedicated background thread while the
    // instance is created and used.
    let _ncp = BackgroundNcp::spawn(ncp_task);

    let instance = ot::Instance::new(Platform::build().init(move || (sink, stream)));
    ot::set_logging_level(ot::LogLevel::Crit);

    let _instance = fun(instance);

    ot::set_logging_level(ot::LogLevel::None);

    // `_instance` is dropped before `_ncp`, because locals drop in reverse
    // declaration order.
}

/// Runs `fun` against a real OpenThread instance backed by the fake spinel RCP.
///
/// Unlike `test_harness`, this does not start the driver. Tests use it to call
/// `ot::Instance` methods directly.
fn with_ot_instance(fun: impl FnOnce(&ot::Instance)) {
    with_ot_instance_box(|instance| {
        fun(&instance);
        instance
    });
}

/// Builds an IPv6-in-IPv6 packet from a host on the infrastructure link to a
/// remote Thread node. The inner packet is a TMF request with link-local
/// addresses, which a Thread node accepts once it removes the outer header.
fn build_tunneled_tmf_packet() -> Vec<u8> {
    let inner_packet =
        build_udp_packet(INNER_SRC_LINK_LOCAL_ADDR, NEIGHBOR_LINK_LOCAL_ADDR, TMF_UDP_PORT);
    build_ipv6_packet(
        LAN_HOST_ADDR,
        REMOTE_NODE_ADDR,
        Ipv6Proto::from(IPV6_IN_IPV6_NEXT_HEADER),
        &inner_packet,
    )
}

/// A host packet that encapsulates another IPv6 packet (IPv6-in-IPv6) must be
/// dropped. Otherwise a host on the infrastructure link can tunnel a TMF request
/// with link-local addresses through the Border Router to a remote Thread node.
///
/// OpenThread only applies this check to untrusted host packets, so the same
/// packet sent with the trusted host origin is not dropped by it.
#[fuchsia::test(threads = 10)]
async fn test_host_ip6_in_ip6_packet_is_dropped() {
    let packet = build_tunneled_tmf_packet();

    with_ot_instance(|instance| {
        assert_matches!(
            instance.ip6_send_data(&packet, ot::message::Origin::HostTrusted),
            Err(ot::Error::NoRoute)
        );
        assert_matches!(
            instance.ip6_send_data(&packet, NETSTACK_PACKET_ORIGIN),
            Err(ot::Error::MessageDropped)
        );
    });
}

/// `ip6_send_data_direct` is also a host-to-Thread entry point, so it must drop
/// IPv6-in-IPv6 packets too.
#[fuchsia::test(threads = 10)]
async fn test_host_ip6_in_ip6_packet_sent_direct_is_dropped() {
    let packet = build_tunneled_tmf_packet();

    with_ot_instance(|instance| {
        assert_matches!(
            instance.ip6_send_data_direct(&packet, NETSTACK_PACKET_ORIGIN),
            Err(ot::Error::MessageDropped)
        );
    });
}

/// The send helpers must refuse to tag host data as coming from the Thread
/// network interface, since that would bypass OpenThread's host-origin checks.
#[fuchsia::test(threads = 10)]
async fn test_host_send_data_rejects_thread_netif_origin() {
    let packet = build_udp_packet(LAN_HOST_ADDR, NEIGHBOR_LINK_LOCAL_ADDR, NON_TMF_UDP_PORT);

    with_ot_instance(|instance| {
        let origin = ot::message::Origin::ThreadNetif;
        assert_matches!(instance.ip6_send_data(&packet, origin), Err(ot::Error::InvalidArgs));
        assert_matches!(
            instance.ip6_send_data_direct(&packet, origin),
            Err(ot::Error::InvalidArgs)
        );
        assert_matches!(
            instance.nat64_send_data_slice(&[0x45u8; 20], origin),
            Err(ot::Error::InvalidArgs)
        );
    });
}

/// `ip6_send` and `nat64_send` must reject a message tagged as coming from the
/// Thread network interface and free it rather than leak it.
#[fuchsia::test(threads = 10)]
async fn test_host_send_rejects_thread_netif_message_without_leaking() {
    let packet = build_udp_packet(LAN_HOST_ADDR, NEIGHBOR_LINK_LOCAL_ADDR, NON_TMF_UDP_PORT);

    with_ot_instance(|instance| {
        let free_buffers_before = instance.get_buffer_info().0.mFreeBuffers;

        let mut msg = ot::Message::ip6_new_from_bytes(instance, &packet, None)
            .expect("failed to allocate IPv6 message");
        msg.set_origin(ot::message::Origin::ThreadNetif);
        assert_matches!(instance.ip6_send(msg), Err(ot::Error::InvalidArgs));
        assert_eq!(instance.get_buffer_info().0.mFreeBuffers, free_buffers_before);

        let mut msg =
            ot::Message::ip4_new(instance, None).expect("failed to allocate IPv4 message");
        msg.set_origin(ot::message::Origin::ThreadNetif);
        assert_matches!(instance.nat64_send(msg), Err(ot::Error::InvalidArgs));
        assert_eq!(instance.get_buffer_info().0.mFreeBuffers, free_buffers_before);
    });
}

#[fuchsia::test(threads = 10)]
async fn test_trel_counters_available_after_trel_disabled() {
    with_ot_instance(|instance| {
        instance.trel_set_enabled(true);
        instance.trel_set_enabled(false);
        assert_eq!(instance.trel_get_counters(), ot::TrelCounters::default());
    });
}

/// Verifies that `setup_border_agent_ephemeral_key_callback` captures each
/// `BorderAgentEphemeralKeyState` at the time the OpenThread callback fires, and
/// that `handle_epskc_state_changed` forwards those captured states rather than
/// re-querying OpenThread later (which would miss intermediate transitions).
#[fuchsia::test(threads = 10)]
async fn test_epskc_callback_captures_intermediate_states_before_async_handling() {
    use lowpan_driver_common::lowpan_fidl::EphemeralKeyState;
    use openthread::ot::{BorderAgent as _, BorderAgentEphemeralKeyState, Tasklets as _};

    let _singleton_lock = TEST_HARNESS_SINGLETON_LOCK.lock();

    let (sink, stream, ncp_task) = new_fake_spinel_pair();
    let _ncp = BackgroundNcp::spawn(ncp_task);

    let instance = ot::Instance::new(Platform::build().init(move || (sink, stream)));
    ot::set_logging_level(ot::LogLevel::Crit);

    let (sender, _receiver) = mpsc::channel(100);
    let (border_agent_sender, _border_agent_receiver) = mpsc::channel(10);
    let driver = OtDriver::new(
        instance,
        DummyNetworkInterface::default(),
        DummyBackboneInterface::default(),
        ProductMetadata::default(),
        sender,
        border_agent_sender,
        DriverOptions { channel_monitor: true, link_mode: ROUTER_LINK_MODE },
    );

    driver.driver_state.lock().setup_border_agent_ephemeral_key_callback();

    let mut state_stream = driver.watch_ephemeral_key_state();

    // 1. Initial state is Stopped (ePSKc is enabled by default in Fuchsia's OpenThread config).
    assert_matches!(state_stream.next().now_or_never(), Some(Some(Ok(EphemeralKeyState::Stopped))));

    // 2. Trigger multiple OpenThread ePSKc state transitions and process their
    // callback tasklets BEFORE `handle_epskc_state_changed` runs:
    // Stopped -> Disabled -> Stopped -> Disabled -> Stopped, plus simulated
    // Started -> Connected -> Accepted -> Stopped while OpenThread's live state remains `Stopped`.
    {
        let driver_state = driver.driver_state.lock();
        driver_state.ot_instance.border_agent_ephemeral_key_set_enabled(false);
        driver_state.ot_instance.process();

        driver_state.ot_instance.border_agent_ephemeral_key_set_enabled(true);
        driver_state.ot_instance.process();

        driver_state.ot_instance.border_agent_ephemeral_key_set_enabled(false);
        driver_state.ot_instance.process();

        driver_state.ot_instance.border_agent_ephemeral_key_set_enabled(true);
        driver_state.ot_instance.process();

        // Simulate rapid session transitions queued before `handle_epskc_state_changed` runs,
        // while OpenThread's current state is already back at `Stopped`.
        driver_state.epskc.trigger_service_update(BorderAgentEphemeralKeyState::Started);
        driver_state.epskc.trigger_service_update(BorderAgentEphemeralKeyState::Connected);
        driver_state.epskc.trigger_service_update(BorderAgentEphemeralKeyState::Accepted);
        driver_state.epskc.trigger_service_update(BorderAgentEphemeralKeyState::Stopped);

        assert_eq!(
            driver_state.ot_instance.border_agent_ephemeral_key_get_state(),
            BorderAgentEphemeralKeyState::Stopped
        );
    }

    // 3. Now process all queued callback notifications via `handle_epskc_state_changed`,
    // just as `epskc_state_change_stream` does in `main_loop_stream`.
    let mut update_receiver =
        driver.driver_state.lock().epskc.update_receiver.lock().take().unwrap();
    while let Ok(state) = update_receiver.try_recv() {
        driver.handle_epskc_state_changed(state).now_or_never().unwrap();
    }

    // 4. Every intermediate state captured at callback time must be delivered in FIFO order,
    // even though OpenThread's live state was `Stopped` when `handle_epskc_state_changed` ran.
    for expected in [
        EphemeralKeyState::Disabled,
        EphemeralKeyState::Stopped,
        EphemeralKeyState::Disabled,
        EphemeralKeyState::Stopped,
        EphemeralKeyState::Started,
        EphemeralKeyState::Connected,
        EphemeralKeyState::Accepted,
        EphemeralKeyState::Stopped,
    ] {
        assert_eq!(
            state_stream.next().now_or_never().flatten().transpose().unwrap(),
            Some(expected)
        );
    }
    assert!(state_stream.next().now_or_never().is_none());

    ot::set_logging_level(ot::LogLevel::None);
}

/// Runs `fun` against an `OtDriver` backed by the fake spinel RCP and dummy
/// network interfaces without starting the driver main loop.
fn with_ot_driver(
    fun: impl FnOnce(&OtDriver<OtInstanceBox, DummyNetworkInterface, DummyBackboneInterface>),
) {
    let _singleton_lock = TEST_HARNESS_SINGLETON_LOCK.lock();
    let (sink, stream, ncp_task) = new_fake_spinel_pair();
    let _ncp = BackgroundNcp::spawn(ncp_task);

    let instance = ot::Instance::new(Platform::build().init(move || (sink, stream)));
    ot::set_logging_level(ot::LogLevel::Crit);

    let (sender, _receiver) = mpsc::channel(100);
    let (border_agent_sender, _border_agent_receiver) = mpsc::channel(10);
    let driver = OtDriver::new(
        instance,
        DummyNetworkInterface::default(),
        DummyBackboneInterface::default(),
        ProductMetadata::default(),
        sender,
        border_agent_sender,
        DriverOptions { channel_monitor: true, link_mode: ROUTER_LINK_MODE },
    );

    fun(&driver);

    ot::set_logging_level(ot::LogLevel::None);
}

#[fuchsia::test(threads = 10)]
async fn test_on_ot_ip6_address_info_adds_preferred_mesh_local_address() {
    use openthread::ot::OtCastable as _;
    use openthread::otsys::otIp6AddressInfo;

    with_ot_driver(|driver| {
        let addr =
            ot::Ip6Address::new(0xfdaa, 0xbbbb, 0xcccc, 0xdddd, 0x4a7e, 0x91c3, 0x0b58, 0xf201);
        let mut raw = otIp6AddressInfo {
            mAddress: addr.as_ot_ptr(),
            mPrefixLength: 64,
            ..Default::default()
        };
        raw.set_mScope(ot::Scope::REALM_LOCAL.0);
        raw.set_mPreferred(true);
        raw.set_mMeshLocal(true);
        raw.set_mIsLocator(false);

        let info = *ot::Ip6AddressInfo::ref_from_ot_ref(&raw);
        assert!(info.is_preferred());
        assert!(info.is_mesh_local());
        assert!(!info.is_locator());

        driver.on_ot_ip6_address_info(info, true);

        assert_eq!(
            driver.net_if.take_added_addresses(),
            vec![AddedAddress {
                subnet: Subnet { addr, prefix_len: 64 },
                preference: AddressPreference::Preferred,
            }]
        );
    });
}

#[fuchsia::test(threads = 10)]
async fn test_on_ot_ip6_address_info_adds_deprecated_address() {
    use openthread::ot::OtCastable as _;
    use openthread::otsys::otIp6AddressInfo;

    with_ot_driver(|driver| {
        let addr =
            ot::Ip6Address::new(0xfd01, 0x1111, 0x2222, 0x3333, 0x1234, 0x5678, 0x9abc, 0xdef0);
        let mut raw = otIp6AddressInfo {
            mAddress: addr.as_ot_ptr(),
            mPrefixLength: 64,
            ..Default::default()
        };
        raw.set_mScope(ot::Scope::GLOBAL.0);
        raw.set_mPreferred(false);
        raw.set_mMeshLocal(false);
        raw.set_mIsLocator(false);

        let info = *ot::Ip6AddressInfo::ref_from_ot_ref(&raw);
        assert!(!info.is_preferred());
        assert!(!info.is_mesh_local());
        assert!(!info.is_locator());

        driver.on_ot_ip6_address_info(info, true);

        assert_eq!(
            driver.net_if.take_added_addresses(),
            vec![AddedAddress {
                subnet: Subnet { addr, prefix_len: 64 },
                preference: AddressPreference::Deprecated,
            }]
        );
    });
}

#[fuchsia::test(threads = 10)]
async fn test_on_ot_ip6_address_info_skips_locator_address() {
    use openthread::ot::OtCastable as _;
    use openthread::otsys::otIp6AddressInfo;

    with_ot_driver(|driver| {
        let addr = ot::Ip6Address::new(0xfdaa, 0xbbbb, 0xcccc, 0xdddd, 0x0, 0xff, 0xfe00, 0xfc00);
        let mut raw = otIp6AddressInfo {
            mAddress: addr.as_ot_ptr(),
            mPrefixLength: 64,
            ..Default::default()
        };
        raw.set_mScope(ot::Scope::REALM_LOCAL.0);
        raw.set_mPreferred(true);
        raw.set_mMeshLocal(true);
        raw.set_mIsLocator(true);

        let info = *ot::Ip6AddressInfo::ref_from_ot_ref(&raw);
        assert!(info.is_locator());

        driver.on_ot_ip6_address_info(info, true);
        driver.on_ot_ip6_address_info(info, false);

        assert_eq!(driver.net_if.take_added_addresses(), Vec::new());
        assert_eq!(driver.net_if.take_removed_addresses(), Vec::new());
    });
}

#[fuchsia::test(threads = 10)]
async fn test_set_ip6_enabled_honors_channel_monitor_option() {
    with_ot_instance_box(|instance| {
        let net_if_id = std::num::NonZeroU64::new(1).unwrap();

        // Configured off: bringing up IPv6 disables the auto-started channel monitor.
        let options = DriverOptions { channel_monitor: false, link_mode: ROUTER_LINK_MODE };
        let state = DriverState::new(instance, net_if_id, None, options);
        state.set_ip6_enabled(true).expect("set_ip6_enabled(true)");
        assert!(!state.ot_instance.channel_monitor_is_enabled());
        // Calling again while already up is a no-op.
        state.set_ip6_enabled(true).expect("repeat set_ip6_enabled(true)");
        assert!(!state.ot_instance.channel_monitor_is_enabled());
        state.set_ip6_enabled(false).expect("set_ip6_enabled(false)");

        // Enabled (the CML default): bringing up IPv6 leaves the channel monitor running.
        let state = DriverState::new(
            state.ot_instance,
            net_if_id,
            None,
            DriverOptions { channel_monitor: true, link_mode: ROUTER_LINK_MODE },
        );
        state.set_ip6_enabled(true).expect("set_ip6_enabled(true)");
        assert!(state.ot_instance.channel_monitor_is_enabled());
        state.set_ip6_enabled(false).expect("set_ip6_enabled(false)");
        state.ot_instance
    });
}

#[fuchsia::test]
fn test_link_mode_from_str() {
    use ot::LinkModeConfig;

    for (input, expected) in [
        (
            "rdn",
            LinkModeConfig::RX_ON_WHEN_IDLE | LinkModeConfig::IS_FTD | LinkModeConfig::NETWORK_DATA,
        ),
        (
            "ndr",
            LinkModeConfig::RX_ON_WHEN_IDLE | LinkModeConfig::IS_FTD | LinkModeConfig::NETWORK_DATA,
        ),
        ("rd", LinkModeConfig::RX_ON_WHEN_IDLE | LinkModeConfig::IS_FTD),
        ("rn", LinkModeConfig::RX_ON_WHEN_IDLE | LinkModeConfig::NETWORK_DATA),
        ("r", LinkModeConfig::RX_ON_WHEN_IDLE),
        ("n", LinkModeConfig::NETWORK_DATA),
        ("-", LinkModeConfig::empty()),
    ] {
        assert_eq!(
            input.parse::<LinkMode>().map(LinkModeConfig::from),
            Ok(expected),
            "input: {input:?}"
        );
    }

    for (input, expected) in [
        ("", InvalidLinkMode::Empty),
        ("x", InvalidLinkMode::UnknownFlag('x')),
        ("R", InvalidLinkMode::UnknownFlag('R')),
        ("-r", InvalidLinkMode::UnknownFlag('-')),
        ("r-", InvalidLinkMode::UnknownFlag('-')),
        ("rr", InvalidLinkMode::RepeatedFlag('r')),
        ("rnn", InvalidLinkMode::RepeatedFlag('n')),
        ("d", InvalidLinkMode::FtdWithoutRxOn),
        ("dn", InvalidLinkMode::FtdWithoutRxOn),
    ] {
        assert_eq!(input.parse::<LinkMode>(), Err(expected), "input: {input:?}");
    }
}

/// A non-default link mode (`rn`): a rx-on-when-idle Minimal Thread Device with full Network Data.
const END_DEVICE_LINK_MODE: LinkMode =
    LinkMode(ot::LinkModeConfig::RX_ON_WHEN_IDLE.union(ot::LinkModeConfig::NETWORK_DATA));

/// `init_ot` applies the configured link mode over the mode OpenThread restored from its
/// settings, such as one set earlier with `ot-ctl mode`. `main()` builds a new driver with the
/// same options after every reset, so this also covers `ot-ctl reset` and `ot-ctl factoryreset`.
#[fuchsia::test(threads = 10)]
async fn test_init_ot_overrides_persisted_link_mode() {
    let _singleton_lock = TEST_HARNESS_SINGLETON_LOCK.lock();

    let (sink, stream, ncp_task) = new_fake_spinel_pair();
    let _ncp = BackgroundNcp::spawn(ncp_task);

    let instance = ot::Instance::new(Platform::build().init(move || (sink, stream)));
    ot::set_logging_level(ot::LogLevel::Crit);

    // Stands in for the mode `Mle::Restore` reads back when the instance starts.
    let persisted = ot::LinkModeConfig::RX_ON_WHEN_IDLE;
    instance.set_link_mode(persisted).expect("set_link_mode");

    let (sender, _receiver) = mpsc::channel(10);
    let (border_agent_sender, _border_agent_receiver) = mpsc::channel(10);
    let driver = OtDriver::new(
        instance,
        DummyNetworkInterface::default(),
        DummyBackboneInterface::default(),
        ProductMetadata::default(),
        sender,
        border_agent_sender,
        DriverOptions { channel_monitor: true, link_mode: END_DEVICE_LINK_MODE },
    );
    // `init_ot` starts the multicast routing manager, which opens a socket that the test realm
    // doesn't allow. Production runs without one when there is no backbone interface.
    driver.driver_state.lock().multicast_routing_manager = None;
    // Building the driver leaves the mode alone; `init_ot` applies the configured one.
    assert_eq!(driver.driver_state.lock().ot_instance.get_link_mode(), persisted);

    driver.init_ot();

    assert_eq!(driver.driver_state.lock().ot_instance.get_link_mode(), END_DEVICE_LINK_MODE.into());

    // Silence the errors OpenThread logs while it shuts down. `driver` still owns the instance
    // here, and drops before `_ncp`.
    ot::set_logging_level(ot::LogLevel::None);
}

/// The driver reports no favored prefixes until border routing runs, including the `::/0` on-link
/// prefix and the local NAT64 prefix that OpenThread reports before then.
#[fuchsia::test(threads = 10)]
async fn test_get_border_routing_favored_prefixes() {
    let _singleton_lock = TEST_HARNESS_SINGLETON_LOCK.lock();

    let (sink, stream, ncp_task) = new_fake_spinel_pair();
    let _ncp = BackgroundNcp::spawn(ncp_task);

    let instance = ot::Instance::new(Platform::build().init(move || (sink, stream)));
    ot::set_logging_level(ot::LogLevel::Crit);

    let (sender, _receiver) = mpsc::channel(10);
    let (border_agent_sender, _border_agent_receiver) = mpsc::channel(10);
    let driver = OtDriver::new(
        instance,
        DummyNetworkInterface::default(),
        DummyBackboneInterface::default(),
        ProductMetadata::default(),
        sender,
        border_agent_sender,
        DriverOptions { channel_monitor: false, link_mode: ROUTER_LINK_MODE },
    );
    // `get_border_routing_favored_prefixes` only reads OpenThread's state, so it's ready at once.
    let favored_prefixes = || {
        driver
            .get_border_routing_favored_prefixes()
            .now_or_never()
            .expect("get_border_routing_favored_prefixes is ready")
            .expect("get_border_routing_favored_prefixes")
    };

    // Before border routing is initialized (e.g. non-Border-Router node): all raw wrappers return
    // `None` and the driver reports no prefixes.
    {
        let state = driver.driver_state.lock();
        assert_eq!(state.ot_instance.border_routing_get_favored_omr_prefix(), None);
        assert_eq!(state.ot_instance.border_routing_get_favored_on_link_prefix(), None);
        assert_eq!(state.ot_instance.border_routing_get_favored_nat64_prefix(), None);
    }
    assert_eq!(favored_prefixes(), BorderRoutingFavoredPrefixes::default());

    // Initialize border routing while detached (`Nat64State::NotRunning`):
    // - OpenThread returns `::/0` with `OT_ERROR_NONE` for favored on-link, which
    //   `openthread_rust` must decode to `None`.
    // - OpenThread returns the local /96 NAT64 prefix at `Low` preference, which
    //   `openthread_rust` exposes, while the driver omits it until border routing is running
    //   (`Idle`/`Active`).
    const TEST_INFRA_IF_INDEX: u32 = 1;
    const LOCAL_NAT64_PREFIX_LEN: u8 = 96;
    {
        let state = driver.driver_state.lock();
        state
            .ot_instance
            .border_routing_init(TEST_INFRA_IF_INDEX, true)
            .expect("border_routing_init");
        state
            .ot_instance
            .border_routing_set_enabled(true)
            .expect("border_routing_set_enabled(true)");
        state.ot_instance.nat64_set_enabled(true);
        assert_eq!(state.ot_instance.border_routing_get_favored_omr_prefix(), None);
        assert_eq!(state.ot_instance.border_routing_get_favored_on_link_prefix(), None);
        let raw_nat64 = state
            .ot_instance
            .border_routing_get_favored_nat64_prefix()
            .expect("raw favored nat64 prefix");
        assert_eq!(raw_nat64.prefix.prefix_len(), LOCAL_NAT64_PREFIX_LEN);
        assert_eq!(raw_nat64.preference, ot::RoutePreference::Low);
        assert_eq!(state.ot_instance.nat64_get_prefix_manager_state(), ot::Nat64State::NotRunning);
    }
    assert_eq!(favored_prefixes(), BorderRoutingFavoredPrefixes::default());

    // Silence the errors OpenThread logs while it shuts down. `driver` still owns the instance
    // here, and drops before `_ncp`.
    ot::set_logging_level(ot::LogLevel::None);
}

#[fuchsia::test(threads = 10)]
async fn test_init_ot_enables_unicast_icmp6_echo_and_receive_filter() {
    with_ot_driver(|driver| {
        // `init_ot` starts the multicast routing manager, which opens a socket that the test realm
        // doesn't allow. Production runs without one when there is no backbone interface.
        driver.driver_state.lock().multicast_routing_manager = None;

        driver.init_ot();

        let driver_state = driver.driver_state.lock();
        assert!(driver_state.ot_instance.ip6_is_receive_filter_enabled());
        assert_eq!(
            driver_state.ot_instance.icmp6_get_echo_mode(),
            ot::Icmp6EchoMode::HandleUnicastOnly
        );
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_server_enable_and_lease_config() {
    with_ot_driver(|driver| {
        driver
            .set_srp_server_enabled(true)
            .now_or_never()
            .expect("set_srp_server_enabled is ready")
            .expect("enable SRP server");
        let enabled_telemetry = driver
            .get_telemetry()
            .now_or_never()
            .expect("get_telemetry is ready")
            .expect("get_telemetry");
        assert_eq!(
            enabled_telemetry.srp_server_info.expect("srp_server_info present").state,
            Some(SrpServerState::Stopped),
        );

        driver
            .set_srp_server_enabled(false)
            .now_or_never()
            .expect("set_srp_server_enabled is ready")
            .expect("disable SRP server");
        let disabled_telemetry = driver
            .get_telemetry()
            .now_or_never()
            .expect("get_telemetry is ready")
            .expect("get_telemetry");
        assert_eq!(
            disabled_telemetry.srp_server_info.expect("srp_server_info present").state,
            Some(SrpServerState::Disabled),
        );

        driver
            .set_srp_server_lease_config(DeviceTestSetSrpServerLeaseConfigRequest {
                min_lease_secs: 4,
                max_lease_secs: 10,
                min_key_lease_secs: 10,
                max_key_lease_secs: 20,
            })
            .now_or_never()
            .expect("set_srp_server_lease_config is ready")
            .expect("valid lease config accepted");

        let invalid = driver
            .set_srp_server_lease_config(DeviceTestSetSrpServerLeaseConfigRequest {
                min_lease_secs: 20,
                max_lease_secs: 10,
                min_key_lease_secs: 10,
                max_key_lease_secs: 20,
            })
            .now_or_never()
            .expect("set_srp_server_lease_config is ready");
        assert_eq!(invalid, Err(ZxStatus::INVALID_ARGS));
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_client_clear_service_reuses_buffer_pool() {
    use openthread::ot::SrpClient as _;
    use std::ffi::CString;

    const MAX_PROBE_ENTRIES: usize = 128;

    with_ot_driver(|driver| {
        let driver_state = driver.driver_state.lock();
        let ot = &driver_state.ot_instance;
        let host = c"ot-pool-host";
        let service = c"_test._udp";
        let addr = ot::Ip6Address::new(0xfd00, 0, 0, 0, 0, 0, 0, 1);
        ot.srp_client_set_host(host, &[addr]).expect("SRP client host is accepted");

        let mut capacity = None;
        for idx in 0..MAX_PROBE_ENTRIES {
            let instance = CString::new(format!("svc{idx}")).expect("instance name has no NUL");
            let port = 12340 + u16::try_from(idx).expect("service index fits in u16");
            match ot.srp_client_add_service(&instance, service, &[], port) {
                Ok(()) => {}
                Err(ot::Error::NoBufs) => {
                    capacity = Some(idx);
                    break;
                }
                Err(err) => panic!("unexpected error filling pool at index {idx}: {err:?}"),
            }
        }
        let capacity = capacity.expect("SRP client service pool exhausts within probe limit");
        assert!(capacity > 0, "SRP client service pool has at least one entry");

        for idx in 0..capacity {
            let instance = CString::new(format!("svc{idx}")).expect("instance name has no NUL");
            ot.srp_client_clear_service(&instance, service)
                .expect("clearing queued SRP client service succeeds");
        }

        for idx in 0..(capacity + 2) {
            let instance = CString::new(format!("reuse{idx}")).expect("instance name has no NUL");
            let port = 12500 + u16::try_from(idx).expect("service index fits in u16");
            ot.srp_client_add_service(&instance, service, &[], port)
                .expect("re-adding SRP client service after clear succeeds");
            ot.srp_client_clear_service(&instance, service)
                .expect("clearing re-added SRP client service succeeds");
        }
        assert_eq!(ot.srp_client_get_services(), vec![]);
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_client_preserves_cli_callback() {
    use openthread::ot::{Cli as _, SrpClient as _};
    use std::ffi::CString;

    with_ot_driver(|driver| {
        let driver_state = driver.driver_state.lock();
        let ot = &driver_state.ot_instance;
        let output = Arc::new(Mutex::new(String::new()));
        let captured = Arc::clone(&output);
        ot.cli_init(move |line| {
            captured.lock().push_str(&line.to_string_lossy());
        });

        let enable_cmd =
            CString::new("srp client callback enable").expect("CLI command has no interior NUL");
        ot.cli_input_line(&enable_cmd);
        {
            let mut buf = output.lock();
            assert!(buf.contains("Done"), "expected Done enabling CLI callback, got: {buf:?}");
            buf.clear();
        }

        let addr = ot::Ip6Address::new(0xfd00, 0, 0, 0, 0, 0, 0, 1);
        ot.srp_client_set_host(c"ot-cli-host", &[addr]).expect("SRP client host is accepted");
        ot.srp_client_add_service(c"svc0", c"_test._udp", &[], 12345)
            .expect("SRP client service is accepted");
        ot.srp_client_remove_host_and_services(false, false)
            .expect("removing queued SRP client host succeeds");

        let buf = output.lock();
        assert!(
            buf.contains("SRP client callback - error:OK") && buf.contains("ot-cli-host"),
            "expected SRP client callback event in CLI output, got: {buf:?}"
        );
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_client_host_and_service_lifecycle() {
    with_ot_driver(|driver| {
        driver
            .set_srp_client_auto_start_mode(false)
            .now_or_never()
            .expect("set_srp_client_auto_start_mode is ready")
            .expect("disable SRP client auto-start succeeds");
        let disabled_state = driver
            .get_srp_client_state()
            .now_or_never()
            .expect("get_srp_client_state is ready")
            .expect("get SRP client state succeeds");
        assert_eq!(disabled_state.auto_start_enabled, Some(false));

        driver
            .set_srp_client_auto_start_mode(true)
            .now_or_never()
            .expect("set_srp_client_auto_start_mode is ready")
            .expect("enable SRP client auto-start succeeds");
        driver
            .set_srp_client_lease_config(DeviceTestSetSrpClientLeaseConfigRequest {
                lease_secs: Some(30),
                key_lease_secs: Some(60),
                ..Default::default()
            })
            .now_or_never()
            .expect("set_srp_client_lease_config is ready")
            .expect("set SRP client lease config");
        driver
            .set_srp_client_host(
                "ot-test-host".to_string(),
                vec![fidl_fuchsia_net::Ipv6Address {
                    addr: std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1).octets(),
                }],
            )
            .now_or_never()
            .expect("set_srp_client_host is ready")
            .expect("set SRP client host");
        driver
            .add_srp_client_service(DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("svc1".to_string()),
                service_name: Some("_test._udp".to_string()),
                subtypes: Some(vec!["_sub1".to_string(), "_sub2".to_string()]),
                port: Some(12345),
                ..Default::default()
            })
            .now_or_never()
            .expect("add_srp_client_service is ready")
            .expect("add SRP client service");

        let state = driver
            .get_srp_client_state()
            .now_or_never()
            .expect("get_srp_client_state is ready")
            .expect("get SRP client state");
        assert_eq!(state.auto_start_enabled, Some(true));
        assert_eq!(state.host_name.as_deref(), Some("ot-test-host"));
        assert_eq!(state.host_state, Some(SrpClientItemState::ToAdd));
        assert_eq!(
            state.services,
            Some(vec![SrpClientServiceInfo {
                instance_name: Some("svc1".to_string()),
                service_name: Some("_test._udp".to_string()),
                subtypes: Some(vec!["_sub1".to_string(), "_sub2".to_string()]),
                port: Some(12345),
                state: Some(SrpClientItemState::ToAdd),
                ..Default::default()
            }]),
        );

        driver
            .clear_srp_client_service("svc1".to_string(), "_test._udp".to_string())
            .now_or_never()
            .expect("clear_srp_client_service is ready")
            .expect("clear SRP client service");
        let after_clear = driver
            .get_srp_client_state()
            .now_or_never()
            .expect("get_srp_client_state is ready")
            .expect("get SRP client state after clear");
        assert_eq!(after_clear.services, Some(vec![]));

        driver
            .clear_srp_client_host_and_services()
            .now_or_never()
            .expect("clear_srp_client_host_and_services is ready")
            .expect("clear SRP client host and services");
        let after_host_clear = driver
            .get_srp_client_state()
            .now_or_never()
            .expect("get_srp_client_state is ready")
            .expect("get SRP client state after host clear");
        assert_eq!(after_host_clear.host_name, None);
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_client_stop_disables_auto_start_and_preserves_services() {
    with_ot_driver(|driver| {
        driver
            .set_srp_client_auto_start_mode(true)
            .now_or_never()
            .expect("set_srp_client_auto_start_mode is ready")
            .expect("enable auto-start");
        driver
            .set_srp_client_host(
                "ot-stop-host".to_string(),
                vec![fidl_fuchsia_net::Ipv6Address {
                    addr: std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 2).octets(),
                }],
            )
            .now_or_never()
            .expect("set_srp_client_host is ready")
            .expect("set host");
        driver
            .add_srp_client_service(DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("keepme".to_string()),
                service_name: Some("_keep._tcp".to_string()),
                port: Some(12346),
                ..Default::default()
            })
            .now_or_never()
            .expect("add_srp_client_service is ready")
            .expect("add service");

        driver
            .stop_srp_client()
            .now_or_never()
            .expect("stop_srp_client is ready")
            .expect("stop SRP client");

        let state = driver
            .get_srp_client_state()
            .now_or_never()
            .expect("get_srp_client_state is ready")
            .expect("get SRP client state");
        assert_eq!(state.running, Some(false));
        assert_eq!(state.auto_start_enabled, Some(false));
        assert_eq!(state.host_name.as_deref(), Some("ot-stop-host"));
        assert_eq!(state.services.expect("services present").len(), 1);
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_client_remove_service_and_host() {
    with_ot_driver(|driver| {
        driver
            .set_srp_client_host(
                "ot-remove-host".to_string(),
                vec![fidl_fuchsia_net::Ipv6Address {
                    addr: std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 3).octets(),
                }],
            )
            .now_or_never()
            .expect("set_srp_client_host is ready")
            .expect("set SRP client host succeeds");
        driver
            .add_srp_client_service(DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("svc1".to_string()),
                service_name: Some("_test._udp".to_string()),
                port: Some(12347),
                ..Default::default()
            })
            .now_or_never()
            .expect("add_srp_client_service is ready")
            .expect("add SRP client service succeeds");

        driver
            .remove_srp_client_service("svc1".to_string(), "_test._udp".to_string())
            .now_or_never()
            .expect("remove_srp_client_service is ready")
            .expect("remove SRP client service succeeds");
        let after_svc_remove = driver
            .get_srp_client_state()
            .now_or_never()
            .expect("get_srp_client_state is ready")
            .expect("get SRP client state succeeds");
        assert_eq!(
            after_svc_remove.services,
            Some(vec![SrpClientServiceInfo {
                instance_name: Some("svc1".to_string()),
                service_name: Some("_test._udp".to_string()),
                subtypes: Some(vec![]),
                port: Some(12347),
                state: Some(SrpClientItemState::ToRemove),
                ..Default::default()
            }]),
        );

        driver
            .add_srp_client_service(DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("svc2".to_string()),
                service_name: Some("_test._udp".to_string()),
                port: Some(12348),
                ..Default::default()
            })
            .now_or_never()
            .expect("add_srp_client_service is ready")
            .expect("add second SRP client service succeeds");

        driver
            .remove_srp_client_host_and_services(false)
            .now_or_never()
            .expect("remove_srp_client_host_and_services is ready")
            .expect("remove SRP client host succeeds");
        let after_host_remove = driver
            .get_srp_client_state()
            .now_or_never()
            .expect("get_srp_client_state is ready")
            .expect("get SRP client state succeeds");
        assert_eq!(after_host_remove.host_name, None);
        assert_eq!(after_host_remove.host_state, Some(SrpClientItemState::Removed));
        let mut services = after_host_remove.services.expect("services present");
        services.sort_by(|a, b| a.instance_name.cmp(&b.instance_name));
        assert_eq!(
            services,
            vec![
                SrpClientServiceInfo {
                    instance_name: Some("svc1".to_string()),
                    service_name: Some("_test._udp".to_string()),
                    subtypes: Some(vec![]),
                    port: Some(12347),
                    state: Some(SrpClientItemState::ToRemove),
                    ..Default::default()
                },
                SrpClientServiceInfo {
                    instance_name: Some("svc2".to_string()),
                    service_name: Some("_test._udp".to_string()),
                    subtypes: Some(vec![]),
                    port: Some(12348),
                    state: Some(SrpClientItemState::ToRemove),
                    ..Default::default()
                },
            ],
        );

        let second_remove = driver
            .remove_srp_client_host_and_services(false)
            .now_or_never()
            .expect("remove_srp_client_host_and_services is ready");
        assert_eq!(second_remove, Err(ZxStatus::NOT_FOUND));
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_client_validation_and_duplicate_errors() {
    with_ot_driver(|driver| {
        let empty_addrs = driver
            .set_srp_client_host("rejected-host".to_string(), vec![])
            .now_or_never()
            .expect("set_srp_client_host is ready");
        assert_eq!(empty_addrs, Err(ZxStatus::INVALID_ARGS));
        let state = driver
            .get_srp_client_state()
            .now_or_never()
            .expect("get_srp_client_state is ready")
            .expect("get SRP client state succeeds");
        assert_eq!(state.host_name, None);

        driver
            .set_srp_client_host(
                "ot-err-host".to_string(),
                vec![fidl_fuchsia_net::Ipv6Address {
                    addr: std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 4).octets(),
                }],
            )
            .now_or_never()
            .expect("set_srp_client_host is ready")
            .expect("set SRP client host succeeds");

        let empty_instance = driver
            .add_srp_client_service(DeviceTestAddSrpClientServiceRequest {
                instance_name: Some(String::new()),
                service_name: Some("_dup._udp".to_string()),
                port: Some(12348),
                ..Default::default()
            })
            .now_or_never()
            .expect("add_srp_client_service is ready");
        assert_eq!(empty_instance, Err(ZxStatus::INVALID_ARGS));

        let empty_service = driver
            .add_srp_client_service(DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("dup".to_string()),
                service_name: Some(String::new()),
                port: Some(12348),
                ..Default::default()
            })
            .now_or_never()
            .expect("add_srp_client_service is ready");
        assert_eq!(empty_service, Err(ZxStatus::INVALID_ARGS));

        let empty_subtype = driver
            .add_srp_client_service(DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("dup".to_string()),
                service_name: Some("_dup._udp".to_string()),
                subtypes: Some(vec![String::new()]),
                port: Some(12348),
                ..Default::default()
            })
            .now_or_never()
            .expect("add_srp_client_service is ready");
        assert_eq!(empty_subtype, Err(ZxStatus::INVALID_ARGS));

        let svc = DeviceTestAddSrpClientServiceRequest {
            instance_name: Some("dup".to_string()),
            service_name: Some("_dup._udp".to_string()),
            port: Some(12348),
            ..Default::default()
        };
        driver
            .add_srp_client_service(svc.clone())
            .now_or_never()
            .expect("add_srp_client_service is ready")
            .expect("first add SRP client service succeeds");
        let duplicate = driver
            .add_srp_client_service(svc)
            .now_or_never()
            .expect("add_srp_client_service is ready");
        assert_eq!(duplicate, Err(ZxStatus::ALREADY_EXISTS));

        let missing = driver
            .remove_srp_client_service("missing".to_string(), "_dup._udp".to_string())
            .now_or_never()
            .expect("remove_srp_client_service is ready");
        assert_eq!(missing, Err(ZxStatus::NOT_FOUND));
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_client_rejects_missing_and_nul_inputs() {
    let addr = fidl_fuchsia_net::Ipv6Address {
        addr: std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 5).octets(),
    };
    with_ot_driver(|driver| {
        for bad_host in ["", "bad\0host"] {
            let res = driver
                .set_srp_client_host(bad_host.to_string(), vec![addr])
                .now_or_never()
                .expect("set_srp_client_host is ready");
            assert_eq!(res, Err(ZxStatus::INVALID_ARGS), "host={bad_host:?}");
        }

        driver
            .set_srp_client_host("ot-nul-host".to_string(), vec![addr])
            .now_or_never()
            .expect("set_srp_client_host is ready")
            .expect("valid host is accepted");

        let invalid_services = [
            DeviceTestAddSrpClientServiceRequest {
                instance_name: None,
                service_name: Some("_t._udp".to_string()),
                port: Some(1234),
                ..Default::default()
            },
            DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("svc".to_string()),
                service_name: None,
                port: Some(1234),
                ..Default::default()
            },
            DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("svc".to_string()),
                service_name: Some("_t._udp".to_string()),
                port: None,
                ..Default::default()
            },
            DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("s\0vc".to_string()),
                service_name: Some("_t._udp".to_string()),
                port: Some(1234),
                ..Default::default()
            },
            DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("svc".to_string()),
                service_name: Some("_t\0._udp".to_string()),
                port: Some(1234),
                ..Default::default()
            },
            DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("svc".to_string()),
                service_name: Some("_t._udp".to_string()),
                subtypes: Some(vec!["_s\0ub".to_string()]),
                port: Some(1234),
                ..Default::default()
            },
        ];
        for cfg in invalid_services {
            let res = driver
                .add_srp_client_service(cfg.clone())
                .now_or_never()
                .expect("add_srp_client_service is ready");
            assert_eq!(res, Err(ZxStatus::INVALID_ARGS), "cfg={cfg:?}");
        }

        for (inst, svc) in [("s\0vc", "_t._udp"), ("svc", "_t\0._udp")] {
            let rm = driver
                .remove_srp_client_service(inst.to_string(), svc.to_string())
                .now_or_never()
                .expect("remove_srp_client_service is ready");
            assert_eq!(rm, Err(ZxStatus::INVALID_ARGS), "remove ({inst:?}, {svc:?})");
            let clr = driver
                .clear_srp_client_service(inst.to_string(), svc.to_string())
                .now_or_never()
                .expect("clear_srp_client_service is ready");
            assert_eq!(clr, Err(ZxStatus::INVALID_ARGS), "clear ({inst:?}, {svc:?})");
        }
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_client_rejects_oversized_names() {
    let addr = fidl_fuchsia_net::Ipv6Address {
        addr: std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 6).octets(),
    };
    let oversized = "a".repeat(256);
    with_ot_driver(|driver| {
        let host_res = driver
            .set_srp_client_host(oversized.clone(), vec![addr])
            .now_or_never()
            .expect("set_srp_client_host is ready");
        assert_eq!(host_res, Err(ZxStatus::INVALID_ARGS));

        driver
            .set_srp_client_host("ot-len-host".to_string(), vec![addr])
            .now_or_never()
            .expect("set_srp_client_host is ready")
            .expect("valid host is accepted");

        let cases = [
            DeviceTestAddSrpClientServiceRequest {
                instance_name: Some(oversized.clone()),
                service_name: Some("_t._udp".to_string()),
                port: Some(1234),
                ..Default::default()
            },
            DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("svc".to_string()),
                service_name: Some(oversized.clone()),
                port: Some(1234),
                ..Default::default()
            },
            DeviceTestAddSrpClientServiceRequest {
                instance_name: Some("svc".to_string()),
                service_name: Some("_t._udp".to_string()),
                subtypes: Some(vec![oversized]),
                port: Some(1234),
                ..Default::default()
            },
        ];
        for cfg in cases {
            let res = driver
                .add_srp_client_service(cfg)
                .now_or_never()
                .expect("add_srp_client_service is ready");
            assert_eq!(res, Err(ZxStatus::INVALID_ARGS));
        }
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_client_returns_no_memory_when_buffers_exhausted() {
    const MAX_PROBE_SUBTYPES: usize = 64;
    const MAX_PROBE_SERVICES: usize = 128;

    let addr = fidl_fuchsia_net::Ipv6Address {
        addr: std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 7).octets(),
    };
    with_ot_driver(|driver| {
        let too_many_addrs = driver
            .set_srp_client_host("ot-mem-host".to_string(), vec![addr; 128])
            .now_or_never()
            .expect("set_srp_client_host is ready");
        assert_eq!(too_many_addrs, Err(ZxStatus::NO_MEMORY));

        driver
            .set_srp_client_host("ot-mem-host".to_string(), vec![addr])
            .now_or_never()
            .expect("set_srp_client_host is ready")
            .expect("valid host is accepted");

        let mut hit_subtype_limit = false;
        for count in 1..=MAX_PROBE_SUBTYPES {
            let subtypes = (0..count).map(|i| format!("_{i:x}")).collect();
            let res = driver
                .add_srp_client_service(DeviceTestAddSrpClientServiceRequest {
                    instance_name: Some("sub".to_string()),
                    service_name: Some("_t._udp".to_string()),
                    subtypes: Some(subtypes),
                    port: Some(1234),
                    ..Default::default()
                })
                .now_or_never()
                .expect("add_srp_client_service is ready");
            match res {
                Ok(()) => {
                    driver
                        .clear_srp_client_service("sub".to_string(), "_t._udp".to_string())
                        .now_or_never()
                        .expect("clear_srp_client_service is ready")
                        .expect("clearing probed service succeeds");
                }
                Err(ZxStatus::NO_MEMORY) => {
                    hit_subtype_limit = true;
                    break;
                }
                Err(err) => panic!("unexpected error at {count} subtypes: {err:?}"),
            }
        }
        assert!(hit_subtype_limit, "subtype array exhausts within probe limit");

        let mut hit_pool_limit = false;
        for idx in 0..MAX_PROBE_SERVICES {
            let res = driver
                .add_srp_client_service(DeviceTestAddSrpClientServiceRequest {
                    instance_name: Some(format!("s{idx}")),
                    service_name: Some("_t._udp".to_string()),
                    port: Some(2000 + u16::try_from(idx).expect("service index fits in u16")),
                    ..Default::default()
                })
                .now_or_never()
                .expect("add_srp_client_service is ready");
            match res {
                Ok(()) => {}
                Err(ZxStatus::NO_MEMORY) => {
                    hit_pool_limit = true;
                    break;
                }
                Err(err) => panic!("unexpected error at service index {idx}: {err:?}"),
            }
        }
        assert!(hit_pool_limit, "service pool exhausts within probe limit");
    });
}

#[fuchsia::test(threads = 10)]
async fn test_srp_client_clear_missing_service_returns_not_found() {
    with_ot_driver(|driver| {
        let missing = driver
            .clear_srp_client_service("missing".to_string(), "_dup._udp".to_string())
            .now_or_never()
            .expect("clear_srp_client_service is ready");
        assert_eq!(missing, Err(ZxStatus::NOT_FOUND));
    });
}
