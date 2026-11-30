// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use bt_test_harness::host::{self as host, HostHarness};
use fidl_fuchsia_bluetooth as bt;
use fidl_fuchsia_bluetooth_sys as sys;
use fuchsia_bluetooth::expectation::asynchronous::ExpectableExt;
use fuchsia_bluetooth::expectation::{self, Predicate};
use fuchsia_bluetooth::over;
use fuchsia_bluetooth::types::{
    Address, BondingData, BredrBondData, LeBondData, OneOrBoth, Peer, PeerId, Uuid,
};
use std::collections::HashSet;

const LOCAL_ADDR: Address = Address::Public([0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA]);

const LE_PEER_ID: PeerId = PeerId(0x1234);
const LE_PEER_ADDR: Address = Address::Public([6, 5, 4, 3, 2, 1]);
const LE_PEER_NAME: &str = "LePeer";

const BREDR_PEER_ID: PeerId = PeerId(0x5678);
const BREDR_PEER_ADDR: Address = Address::Public([1, 2, 3, 4, 5, 6]);
const BREDR_PEER_NAME: &str = "BredrPeer";
// Audio service (0x200000) | Major Audio/Video (0x0400) | Minor Wearable Headset (0x04).
const BREDR_DEVICE_CLASS: bt::DeviceClass = bt::DeviceClass { value: 0x200404 };

const DUAL_MODE_PEER_ID: PeerId = PeerId(0x9ABC);
const DUAL_MODE_PEER_ADDR: Address = Address::Public([0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F]);
const DUAL_MODE_PEER_NAME: &str = "DualModePeer";
// Rendering service (0x040000) | Major Audio/Video (0x0400) | Minor Loudspeaker (0x14).
const DUAL_MODE_DEVICE_CLASS: bt::DeviceClass = bt::DeviceClass { value: 0x040414 };

// Bluetooth SIG assigned 16-bit service class UUIDs.
const AUDIO_SINK_UUID: Uuid = Uuid::new16(0x110B);
const AV_REMOTE_CONTROL_UUID: Uuid = Uuid::new16(0x110E);
const HANDSFREE_UUID: Uuid = Uuid::new16(0x111E);

const LE_KEY_BYTES: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
const BREDR_KEY_BYTES: [u8; 16] = [16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1];
const DUAL_MODE_KEY_BYTES: [u8; 16] =
    [17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32];

fn make_peer_key(secure_connections: bool, value: [u8; 16]) -> sys::PeerKey {
    sys::PeerKey {
        security: sys::SecurityProperties {
            authenticated: true,
            secure_connections,
            encryption_key_size: 16,
        },
        data: sys::Key { value },
    }
}

fn new_le_bond_data(id: PeerId, address: Address, name: &str) -> BondingData {
    BondingData {
        identifier: id,
        local_address: LOCAL_ADDR,
        address,
        name: Some(name.to_string()),
        device_class: None,
        data: OneOrBoth::Left(LeBondData {
            connection_parameters: None,
            services: vec![],
            local_ltk: None,
            peer_ltk: Some(sys::Ltk { key: make_peer_key(false, LE_KEY_BYTES), ediv: 1, rand: 2 }),
            irk: None,
            csrk: None,
        }),
    }
}

fn new_bredr_bond_data(
    id: PeerId,
    address: Address,
    name: &str,
    device_class: bt::DeviceClass,
    services: Vec<Uuid>,
) -> BondingData {
    BondingData {
        identifier: id,
        local_address: LOCAL_ADDR,
        address,
        name: Some(name.to_string()),
        device_class: Some(device_class),
        data: OneOrBoth::Right(BredrBondData {
            role_preference: None,
            services,
            link_key: Some(make_peer_key(true, BREDR_KEY_BYTES)),
        }),
    }
}

fn new_dual_mode_bond_data(
    id: PeerId,
    address: Address,
    name: &str,
    device_class: bt::DeviceClass,
    services: Vec<Uuid>,
) -> BondingData {
    let key = make_peer_key(true, DUAL_MODE_KEY_BYTES);
    let ltk = sys::Ltk { key: key.clone(), ediv: 0, rand: 0 };
    BondingData {
        identifier: id,
        local_address: LOCAL_ADDR,
        address,
        name: Some(name.to_string()),
        device_class: Some(device_class),
        data: OneOrBoth::Both(
            LeBondData {
                connection_parameters: None,
                services: vec![],
                local_ltk: Some(ltk.clone()),
                peer_ltk: Some(ltk),
                irk: None,
                csrk: None,
            },
            BredrBondData { role_preference: None, services, link_key: Some(key) },
        ),
    }
}

fn peer_device_class(expected: Option<bt::DeviceClass>) -> Predicate<Peer> {
    over!(Peer: device_class, Predicate::equal(expected))
}

fn peer_bredr_services(expected: &[Uuid]) -> Predicate<Peer> {
    let expected_set: HashSet<Uuid> = expected.iter().copied().collect();
    assert_eq!(expected_set.len(), expected.len(), "expected UUIDs must be unique");
    Predicate::predicate(
        move |peer: &Peer| {
            peer.bredr_services.len() == expected_set.len()
                && peer.bredr_services.iter().copied().collect::<HashSet<_>>() == expected_set
        },
        format!("bredr_services == {expected:?}"),
    )
}

async fn restore_bonds(
    state: &HostHarness,
    bonds: Vec<BondingData>,
) -> Result<Vec<BondingData>, Error> {
    let bonds: Vec<_> = bonds.into_iter().map(sys::BondingData::from).collect();
    let fut = state.aux().bonding_delegate.restore_bonds(&bonds);
    let errors = fut.await?;
    Ok(errors.into_iter().map(BondingData::try_from).collect::<Result<Vec<_>, _>>()?)
}

// Tests restoring LE-only, BR/EDR-only, and dual-mode bonded peers.
#[test_harness::run_singlethreaded_test]
async fn test_restore_bonded_devices_success(harness: HostHarness) {
    // Peers should be initially empty.
    assert!(harness.write_state().peers().is_empty());

    let bredr_services = vec![AUDIO_SINK_UUID, AV_REMOTE_CONTROL_UUID];
    let dual_mode_services = vec![AUDIO_SINK_UUID, HANDSFREE_UUID];

    let le_bond = new_le_bond_data(LE_PEER_ID, LE_PEER_ADDR, LE_PEER_NAME);
    let bredr_bond = new_bredr_bond_data(
        BREDR_PEER_ID,
        BREDR_PEER_ADDR,
        BREDR_PEER_NAME,
        BREDR_DEVICE_CLASS,
        bredr_services.clone(),
    );
    let dual_mode_bond = new_dual_mode_bond_data(
        DUAL_MODE_PEER_ID,
        DUAL_MODE_PEER_ADDR,
        DUAL_MODE_PEER_NAME,
        DUAL_MODE_DEVICE_CLASS,
        dual_mode_services.clone(),
    );

    let errors = restore_bonds(&harness, vec![le_bond, bredr_bond, dual_mode_bond]).await.unwrap();
    assert_eq!(errors, vec![]);

    // We should receive notifications for the newly added devices.
    let expected_le = expectation::peer::identifier(LE_PEER_ID)
        .and(expectation::peer::address(LE_PEER_ADDR))
        .and(expectation::peer::technology(sys::TechnologyType::LowEnergy))
        .and(expectation::peer::name(LE_PEER_NAME))
        .and(expectation::peer::bonded(true))
        .and(expectation::peer::connected(false))
        .and(peer_device_class(None))
        .and(peer_bredr_services(&[]));

    let expected_bredr = expectation::peer::identifier(BREDR_PEER_ID)
        .and(expectation::peer::address(BREDR_PEER_ADDR))
        .and(expectation::peer::technology(sys::TechnologyType::Classic))
        .and(expectation::peer::name(BREDR_PEER_NAME))
        .and(expectation::peer::bonded(true))
        .and(expectation::peer::connected(false))
        .and(peer_device_class(Some(BREDR_DEVICE_CLASS)))
        .and(peer_bredr_services(&bredr_services));

    let expected_dual_mode = expectation::peer::identifier(DUAL_MODE_PEER_ID)
        .and(expectation::peer::address(DUAL_MODE_PEER_ADDR))
        .and(expectation::peer::technology(sys::TechnologyType::DualMode))
        .and(expectation::peer::name(DUAL_MODE_PEER_NAME))
        .and(expectation::peer::bonded(true))
        .and(expectation::peer::connected(false))
        .and(peer_device_class(Some(DUAL_MODE_DEVICE_CLASS)))
        .and(peer_bredr_services(&dual_mode_services));

    let _ = host::expectation::peer(&harness, expected_le).await.unwrap();
    let _ = host::expectation::peer(&harness, expected_bredr).await.unwrap();
    let _ = host::expectation::peer(&harness, expected_dual_mode).await.unwrap();
    assert_eq!(harness.write_state().peers().len(), 3);
}
