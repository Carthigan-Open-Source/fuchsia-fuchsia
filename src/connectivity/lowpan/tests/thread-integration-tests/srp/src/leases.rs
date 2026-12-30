// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! SRP service lease and key-lease tests (test plan section 2.1.5).

use crate::helpers::{
    find_srp_server_service, setup_tbr_and_two_eds, srp_client_counters,
    wait_for_srp_client_counter_gt, wait_for_srp_client_rejection, wait_for_srp_server_service,
    wait_for_srp_server_service_absent,
};
use assert_matches::assert_matches;
use fidl_fuchsia_lowpan_experimental as flowpan_experimental;
use fidl_fuchsia_lowpan_test as flowpan_test;
use fuchsia_async as fasync;
use log::info;
use thread_testing_common::srp::{register_srp_service, wait_for_srp_client_service_state};

fn lease_secs(duration: zx::MonotonicDuration) -> u32 {
    u32::try_from(duration.into_seconds()).expect("lease duration fits in u32 seconds")
}

/// Not in the test plan: exercises SRP key-lease reservation and expiry, where another SRP
/// client's duplicate service registration is rejected while the original client's key lease is
/// active and accepted once the key lease expires.
///
/// Adapted from test plan case 2.1.5.8, but uses non-sleepy `EndDevice` (MED) nodes instead of
/// SEDs because `ot-rcp-fuchsia` does not support SED/CSL, and uses shortened lease and key-lease
/// bounds instead of OpenThread defaults so expiry runs promptly.
#[fuchsia::test]
async fn duplicated_service_rejected_before_and_accepted_after_key_lease_expiry() {
    const LEASE: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(15);
    const KEY_LEASE: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(20);

    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (network, ed1_omr, ed2_omr) = setup_tbr_and_two_eds(&sandbox).await;
    let tbr = network.node("tbr-1");
    let ed1 = network.node("ed-1");
    let ed2 = network.node("ed-2");
    let tbr_test = tbr.connect_device_test();
    let ed1_test = ed1.connect_device_test();
    let ed2_test = ed2.connect_device_test();

    // Use short lease and key-lease bounds so expiry runs promptly.
    tbr_test
        .set_srp_server_lease_config(
            lease_secs(LEASE),
            lease_secs(LEASE),
            lease_secs(KEY_LEASE),
            lease_secs(KEY_LEASE),
        )
        .await
        .expect("DeviceTest.SetSrpServerLeaseConfig FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("SetSrpServerLeaseConfig succeeds");

    register_srp_service(ed1, "ot-ed1", ed1_omr, "eddy", "_eddy._tcp", &[], 12331).await;
    wait_for_srp_client_service_state(ed1, "eddy", flowpan_test::SrpClientItemState::Registered)
        .await;

    // Removing the service leaves its key lease active until expiry.
    ed1_test
        .remove_srp_client_service("eddy", "_eddy._tcp")
        .await
        .expect("DeviceTest.RemoveSrpClientService FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("RemoveSrpClientService succeeds");
    let _deleted = wait_for_srp_server_service(
        tbr,
        "eddy._eddy._tcp.default.service.arpa.",
        "deleted/key-lease active",
        |svc| svc.deleted == Some(true),
    )
    .await;

    // Another client attempting to claim the same service before key-lease expiry must fail.
    let prev_dup = srp_client_counters(ed2)
        .await
        .rejected_duplicate
        .expect("SrpClientCounters.rejected_duplicate present");
    register_srp_service(ed2, "ot-ed2", ed2_omr, "eddy", "_eddy._tcp", &[], 12335).await;
    let _dup = wait_for_srp_client_rejection(ed2, "eddy", prev_dup).await;

    ed2_test
        .clear_srp_client_service("eddy", "_eddy._tcp")
        .await
        .expect("DeviceTest.ClearSrpClientService FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("ClearSrpClientService succeeds");

    // Wait for the key lease to expire (entry disappears from SRP server telemetry).
    wait_for_srp_server_service_absent(tbr, "eddy._eddy._tcp.default.service.arpa.").await;

    // Once the key lease has expired, the second client succeeds in claiming the name.
    ed2_test
        .add_srp_client_service(&flowpan_test::DeviceTestAddSrpClientServiceRequest {
            instance_name: Some("eddy".to_string()),
            service_name: Some("_eddy._tcp".to_string()),
            port: Some(12331),
            ..Default::default()
        })
        .await
        .expect("DeviceTest.AddSrpClientService FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("AddSrpClientService succeeds");
    wait_for_srp_client_service_state(ed2, "eddy", flowpan_test::SrpClientItemState::Registered)
        .await;
    let entry = wait_for_srp_server_service(
        tbr,
        "eddy._eddy._tcp.default.service.arpa.",
        "active after reclaim",
        |svc| svc.deleted == Some(false),
    )
    .await;
    assert_eq!(
        entry.host.and_then(|host| host.name).as_deref(),
        Some("ot-ed2.default.service.arpa.")
    );

    network.shutdown().await;
}

/// TC2.1.5.9: Updating the SRP server lease interval preserves accepted leases on existing
/// unrefreshed services while applying the new bound to new registrations and refreshes.
///
/// Uses shortened server lease bounds so expiry of refreshed services runs promptly.
#[fuchsia::test]
async fn server_lease_interval_update_preserves_existing_and_applies_to_new_and_refreshed() {
    const INITIAL_LEASE: zx::MonotonicDuration = zx::MonotonicDuration::from_minutes(10);
    const UPDATED_LEASE: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(20);
    const MIN_KEY_LEASE: zx::MonotonicDuration = zx::MonotonicDuration::from_hours(24);
    const MAX_KEY_LEASE: zx::MonotonicDuration = zx::MonotonicDuration::from_hours(14 * 24);

    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (network, ed1_omr, ed2_omr) = setup_tbr_and_two_eds(&sandbox).await;
    let tbr = network.node("tbr-1");
    let ed1 = network.node("ed-1");
    let ed2 = network.node("ed-2");
    let tbr_test = tbr.connect_device_test();
    let ed1_test = ed1.connect_device_test();
    let ed2_test = ed2.connect_device_test();

    tbr_test
        .set_srp_server_lease_config(
            lease_secs(INITIAL_LEASE),
            lease_secs(INITIAL_LEASE),
            lease_secs(MIN_KEY_LEASE),
            lease_secs(MAX_KEY_LEASE),
        )
        .await
        .expect("DeviceTest.SetSrpServerLeaseConfig FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("SetSrpServerLeaseConfig succeeds");

    register_srp_service(ed1, "ot-ed1", ed1_omr, "existing", "_existing._tcp", &[], 12351).await;
    register_srp_service(ed2, "ot-ed2", ed2_omr, "refreshed", "_refreshed._tcp", &[], 12352).await;
    wait_for_srp_client_service_state(
        ed1,
        "existing",
        flowpan_test::SrpClientItemState::Registered,
    )
    .await;
    wait_for_srp_client_service_state(
        ed2,
        "refreshed",
        flowpan_test::SrpClientItemState::Registered,
    )
    .await;

    let existing_before = wait_for_srp_server_service(
        tbr,
        "existing._existing._tcp.default.service.arpa.",
        "initial registration",
        |svc| svc.deleted == Some(false),
    )
    .await;
    assert_eq!(existing_before.lease, Some(INITIAL_LEASE.into_nanos()));
    let refreshed_before = wait_for_srp_server_service(
        tbr,
        "refreshed._refreshed._tcp.default.service.arpa.",
        "initial registration",
        |svc| svc.deleted == Some(false),
    )
    .await;
    assert_eq!(refreshed_before.lease, Some(INITIAL_LEASE.into_nanos()));

    // Clear `existing` locally so adding `newer` on `ed-1` does not refresh `existing`.
    ed1_test
        .clear_srp_client_service("existing", "_existing._tcp")
        .await
        .expect("DeviceTest.ClearSrpClientService FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("ClearSrpClientService succeeds");

    // Lower server lease to `UPDATED_LEASE`.
    tbr_test
        .set_srp_server_lease_config(
            lease_secs(UPDATED_LEASE),
            lease_secs(UPDATED_LEASE),
            lease_secs(MIN_KEY_LEASE),
            lease_secs(MAX_KEY_LEASE),
        )
        .await
        .expect("DeviceTest.SetSrpServerLeaseConfig FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("SetSrpServerLeaseConfig succeeds");

    // New service receives the updated lease.
    ed1_test
        .add_srp_client_service(&flowpan_test::DeviceTestAddSrpClientServiceRequest {
            instance_name: Some("newer".to_string()),
            service_name: Some("_newer._tcp".to_string()),
            port: Some(12345),
            ..Default::default()
        })
        .await
        .expect("DeviceTest.AddSrpClientService FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("AddSrpClientService succeeds");
    wait_for_srp_client_service_state(ed1, "newer", flowpan_test::SrpClientItemState::Registered)
        .await;
    let newer_entry = wait_for_srp_server_service(
        tbr,
        "newer._newer._tcp.default.service.arpa.",
        "new registration with updated lease",
        |svc| svc.deleted == Some(false),
    )
    .await;
    assert_eq!(newer_entry.lease, Some(UPDATED_LEASE.into_nanos()));

    // Refreshing an existing service (`refreshed`) picks up the updated lease.
    ed2_test.stop_srp_client().await.expect("DeviceTest.StopSrpClient FIDL call succeeds");
    let prev_success =
        srp_client_counters(ed2).await.success.expect("SrpClientCounters.success present");
    ed2_test
        .set_srp_client_auto_start_mode(true)
        .await
        .expect("DeviceTest.SetSrpClientAutoStartMode FIDL call succeeds");
    let _refreshed =
        wait_for_srp_client_counter_gt(ed2, "success", |c| c.success, prev_success).await;
    let refreshed_after =
        find_srp_server_service(tbr, "refreshed._refreshed._tcp.default.service.arpa.")
            .await
            .expect("refreshed service present on SRP server");
    assert_eq!(refreshed_after.deleted, Some(false));
    assert_eq!(refreshed_after.lease, Some(UPDATED_LEASE.into_nanos()));

    // Stop `ed-2`'s SRP client and wait for `refreshed`'s updated lease to expire while `newer`
    // keeps `ot-ed1` alive via auto-renewal. Once expired, `existing` (never refreshed after
    // being cleared locally) must still be active with its original `INITIAL_LEASE` lease.
    ed2_test.stop_srp_client().await.expect("DeviceTest.StopSrpClient FIDL call succeeds");
    let _expired = wait_for_srp_server_service(
        tbr,
        "refreshed._refreshed._tcp.default.service.arpa.",
        "expired after stop",
        |svc| svc.deleted == Some(true),
    )
    .await;
    assert_matches!(
        find_srp_server_service(tbr, "existing._existing._tcp.default.service.arpa.").await,
        Some(flowpan_experimental::SrpServerService {
            deleted: Some(false),
            lease: Some(lease),
            ..
        }) if lease == INITIAL_LEASE.into_nanos()
    );
    assert_matches!(
        find_srp_server_service(tbr, "newer._newer._tcp.default.service.arpa.").await,
        Some(flowpan_experimental::SrpServerService {
            deleted: Some(false),
            lease: Some(lease),
            ..
        }) if lease == UPDATED_LEASE.into_nanos()
    );

    network.shutdown().await;
}

/// Not in the test plan: exercises stopping and restarting an SRP client within its lease
/// (preserving and periodically renewing all services), while restarting after expiry fails with a
/// duplicate conflict once another node claims one service and succeeds for the remaining
/// unconflicted service after clearing the conflicted one.
///
/// Adapted from test plan case 2.1.5.10, but uses non-sleepy `EndDevice` (MED) nodes instead of
/// SEDs because `ot-rcp-fuchsia` does not support SED/CSL, uses shortened server lease and
/// key-lease bounds so expiry and renewal run promptly, and clears the conflicted service before
/// verifying the remaining service registers.
#[fuchsia::test]
async fn client_stop_and_restart_renews_within_lease_and_conflicts_after_expiry() {
    const SERVER_LEASE: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(15);
    const KEY_LEASE: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(15);
    const STOPPED_WAIT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(2);

    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (network, ed1_omr, ed2_omr) = setup_tbr_and_two_eds(&sandbox).await;
    let tbr = network.node("tbr-1");
    let ed1 = network.node("ed-1");
    let ed2 = network.node("ed-2");
    let tbr_test = tbr.connect_device_test();
    let ed1_test = ed1.connect_device_test();

    // Use short server lease and key-lease bounds so expiry and renewal run promptly.
    tbr_test
        .set_srp_server_lease_config(
            lease_secs(SERVER_LEASE),
            lease_secs(SERVER_LEASE),
            lease_secs(KEY_LEASE),
            lease_secs(KEY_LEASE),
        )
        .await
        .expect("DeviceTest.SetSrpServerLeaseConfig FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("SetSrpServerLeaseConfig succeeds");

    register_srp_service(ed1, "ot-ed1", ed1_omr, "shared", "_shared._tcp", &[], 12351).await;
    ed1_test
        .add_srp_client_service(&flowpan_test::DeviceTestAddSrpClientServiceRequest {
            instance_name: Some("unique".to_string()),
            service_name: Some("_unique._tcp".to_string()),
            port: Some(12352),
            ..Default::default()
        })
        .await
        .expect("DeviceTest.AddSrpClientService FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("AddSrpClientService succeeds");
    wait_for_srp_client_service_state(ed1, "shared", flowpan_test::SrpClientItemState::Registered)
        .await;
    wait_for_srp_client_service_state(ed1, "unique", flowpan_test::SrpClientItemState::Registered)
        .await;

    // Phase 1: stop client within the server lease window; both services must remain active on the
    // server while stopped, then renew automatically upon restart.
    ed1_test.stop_srp_client().await.expect("DeviceTest.StopSrpClient FIDL call succeeds");
    info!("waiting {STOPPED_WAIT:?} while ed-1 SRP client is stopped within its lease");
    fasync::Timer::new(fasync::MonotonicInstant::after(STOPPED_WAIT)).await;
    assert_matches!(
        find_srp_server_service(tbr, "shared._shared._tcp.default.service.arpa.").await,
        Some(flowpan_experimental::SrpServerService { deleted: Some(false), .. })
    );
    assert_matches!(
        find_srp_server_service(tbr, "unique._unique._tcp.default.service.arpa.").await,
        Some(flowpan_experimental::SrpServerService { deleted: Some(false), .. })
    );

    let prev_success =
        srp_client_counters(ed1).await.success.expect("SrpClientCounters.success present");
    ed1_test
        .set_srp_client_auto_start_mode(true)
        .await
        .expect("DeviceTest.SetSrpClientAutoStartMode FIDL call succeeds");
    // First success confirms the immediate re-registration on restart; the second confirms the
    // periodic lease renewal timer fires afterward (`SERVER_LEASE / 2`).
    let restarted =
        wait_for_srp_client_counter_gt(ed1, "success", |c| c.success, prev_success).await;
    let _renewed = wait_for_srp_client_counter_gt(ed1, "success", |c| c.success, restarted).await;

    wait_for_srp_client_service_state(ed1, "shared", flowpan_test::SrpClientItemState::Registered)
        .await;
    wait_for_srp_client_service_state(ed1, "unique", flowpan_test::SrpClientItemState::Registered)
        .await;
    assert_matches!(
        find_srp_server_service(tbr, "shared._shared._tcp.default.service.arpa.").await,
        Some(flowpan_experimental::SrpServerService { deleted: Some(false), .. })
    );
    assert_matches!(
        find_srp_server_service(tbr, "unique._unique._tcp.default.service.arpa.").await,
        Some(flowpan_experimental::SrpServerService { deleted: Some(false), .. })
    );

    // Phase 2: stop client and wait until lease and key-lease expire on the server.
    ed1_test.stop_srp_client().await.expect("DeviceTest.StopSrpClient FIDL call succeeds");
    wait_for_srp_server_service_absent(tbr, "shared._shared._tcp.default.service.arpa.").await;
    wait_for_srp_server_service_absent(tbr, "unique._unique._tcp.default.service.arpa.").await;

    // Another node claims `shared._shared._tcp`.
    register_srp_service(ed2, "ot-ed2", ed2_omr, "shared", "_shared._tcp", &[], 12360).await;
    wait_for_srp_client_service_state(ed2, "shared", flowpan_test::SrpClientItemState::Registered)
        .await;

    // Restarting `ed-1` hits a duplicate conflict on `shared` while `ed-2` keeps ownership.
    let prev_dup = srp_client_counters(ed1)
        .await
        .rejected_duplicate
        .expect("SrpClientCounters.rejected_duplicate present");
    ed1_test
        .set_srp_client_auto_start_mode(true)
        .await
        .expect("DeviceTest.SetSrpClientAutoStartMode FIDL call succeeds");
    let _dup = wait_for_srp_client_rejection(ed1, "shared", prev_dup).await;

    let claimed = find_srp_server_service(tbr, "shared._shared._tcp.default.service.arpa.")
        .await
        .expect("ed-2's shared service remains registered");
    assert_eq!(claimed.deleted, Some(false));
    assert_eq!(
        claimed.host.and_then(|host| host.name).as_deref(),
        Some("ot-ed2.default.service.arpa.")
    );

    // Clearing the conflicted service lets `ed-1`'s non-conflicting `unique` service register.
    ed1_test
        .clear_srp_client_service("shared", "_shared._tcp")
        .await
        .expect("DeviceTest.ClearSrpClientService FIDL call succeeds")
        .map_err(zx::Status::err_from_raw)
        .expect("ClearSrpClientService succeeds");
    wait_for_srp_client_service_state(ed1, "unique", flowpan_test::SrpClientItemState::Registered)
        .await;
    let unique = wait_for_srp_server_service(
        tbr,
        "unique._unique._tcp.default.service.arpa.",
        "registered after clearing conflict",
        |svc| svc.deleted == Some(false),
    )
    .await;
    assert_eq!(
        unique.host.and_then(|host| host.name).as_deref(),
        Some("ot-ed1.default.service.arpa.")
    );

    network.shutdown().await;
}
