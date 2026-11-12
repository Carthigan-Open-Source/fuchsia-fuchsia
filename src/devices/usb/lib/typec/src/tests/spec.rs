// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tests for behavior the USB Type-C (R2.5) spec requires.

use super::*;
use CcPinState::{SnkDefault, SnkPower1_5, SnkPower3_0};

const SNK_CC1: CcStatus = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
const SNK_CC1_3A0: CcStatus = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open);
const SRC_CC1: CcStatus = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
const OPEN: CcStatus = CcStatus::new(CcPinState::Open, CcPinState::Open);
/// A DTS Source advertising Default USB Power (R2.5 Table B-2: `Rp` for 3 A and 1.5 A).
const DTS_DEFAULT: CcStatus = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkPower1_5);
/// Creates a zero-debounce fake entered into `Unattached`.
async fn unattached(scope: &fasync::Scope) -> Arc<FakeTcpc> {
    let tcpc = FakeTcpc::new(scope, OPEN);
    tcpc.sync_initial_state(None).await.unwrap();
    tcpc
}

/// Drives a CC change to `cc` and waits for any debounce to finish.
async fn settle(tcpc: &Arc<FakeTcpc>, cc: CcStatus) {
    tcpc.set_cc(cc);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
}

/// Verifies that a DTS Source's current is decoded from its pair of `Rp` values (R2.5 §B.2.4.2.1
/// Table B-2), with any other pair meaning Default USB Power (§B.2.4.2.2.1).
#[fuchsia::test]
fn test_dts_source_current_per_table_b2() {
    for (cc1, cc2, expected) in [
        (SnkPower3_0, SnkPower1_5, RpValue::Default),
        (SnkPower1_5, SnkPower3_0, RpValue::Default),
        (SnkPower1_5, SnkDefault, RpValue::Rp1_5A),
        (SnkPower3_0, SnkDefault, RpValue::Rp3_0A),
        (SnkDefault, SnkPower3_0, RpValue::Rp3_0A),
        (SnkPower3_0, SnkPower3_0, RpValue::Default),
    ] {
        assert_eq!(CcStatus::new(cc1, cc2).sink_rp_level(), Some(expected), "{cc1:?}/{cc2:?}");
    }
    assert_eq!(SNK_CC1_3A0.sink_rp_level(), Some(RpValue::Rp3_0A));
    assert_eq!(SRC_CC1.sink_rp_level(), None);
}

/// Verifies that both `Attached.SNK` and `DebugAccessory.SNK` survive CC pins dropping their `Rp`
/// while VBUS stays present and exit only on VBUS loss (R2.5 §4.5.2.2.5.2, §4.5.2.2.19.2).
#[fuchsia::test]
async fn test_debug_accessory_exits_only_on_vbus_loss() {
    let scope = fasync::Scope::new();
    let tcpc = unattached(&scope).await;
    settle(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    tcpc.events.lock().clear();

    settle(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(tcpc.events.lock().is_empty());
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(tcpc.typec_state().is_unattached());
    tcpc.set_vbus_present(true);

    settle(&tcpc, DTS_DEFAULT).await;
    assert_eq!(tcpc.typec_state(), TypecState::DebugAccessorySnk);
    tcpc.events.lock().clear();

    settle(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::DebugAccessorySnk);
    settle(&tcpc, CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open)).await;
    assert_eq!(tcpc.typec_state(), TypecState::DebugAccessorySnk);
    assert!(tcpc.events.lock().is_empty());

    // VBUS loss detaches to `Unattached.SNK`; the `Rp` still on CC1 then re-enters
    // `AttachWait.SNK`.
    tcpc.set_vbus_present(false);
    tcpc.handle_vbus_change(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(tcpc.events.lock().iter().filter(|e| e.starts_with("detached")).count(), 1);
}

/// Verifies that `RpValue::typec_current_ua` reports USB Type-C Current @ 1.5 A and 3.0 A, and
/// no fixed current for Default USB Power (R2.5 §4.6.2.1, Table 4-20).
#[fuchsia::test]
fn test_typec_current_per_table_4_20() {
    assert_eq!(RpValue::Default.typec_current_ua(), None);
    assert_eq!(RpValue::Rp1_5A.typec_current_ua(), Some(1_500_000));
    assert_eq!(RpValue::Rp3_0A.typec_current_ua(), Some(3_000_000));
}
