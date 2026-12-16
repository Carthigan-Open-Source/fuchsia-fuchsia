// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::host_dispatcher::test as hd_test;
use crate::services::host_watcher;
use crate::{host_dispatcher, run_receiver_server};
use assert_matches::assert_matches;
use fidl::endpoints::{self, Responder};
use fidl_fuchsia_bluetooth_gatt2::{
    PublishServiceError, Server_Request, Server_RequestStream as GattServerRequestStream,
};
use fidl_fuchsia_bluetooth_host::{
    BondingDelegateMarker, BondingDelegateRequest, BondingDelegateRequestStream,
    DiscoverySessionRequest, HostMarker, HostRequest, HostRequestStream, PeerWatcherMarker,
    PeerWatcherRequest, PeerWatcherRequestStream, ProtocolRequest, ReceiverMarker,
};
use fidl_fuchsia_bluetooth_sys::{Error as SysError, HostInfo as FidlHostInfo, TechnologyType};
use fuchsia_async as fasync;
use fuchsia_bluetooth::types::{Address, HostId, HostInfo};
use futures::{StreamExt, TryStreamExt};
use log::info;
use std::collections::HashSet;
use std::pin::pin;

async fn handle_host_requests(id: HostId, mut stream: HostRequestStream) {
    let mut first_state_req = true;
    let mut peer_watcher_server: Option<fidl::endpoints::ServerEnd<PeerWatcherMarker>> = None;
    let mut bonding_delegate_server: Option<fidl::endpoints::ServerEnd<BondingDelegateMarker>> =
        None;
    while let Some(request) = stream.try_next().await.expect("Invalid Host request") {
        match request {
            HostRequest::WatchState { responder } => {
                if first_state_req {
                    info!("WatchState request");
                    let id_val = id.0 as u8;
                    let address = Address::Public([id_val; 6]);
                    let info = HostInfo {
                        id,
                        technology: TechnologyType::DualMode,
                        active: false,
                        local_name: None,
                        discoverable: false,
                        discovering: false,
                        addresses: vec![address],
                    };
                    assert_matches::assert_matches!(
                        responder.send(&FidlHostInfo::from(info)),
                        Ok(())
                    );
                    first_state_req = false;
                    continue;
                }
                responder.drop_without_shutdown();
            }
            HostRequest::SetLocalData { .. } => {
                info!("SetLocalData request");
            }
            HostRequest::EnablePrivacy { .. } => {
                info!("EnablePrivacy request");
            }
            HostRequest::EnableBackgroundScan { .. } => {
                info!("EnableBackgroundScan request");
            }
            HostRequest::SetBrEdrSecurityMode { .. } => {
                info!("SetBrEdrSecurityMode request");
            }
            HostRequest::SetLeSecurityMode { .. } => {
                info!("SetLeSecurityMode request");
            }
            HostRequest::SetConnectable { responder, .. } => {
                info!("SetConnectable request");
                assert_matches::assert_matches!(responder.send(Ok(())), Ok(()));
            }
            HostRequest::SetLocalName { responder, .. } => {
                info!("SetLocalName request");
                assert_matches::assert_matches!(responder.send(Ok(())), Ok(()));
            }
            HostRequest::RequestProtocol {
                payload: ProtocolRequest::Gatt2Server(server), ..
            } => {
                info!("RequestGatt2Server request");
                let mut gatt_server = server.into_stream();
                match gatt_server.next().await {
                    Some(Ok(Server_Request::PublishService { responder, .. })) => {
                        info!("PublishService request");
                        assert_matches::assert_matches!(responder.send(Ok(())), Ok(()));
                    }
                    x => panic!("Unexpected GATT server request: {:?}", x),
                }
            }
            HostRequest::SetPeerWatcher { peer_watcher, .. } => {
                info!("SetPeerWatcher");
                assert!(!peer_watcher_server.is_some());
                peer_watcher_server = Some(peer_watcher);
            }
            HostRequest::SetBondingDelegate { delegate, .. } => {
                info!("SetBondingDelegate");
                assert!(!bonding_delegate_server.is_some());
                bonding_delegate_server = Some(delegate);
            }
            x => panic!("Unexpected host server request: {:?}", x),
        }
    }
}

fn host_is_in_dispatcher(id: &HostId, dispatcher: &host_dispatcher::HostDispatcher) -> bool {
    dispatcher.get_adapters().iter().map(|i| i.id).collect::<HashSet<_>>().contains(id)
}

#[fuchsia::test]
async fn add_component_succeeds() {
    // Create mock host dispatcher
    let hd = host_dispatcher::test::make_simple_test_dispatcher();

    // Create the receiver server
    let (receiver_client, receiver_stream) = endpoints::create_proxy_and_stream::<ReceiverMarker>();
    let _receiver_task = fasync::Task::spawn(run_receiver_server(hd.clone(), receiver_stream));

    // Mock the host server
    let (host_client, host_server) = endpoints::create_request_stream::<HostMarker>();
    let _run_host_task = fasync::Task::spawn(handle_host_requests(HostId(1), host_server));

    // Add a host to dispatcher using host.Receiver API
    let add_host_result = receiver_client.add_host(host_client);

    assert_matches!(add_host_result, Ok(()));
    assert_eq!(hd.active_host().await.expect("No active host").id(), HostId(1));
    assert!(host_is_in_dispatcher(&HostId(1), &hd));
}

#[fuchsia::test]
async fn add_multiple_components_succeeds() {
    // Create HostDispatcher
    let hd = hd_test::make_simple_test_dispatcher();

    // Start HostWatcher client/server
    let (host_watcher_proxy, host_watcher_stream) =
        fidl::endpoints::create_proxy_and_stream::<fidl_fuchsia_bluetooth_sys::HostWatcherMarker>();
    let host_watcher_fut = host_watcher::run(hd.clone(), host_watcher_stream);
    let _host_watcher_task = fasync::Task::spawn(host_watcher_fut);

    // Create Receiver client/server
    let (receiver_client, receiver_stream) = endpoints::create_proxy_and_stream::<ReceiverMarker>();
    let _receiver_task = fasync::Task::spawn(run_receiver_server(hd.clone(), receiver_stream));

    // Create mock Host server
    let (host_client, host_server) = endpoints::create_request_stream::<HostMarker>();
    let _run_host_task = fasync::Task::spawn(handle_host_requests(HostId(1), host_server));

    // Add a host to dispatcher using host.Receiver API
    let add_host_result = receiver_client.add_host(host_client);
    assert_matches!(add_host_result, Ok(()));
    assert_eq!(hd.active_host().await.expect("No active host").id(), HostId(1));
    let mut hosts = host_watcher_proxy.watch().await.expect("Watch timed out");
    assert_eq!(hosts.len(), 1);
    assert_matches!(hosts[0].active, Some(true));

    // Create second mock Host server
    let (host_client2, host_server2) = endpoints::create_request_stream::<HostMarker>();
    let _run_host_task2 = fasync::Task::spawn(handle_host_requests(HostId(2), host_server2));

    // Add another host to dispatcher using host.Receiver API
    let add_host_result2 = receiver_client.add_host(host_client2);
    assert_matches!(add_host_result2, Ok(()));
    hosts = host_watcher_proxy.watch().await.expect("Watch timed out");
    assert_eq!(hosts.len(), 2);
    hosts.sort_by(|a, b| a.id.unwrap().value.cmp(&b.id.unwrap().value));
    assert_eq!(hosts[0].id, Some(HostId(1).into()));
    assert_eq!(hosts[0].active, Some(true));
    assert_eq!(hosts[1].id, Some(HostId(2).into()));
    assert_eq!(hosts[1].active, Some(false));
}

async fn handle_colliding_host_requests(
    id: HostId,
    address: Address,
    mut stream: HostRequestStream,
) {
    let mut bonding_delegate_stream = None;
    while let Some(request) = stream.try_next().await.expect("Valid FIDL request") {
        match request {
            HostRequest::WatchState { responder } => {
                let info = HostInfo {
                    id,
                    technology: TechnologyType::DualMode,
                    active: false,
                    local_name: None,
                    discoverable: false,
                    discovering: false,
                    addresses: vec![address],
                };
                responder.send(&FidlHostInfo::from(info)).expect("WatchState response");
            }
            HostRequest::SetBondingDelegate { delegate, .. } => {
                bonding_delegate_stream = Some(delegate.into_stream());
            }
            HostRequest::SetLocalData { .. } => {
                panic!("Colliding host must not receive SetLocalData (IRK leak)");
            }
            req => {
                panic!("Colliding host received unexpected request: {req:?}");
            }
        }
    }
    if let Some(mut delegate_stream) = bonding_delegate_stream {
        if let Some(Ok(req)) = delegate_stream.next().await {
            panic!("Colliding host must not receive BondingDelegate request: {req:?}");
        }
    }
}

#[fuchsia::test]
async fn colliding_host_registration_rejected() {
    let hd = host_dispatcher::test::make_simple_test_dispatcher();
    let registered_id = HostId(1);
    let registered_address = Address::Public([1; 6]);

    let (receiver_client, receiver_stream) = endpoints::create_proxy_and_stream::<ReceiverMarker>();
    let _receiver_task = fasync::Task::spawn(run_receiver_server(hd.clone(), receiver_stream));

    // Register initial host (HostId(1), Address::Public([1; 6])).
    let (host_client1, host_server1) = endpoints::create_request_stream::<HostMarker>();
    let _run_host_task1 = fasync::Task::spawn(handle_host_requests(registered_id, host_server1));
    receiver_client.add_host(host_client1).expect("add initial host");
    assert_eq!(hd.active_host().await.expect("active host").id(), registered_id);
    assert!(host_is_in_dispatcher(&registered_id, &hd));

    // Seed a bond for `registered_address` in Store so that `try_restore_bonds` would send
    // `RestoreBonds` if it were reached for a colliding host.
    let bond = fuchsia_bluetooth::types::bonding_data::example::bond(
        registered_address,
        Address::Public([0xAA; 6]),
    );
    hd.store_bond(bond).expect("store bond in store");

    // 1. Host with a distinct HostId(2) but colliding Address::Public([1; 6]).
    let (colliding_addr_client, colliding_addr_server) =
        endpoints::create_request_stream::<HostMarker>();
    receiver_client.add_host(colliding_addr_client).expect("send AddHost for colliding address");
    handle_colliding_host_requests(HostId(2), registered_address, colliding_addr_server).await;

    // 2. Host with colliding HostId(1) and a distinct Address::Public([2; 6]).
    let (colliding_id_client, colliding_id_server) =
        endpoints::create_request_stream::<HostMarker>();
    receiver_client.add_host(colliding_id_client).expect("send AddHost for colliding HostId");
    handle_colliding_host_requests(registered_id, Address::Public([2; 6]), colliding_id_server)
        .await;

    // Verify that the initial host remains the sole registered adapter and was not overwritten.
    let adapters = hd.get_adapters();
    assert_eq!(adapters.len(), 1);
    assert_eq!(adapters[0].id, registered_id);
    assert_eq!(adapters[0].addresses, vec![registered_address]);
}

#[derive(Clone, Copy)]
enum InitFailurePoint {
    SetLocalName,
    PublishGasService,
}

async fn handle_failing_host_init(
    id: HostId,
    address: Address,
    failure_point: InitFailurePoint,
    mut stream: HostRequestStream,
) {
    let mut _bonding_delegate_server: Option<fidl::endpoints::ServerEnd<BondingDelegateMarker>> =
        None;
    let mut received_shutdown = false;
    while let Some(request) = stream.try_next().await.expect("Invalid Host request") {
        match request {
            HostRequest::WatchState { responder } => {
                let info = HostInfo {
                    id,
                    technology: TechnologyType::DualMode,
                    active: false,
                    local_name: None,
                    discoverable: false,
                    discovering: false,
                    addresses: vec![address],
                };
                assert_matches!(responder.send(&FidlHostInfo::from(info)), Ok(()));
            }
            HostRequest::SetBondingDelegate { delegate, .. } => {
                _bonding_delegate_server = Some(delegate);
            }
            HostRequest::SetLocalData { .. }
            | HostRequest::EnablePrivacy { .. }
            | HostRequest::EnableBackgroundScan { .. }
            | HostRequest::SetBrEdrSecurityMode { .. }
            | HostRequest::SetLeSecurityMode { .. } => {}
            HostRequest::SetConnectable { responder, .. } => {
                assert_matches!(responder.send(Ok(())), Ok(()));
            }
            HostRequest::SetLocalName { responder, .. } => {
                let res = match failure_point {
                    InitFailurePoint::SetLocalName => Err(SysError::Failed),
                    InitFailurePoint::PublishGasService => Ok(()),
                };
                assert_matches!(responder.send(res), Ok(()));
            }
            HostRequest::RequestProtocol {
                payload: ProtocolRequest::Gatt2Server(server), ..
            } => {
                assert!(
                    matches!(failure_point, InitFailurePoint::PublishGasService),
                    "Unexpected Gatt2Server request after SetLocalName failure"
                );
                let mut gatt_server = server.into_stream();
                match gatt_server.next().await {
                    Some(Ok(Server_Request::PublishService { responder, .. })) => {
                        assert_matches!(
                            responder.send(Err(PublishServiceError::UnlikelyError)),
                            Ok(())
                        );
                    }
                    x => panic!("Unexpected GATT server request: {:?}", x),
                }
            }
            HostRequest::Shutdown { .. } => {
                received_shutdown = true;
                break;
            }
            x => panic!("Unexpected host server request: {:?}", x),
        }
    }
    assert!(received_shutdown, "Expected HostRequest::Shutdown after init failure");
    // Host channel should be closed with no further requests after Shutdown.
    assert_matches!(stream.try_next().await, Ok(None));
}

async fn assert_init_failure_shuts_down_and_allows_reregistration(failure_point: InitFailurePoint) {
    let hd = host_dispatcher::test::make_simple_test_dispatcher();
    let id = HostId(1);
    let address = Address::Public([1; 6]);

    let (host_proxy, host_server) = endpoints::create_proxy_and_stream::<HostMarker>();
    let (add_result, ()) = futures::future::join(
        hd.add_host_component(host_proxy),
        handle_failing_host_init(id, address, failure_point, host_server),
    )
    .await;

    assert_matches!(add_result, Err(_));
    assert!(!host_is_in_dispatcher(&id, &hd));
    assert!(hd.get_adapters().is_empty());

    // Subsequent registration with the same HostId and Address must succeed, verifying
    // that the initializing_hosts reservation was cleaned up.
    let (host_proxy2, host_server2) = endpoints::create_proxy_and_stream::<HostMarker>();
    let _run_host_task = fasync::Task::spawn(handle_host_requests(id, host_server2));
    assert_matches!(hd.add_host_component(host_proxy2).await, Ok(()));
    assert!(host_is_in_dispatcher(&id, &hd));
    assert_eq!(hd.active_host().await.expect("No active host").id(), id);
}

#[fuchsia::test]
async fn host_init_failure_on_set_local_name_shuts_down_and_allows_reregistration() {
    assert_init_failure_shuts_down_and_allows_reregistration(InitFailurePoint::SetLocalName).await;
}

#[fuchsia::test]
async fn host_init_failure_on_gatt_publish_shuts_down_and_allows_reregistration() {
    assert_init_failure_shuts_down_and_allows_reregistration(InitFailurePoint::PublishGasService)
        .await;
}

struct WatchableHostEndpoints {
    host_stream: HostRequestStream,
    peer_watcher_stream: PeerWatcherRequestStream,
    bonding_delegate_stream: BondingDelegateRequestStream,
    gatt_server_stream: GattServerRequestStream,
}

async fn add_watchable_host_component(
    hd: &host_dispatcher::HostDispatcher,
    id: HostId,
) -> WatchableHostEndpoints {
    let (host_proxy, mut host_stream) = endpoints::create_proxy_and_stream::<HostMarker>();
    let init_host_server = async {
        let mut bonding_delegate_stream: Option<BondingDelegateRequestStream> = None;
        let mut gatt_server_stream: Option<GattServerRequestStream> = None;
        while gatt_server_stream.is_none() || bonding_delegate_stream.is_none() {
            match host_stream.try_next().await.expect("valid Host request") {
                Some(HostRequest::WatchState { responder }) => {
                    let id_val = id.0 as u8;
                    let info = HostInfo {
                        id,
                        technology: TechnologyType::DualMode,
                        active: false,
                        local_name: None,
                        discoverable: false,
                        discovering: false,
                        addresses: vec![Address::Public([id_val; 6])],
                    };
                    assert_matches!(responder.send(&FidlHostInfo::from(info)), Ok(()));
                }
                Some(HostRequest::SetBondingDelegate { delegate, .. }) => {
                    bonding_delegate_stream = Some(delegate.into_stream());
                }
                Some(
                    HostRequest::SetLocalData { .. }
                    | HostRequest::EnablePrivacy { .. }
                    | HostRequest::EnableBackgroundScan { .. }
                    | HostRequest::SetBrEdrSecurityMode { .. }
                    | HostRequest::SetLeSecurityMode { .. },
                ) => {}
                Some(HostRequest::SetConnectable { responder, .. }) => {
                    assert_matches!(responder.send(Ok(())), Ok(()));
                }
                Some(HostRequest::SetLocalName { responder, .. }) => {
                    assert_matches!(responder.send(Ok(())), Ok(()));
                }
                Some(HostRequest::RequestProtocol {
                    payload: ProtocolRequest::Gatt2Server(server),
                    ..
                }) => {
                    let mut gatt_server = server.into_stream();
                    match gatt_server.next().await {
                        Some(Ok(Server_Request::PublishService { responder, .. })) => {
                            assert_matches!(responder.send(Ok(())), Ok(()));
                        }
                        other => panic!("unexpected GATT server request: {other:?}"),
                    }
                    gatt_server_stream = Some(gatt_server);
                }
                other => panic!("unexpected host init request: {other:?}"),
            }
        }
        (host_stream, bonding_delegate_stream.unwrap(), gatt_server_stream.unwrap())
    };

    let (add_res, (mut host_stream, mut bonding_delegate_stream, gatt_server_stream)) =
        futures::future::join(hd.add_host_component(host_proxy), init_host_server).await;
    assert_matches!(add_res, Ok(()));

    // Wait for `watch_events` to register PeerWatcher, send the second WatchState, and start
    // WatchBonds + PeerWatcher.GetNext so we know the background watcher task is active.
    let mut peer_watcher_stream: Option<PeerWatcherRequestStream> = None;
    let mut saw_watch_state = false;
    while peer_watcher_stream.is_none() || !saw_watch_state {
        match host_stream.try_next().await.expect("valid Host watch request") {
            Some(HostRequest::SetPeerWatcher { peer_watcher, .. }) => {
                peer_watcher_stream = Some(peer_watcher.into_stream());
            }
            Some(HostRequest::WatchState { responder }) => {
                responder.drop_without_shutdown();
                saw_watch_state = true;
            }
            other => panic!("unexpected host watch request: {other:?}"),
        }
    }
    let mut peer_watcher_stream = peer_watcher_stream.unwrap();
    match peer_watcher_stream.try_next().await.expect("valid PeerWatcher request") {
        Some(PeerWatcherRequest::GetNext { responder }) => responder.drop_without_shutdown(),
        other => panic!("expected PeerWatcher.GetNext, got: {other:?}"),
    }
    match bonding_delegate_stream.try_next().await.expect("valid BondingDelegate request") {
        Some(BondingDelegateRequest::WatchBonds { responder }) => {
            responder.drop_without_shutdown();
        }
        other => panic!("expected BondingDelegate.WatchBonds, got: {other:?}"),
    }

    WatchableHostEndpoints {
        host_stream,
        peer_watcher_stream,
        bonding_delegate_stream,
        gatt_server_stream,
    }
}

#[fuchsia::test]
async fn host_channel_close_activates_fallback_and_notifies_watchers() {
    let hd = hd_test::make_simple_test_dispatcher();

    let (host_watcher_proxy, host_watcher_stream) =
        endpoints::create_proxy_and_stream::<fidl_fuchsia_bluetooth_sys::HostWatcherMarker>();
    let _host_watcher_task =
        fasync::Task::spawn(host_watcher::run(hd.clone(), host_watcher_stream));

    let mut host1 = add_watchable_host_component(&hd, HostId(1)).await;
    let hosts = host_watcher_proxy.watch().await.expect("watch host 1");
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].id, Some(HostId(1).into()));
    assert_eq!(hosts[0].active, Some(true));

    let mut host2 = add_watchable_host_component(&hd, HostId(2)).await;
    let mut hosts = host_watcher_proxy.watch().await.expect("watch host 1 and 2");
    assert_eq!(hosts.len(), 2);
    hosts.sort_by_key(|h| h.id.unwrap().value);
    assert_eq!(hosts[0].active, Some(true));
    assert_eq!(hosts[1].active, Some(false));

    // Start discovery on host 1, then drop the session while holding host 1's discovery token
    // open so `HostDispatcher` enters `DiscoveryState::Stopping`. Queue a second
    // `start_discovery()` request so `rm_device`'s `migrate_discovery_to_active_host().await`
    // must yield (`Poll::Pending`) after removing host 1 while restarting discovery on host 2
    // and deliver the session upon resuming.
    let discovery_1 = hd.start_discovery().await.expect("start_discovery on host 1");
    let mut discovery_token_1 = match host1.host_stream.try_next().await {
        Ok(Some(HostRequest::StartDiscovery { payload, .. })) => {
            payload.token.expect("host 1 discovery token").into_stream()
        }
        other => panic!("expected StartDiscovery on host 1, got: {other:?}"),
    };
    drop(discovery_1);
    assert_matches!(
        discovery_token_1.try_next().await,
        Ok(Some(DiscoverySessionRequest::Stop { .. }))
    );

    let mut queued_discovery = pin!(hd.start_discovery());
    assert!(futures::poll!(&mut queued_discovery).is_pending());

    // Closing host 1 causes `watch_events` to invoke `rm_device`, which must survive the
    // `Poll::Pending` yield inside `migrate_discovery_to_active_host().await` after removing
    // host 1, restart discovery on host 2, deliver the queued session, and notify HostWatcher.
    drop(host1);

    let _discovery_token_2 = match host2.host_stream.try_next().await {
        Ok(Some(HostRequest::StartDiscovery { payload, .. })) => {
            payload.token.expect("host 2 discovery token")
        }
        other => panic!("expected migrated StartDiscovery on host 2, got: {other:?}"),
    };
    let _discovery_2 = queued_discovery
        .await
        .expect("queued start_discovery should resolve after host 1 channel closes");

    let hosts = host_watcher_proxy.watch().await.expect("watch fallback host 2");
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].id, Some(HostId(2).into()));
    assert_eq!(hosts[0].active, Some(true));
    assert!(!host_is_in_dispatcher(&HostId(1), &hd));
    assert!(host_is_in_dispatcher(&HostId(2), &hd));
}

#[fuchsia::test]
async fn external_rm_device_stops_watch_events() {
    let hd = hd_test::make_simple_test_dispatcher();
    let mut host1 = add_watchable_host_component(&hd, HostId(1)).await;

    let host_path = hd.active_host().await.expect("active host").path().to_string();
    hd.rm_device(&host_path).await;

    assert!(!host_is_in_dispatcher(&HostId(1), &hd));
    assert_matches!(host1.host_stream.next().await, None);
    assert_matches!(host1.peer_watcher_stream.next().await, None);
    assert_matches!(host1.bonding_delegate_stream.next().await, None);
    assert_matches!(host1.gatt_server_stream.next().await, None);
}

#[fuchsia::test]
async fn drop_host_dispatcher_cancels_watch_events_without_cycle() {
    let hd = hd_test::make_simple_test_dispatcher();
    let is_alive = hd.is_alive_probe();
    let mut host1 = add_watchable_host_component(&hd, HostId(1)).await;

    assert!(is_alive());
    drop(hd);
    assert!(!is_alive(), "HostDispatcherState leaked via strong reference cycle");

    assert_matches!(host1.host_stream.next().await, None);
    assert_matches!(host1.peer_watcher_stream.next().await, None);
    assert_matches!(host1.bonding_delegate_stream.next().await, None);
    assert_matches!(host1.gatt_server_stream.next().await, None);
}
