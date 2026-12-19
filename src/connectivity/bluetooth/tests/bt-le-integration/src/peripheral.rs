// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use anyhow::{Error, format_err};
use bt_test_harness::emulator;
use bt_test_harness::low_energy_peripheral::PeripheralHarness;
use fidl::client::QueryResponseFut;
use fidl::endpoints::{Proxy, create_endpoints, create_request_stream};
use fidl_fuchsia_bluetooth::{ConnectionRole, Uuid};
use fidl_fuchsia_bluetooth_le::{
    AdvertisedPeripheralMarker, AdvertisedPeripheralOnConnectedResponder,
    AdvertisedPeripheralRequest, AdvertisedPeripheralRequestStream,
    AdvertisingData as LEAdvertisingData, AdvertisingModeHint, AdvertisingParameters,
    ConnectionOptions, ConnectionProxy, PeripheralAdvertiseResult as AdvertiseResult,
};
use fidl_fuchsia_hardware_bluetooth::{
    AdvertisingData, ConnectionState, EmulatorProxy, LegacyAdvertisingType, PeerParameters,
    PeerProxy,
};
use fuchsia_async::{self as fasync, DurationExt, TimeoutExt};
use fuchsia_bluetooth::constants::INTEGRATION_TIMEOUT;
use fuchsia_bluetooth::expectation::asynchronous::{ExpectableExt, ExpectableStateExt};
use fuchsia_bluetooth::types::Address;
use futures::{FutureExt, StreamExt, TryFutureExt};
use std::ops::Deref;

fn empty_advertising_data() -> LEAdvertisingData {
    LEAdvertisingData {
        name: None,
        appearance: None,
        tx_power_level: None,
        service_uuids: None,
        service_data: None,
        manufacturer_data: None,
        uris: None,
        ..Default::default()
    }
}

/// Requests to advertise with `params`. Advertising lasts until the returned stream is dropped, at
/// which point the returned future resolves.
fn advertise(
    harness: &PeripheralHarness,
    params: AdvertisingParameters,
) -> (AdvertisedPeripheralRequestStream, QueryResponseFut<AdvertiseResult>) {
    let (client, stream) = create_request_stream::<AdvertisedPeripheralMarker>();
    let fut = harness.aux().peripheral.advertise(&params, client);
    (stream, fut)
}

async fn advertise_result(fut: QueryResponseFut<AdvertiseResult>) -> AdvertiseResult {
    fut.map_err(Error::from)
        .on_timeout(INTEGRATION_TIMEOUT.after_now(), move || Err(format_err!("timed out")))
        .await
        .expect("Advertise did not complete")
}

/// Closes `advertised_peripheral` and waits for the controller to stop advertising.
async fn stop_advertising(
    harness: &PeripheralHarness,
    advertised_peripheral: AdvertisedPeripheralRequestStream,
    mut fut: QueryResponseFut<AdvertiseResult>,
) {
    assert!((&mut fut).now_or_never().is_none());
    drop(advertised_peripheral);
    advertise_result(fut).await.expect("advertising failed");
    let _ = harness
        .when_satisfied(emulator::expectation::advertising_is_enabled(false), INTEGRATION_TIMEOUT)
        .await
        .unwrap();
}

async fn expect_connection(
    advertised_peripheral: &mut AdvertisedPeripheralRequestStream,
) -> (ConnectionProxy, AdvertisedPeripheralOnConnectedResponder) {
    let request = advertised_peripheral
        .next()
        .on_timeout(INTEGRATION_TIMEOUT.after_now(), || panic!("timed out waiting for connection"))
        .await
        .expect("AdvertisedPeripheral stream closed unexpectedly")
        .unwrap();
    let AdvertisedPeripheralRequest::OnConnected { connection, responder, .. } = request;
    (connection.into_proxy(), responder)
}

fn default_parameters() -> AdvertisingParameters {
    AdvertisingParameters {
        data: None,
        scan_response: None,
        mode_hint: None,
        connection_options: None,
        ..Default::default()
    }
}

fn default_address() -> Address {
    Address::Public([1, 0, 0, 0, 0, 0])
}

async fn add_fake_peer(proxy: &EmulatorProxy, address: &Address) -> Result<PeerProxy, Error> {
    let (local, remote) = fidl::endpoints::create_proxy();
    let params = PeerParameters {
        address: Some(address.into()),
        connectable: Some(true),
        channel: Some(remote),
        ..Default::default()
    };
    let _ = proxy
        .add_low_energy_peer(params)
        .await?
        .map_err(|e| format_err!("Failed to register fake peer: {:?}", e))?;
    Ok(local)
}

#[test_harness::run_singlethreaded_test]
async fn test_enable_advertising(harness: PeripheralHarness) {
    let (_adv, _adv_fut) = advertise(&harness, default_parameters());

    let _ = harness
        .when_satisfied(emulator::expectation::advertising_is_enabled(true), INTEGRATION_TIMEOUT)
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_enable_and_disable_advertising(harness: PeripheralHarness) {
    let (adv, adv_fut) = advertise(&harness, default_parameters());
    let _ = harness
        .when_satisfied(emulator::expectation::advertising_is_enabled(true), INTEGRATION_TIMEOUT)
        .await
        .unwrap();

    // Closing AdvertisedPeripheral should stop advertising.
    stop_advertising(&harness, adv, adv_fut).await;
}

#[test_harness::run_singlethreaded_test]
async fn test_advertised_peripheral_closed_while_pending(harness: PeripheralHarness) {
    let (client, server) = create_endpoints::<AdvertisedPeripheralMarker>();

    // Close AdvertisedPeripheral before advertising starts to abort the procedure.
    drop(server);
    let fut = harness.aux().peripheral.advertise(&default_parameters(), client);
    advertise_result(fut).await.expect("advertising failed");

    // Advertising should become disabled after getting enabled once.
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_was_enabled(true)
                .and(emulator::expectation::advertising_is_enabled(false)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_update_advertising(harness: PeripheralHarness) {
    let (adv, adv_fut) = advertise(&harness, default_parameters());
    let _ = harness
        .when_satisfied(emulator::expectation::advertising_is_enabled(true), INTEGRATION_TIMEOUT)
        .await
        .unwrap();
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_type_is(LegacyAdvertisingType::AdvNonconnInd),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();

    // Stop advertising and advertise again with new parameters.
    stop_advertising(&harness, adv, adv_fut).await;
    let mut params = default_parameters();
    params.connection_options = Some(ConnectionOptions::default());
    let (_adv, _adv_fut) = advertise(&harness, params);

    // Advertising should start with the new parameters.
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true)
                .and(emulator::expectation::advertising_type_is(LegacyAdvertisingType::AdvInd)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_advertising_type_adv_nonconn_ind(harness: PeripheralHarness) {
    // Non-connectable
    let params = default_parameters();
    let (_adv, _adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true).and(
                emulator::expectation::advertising_type_is(LegacyAdvertisingType::AdvNonconnInd),
            ),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_advertising_type_adv_ind_connectable(harness: PeripheralHarness) {
    // Connectable
    let params = AdvertisingParameters {
        connection_options: Some(ConnectionOptions::default()),
        ..default_parameters()
    };
    let (_adv, _adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true)
                .and(emulator::expectation::advertising_type_is(LegacyAdvertisingType::AdvInd)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_advertising_type_adv_scan_ind(harness: PeripheralHarness) {
    // Scannable
    let params = AdvertisingParameters {
        scan_response: Some(LEAdvertisingData {
            name: Some("hello".to_string()),
            ..empty_advertising_data()
        }),
        ..default_parameters()
    };
    let (_adv, _adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true)
                .and(emulator::expectation::advertising_type_is(LegacyAdvertisingType::AdvScanInd)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_advertising_type_adv_ind_connectable_scannable(harness: PeripheralHarness) {
    // Connectable and scannable
    let params = AdvertisingParameters {
        connection_options: Some(ConnectionOptions::default()),
        scan_response: Some(LEAdvertisingData {
            name: Some("hello".to_string()),
            ..empty_advertising_data()
        }),
        ..default_parameters()
    };
    let (_adv, _adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true)
                .and(emulator::expectation::advertising_type_is(LegacyAdvertisingType::AdvInd)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_advertising_modes(harness: PeripheralHarness) {
    // Very fast advertising interval (<= 60 ms), only supported for connectable advertising.
    let params = AdvertisingParameters {
        connection_options: Some(ConnectionOptions::default()),
        mode_hint: Some(AdvertisingModeHint::VeryFast),
        ..default_parameters()
    };
    let (adv, adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true)
                .and(emulator::expectation::advertising_max_interval_is(60)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
    stop_advertising(&harness, adv, adv_fut).await;

    // Very fast advertising interval (<= 60 ms) falls back to "fast" parameters for non-connectable
    // advertising.
    let params = AdvertisingParameters {
        mode_hint: Some(AdvertisingModeHint::VeryFast),
        ..default_parameters()
    };
    let (adv, adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true)
                .and(emulator::expectation::advertising_max_interval_is(150)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
    stop_advertising(&harness, adv, adv_fut).await;

    // Fast advertising interval (<= 150 ms)
    let params = AdvertisingParameters {
        mode_hint: Some(AdvertisingModeHint::Fast),
        ..default_parameters()
    };
    let (adv, adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true)
                .and(emulator::expectation::advertising_max_interval_is(150)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
    stop_advertising(&harness, adv, adv_fut).await;

    // Slow advertising interval (<= 1.2 s)
    let params = AdvertisingParameters {
        mode_hint: Some(AdvertisingModeHint::Slow),
        ..default_parameters()
    };
    let (_adv, _adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true)
                .and(emulator::expectation::advertising_max_interval_is(1200)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_advertising_data(harness: PeripheralHarness) {
    // Test that encoding one field works. The serialization of other fields is unit tested elsewhere.
    let params = AdvertisingParameters {
        data: Some(LEAdvertisingData {
            name: Some("hello".to_string()),
            ..empty_advertising_data()
        }),
        ..default_parameters()
    };
    let (_adv, _adv_fut) = advertise(&harness, params);

    let data: AdvertisingData = AdvertisingData {
        data: Some(vec![
            // Flags (General discoverable mode)
            0x02,
            0x01,
            0x02,
            // The local name, as above.
            0x06,
            0x09,
            ('h' as u8),
            ('e' as u8),
            ('l' as u8),
            ('l' as u8),
            ('o' as u8),
        ]),
        __source_breaking: fidl::marker::SourceBreaking,
    };

    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true)
                .and(emulator::expectation::advertising_data_is(data)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_scan_response(harness: PeripheralHarness) {
    // Test that encoding one field works. The serialization of other fields is unit tested elsewhere.
    let params = AdvertisingParameters {
        data: Some(LEAdvertisingData {
            service_uuids: Some(vec![Uuid {
                value: [
                    0xFB, 0x34, 0x9B, 0x5F, 0x80, 0x00, 0x00, 0x80, 0x00, 0x10, 0x00, 0x00, 0x0d,
                    0x18, 0x00, 0x00,
                ],
            }]),
            ..empty_advertising_data()
        }),
        scan_response: Some(LEAdvertisingData {
            name: Some("hello".to_string()),
            ..empty_advertising_data()
        }),
        ..default_parameters()
    };
    let (_adv, _adv_fut) = advertise(&harness, params);

    let data: AdvertisingData = AdvertisingData {
        data: Some(vec![
            0x02, 0x01, 0x02, // Flags (General discoverable mode)
            0x03, 0x02, 0x0d, 0x18, // Incomplete list of service UUIDs
        ]),
        __source_breaking: fidl::marker::SourceBreaking,
    };
    let scan_rsp: AdvertisingData = AdvertisingData {
        data: Some(vec![
            // The local name, as above.
            0x06,
            0x09,
            ('h' as u8),
            ('e' as u8),
            ('l' as u8),
            ('l' as u8),
            ('o' as u8),
        ]),
        __source_breaking: fidl::marker::SourceBreaking,
    };

    let _ = harness
        .when_satisfied(
            emulator::expectation::advertising_is_enabled(true)
                .and(emulator::expectation::advertising_data_is(data))
                .and(emulator::expectation::scan_response_is(scan_rsp)),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_receive_connection(harness: PeripheralHarness) {
    let emulator = harness.aux().as_ref().clone();
    let address = default_address();
    let peer = add_fake_peer(&emulator, &address).await.unwrap();

    let mut params = default_parameters();
    params.connection_options = Some(ConnectionOptions::default());

    let (mut adv, adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(emulator::expectation::advertising_is_enabled(true), INTEGRATION_TIMEOUT)
        .await
        .unwrap();

    peer.emulate_le_connection_complete(ConnectionRole::Peripheral).unwrap();
    let (_conn, responder) = expect_connection(&mut adv).await;

    // Advertising is paused until the connection is acknowledged. Verify that the emulator no
    // longer advertises.
    let _ = harness
        .when_satisfied(emulator::expectation::advertising_is_enabled(false), INTEGRATION_TIMEOUT)
        .await
        .unwrap();

    // Acknowledging the connection should resume advertising.
    responder.send().unwrap();
    let _ = harness
        .when_satisfied(emulator::expectation::advertising_is_enabled(true), INTEGRATION_TIMEOUT)
        .await
        .unwrap();

    stop_advertising(&harness, adv, adv_fut).await;
}

#[test_harness::run_singlethreaded_test]
async fn test_connection_dropped_when_not_connectable(harness: PeripheralHarness) {
    let emulator = harness.aux().as_ref().clone();
    let address = default_address();
    let peer = add_fake_peer(&emulator, &address).await.unwrap();

    // `default_parameters()` are configured as non-connectable.
    let (mut adv, _adv_fut) = advertise(&harness, default_parameters());
    let _ = harness
        .when_satisfied(emulator::expectation::advertising_is_enabled(true), INTEGRATION_TIMEOUT)
        .await
        .unwrap();

    peer.emulate_le_connection_complete(ConnectionRole::Peripheral).unwrap();

    // Wait for the connection to get dropped by the stack as it should be rejected when we are not
    // connectable. We assign our own PeerId here for tracking purposes (this is distinct from the
    // PeerId that the Peripheral proxy would report).
    fasync::Task::spawn(
        emulator::watch_peer_connection_states(harness.deref().clone(), address, peer.clone())
            .unwrap_or_else(|_| ()),
    )
    .detach();

    let _ = harness
        .when_satisfied(
            emulator::expectation::peer_connection_state_was(address, ConnectionState::Connected)
                .and(emulator::expectation::peer_connection_state_is(
                    address,
                    ConnectionState::Disconnected,
                )),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();

    // Make sure that we haven't received any OnConnected requests.
    assert!(adv.next().now_or_never().is_none());
}

#[test_harness::run_singlethreaded_test]
async fn test_drop_connection(harness: PeripheralHarness) {
    let emulator = harness.aux().as_ref().clone();
    let address = default_address();
    let peer = add_fake_peer(&emulator, &address).await.unwrap();

    let mut params = default_parameters();
    params.connection_options = Some(ConnectionOptions::default());

    let (mut adv, _adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(emulator::expectation::advertising_is_enabled(true), INTEGRATION_TIMEOUT)
        .await
        .unwrap();

    peer.emulate_le_connection_complete(ConnectionRole::Peripheral).unwrap();
    fasync::Task::spawn(
        emulator::watch_peer_connection_states(harness.deref().clone(), address, peer.clone())
            .unwrap_or_else(|_| ()),
    )
    .detach();

    let (conn, responder) = expect_connection(&mut adv).await;
    responder.send().unwrap();

    // Explicitly drop the connection handle. This should tell the emulator to disconnect the peer.
    drop(conn);
    let _ = harness
        .when_satisfied(
            emulator::expectation::peer_connection_state_was(address, ConnectionState::Connected)
                .and(emulator::expectation::peer_connection_state_is(
                    address,
                    ConnectionState::Disconnected,
                )),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();
}

#[test_harness::run_singlethreaded_test]
async fn test_connection_handle_closes_on_disconnect(harness: PeripheralHarness) {
    let emulator = harness.aux().as_ref().clone();
    let address = default_address();
    let peer = add_fake_peer(&emulator, &address).await.unwrap();

    let mut params = default_parameters();
    params.connection_options = Some(ConnectionOptions::default());

    let (mut adv, _adv_fut) = advertise(&harness, params);
    let _ = harness
        .when_satisfied(emulator::expectation::advertising_is_enabled(true), INTEGRATION_TIMEOUT)
        .await
        .unwrap();

    peer.emulate_le_connection_complete(ConnectionRole::Peripheral).unwrap();
    fasync::Task::spawn(
        emulator::watch_peer_connection_states(harness.deref().clone(), address, peer.clone())
            .unwrap_or_else(|_| ()),
    )
    .detach();

    let (conn, responder) = expect_connection(&mut adv).await;
    responder.send().unwrap();

    // Tell the controller to disconnect the link. The harness should get notified of this.
    peer.emulate_disconnection_complete().unwrap();
    let _ = harness
        .when_satisfied(
            emulator::expectation::peer_connection_state_was(address, ConnectionState::Connected)
                .and(emulator::expectation::peer_connection_state_is(
                    address,
                    ConnectionState::Disconnected,
                )),
            INTEGRATION_TIMEOUT,
        )
        .await
        .unwrap();

    // Our connection handle should be closed by the system.
    let _ = conn.on_closed().await.unwrap();
}
