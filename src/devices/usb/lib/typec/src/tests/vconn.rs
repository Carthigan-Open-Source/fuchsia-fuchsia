// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! VCONN sourcing, fault handling, and R2.5 Table 4-34 `tErrorRecovery` minimum tests.

use super::*;
use crate::port::T_ERROR_RECOVERY_VCONN_MIN;
use fconnector::Orientation;
use std::sync::atomic::AtomicUsize;

const SRC_RD_RA_CC1: CcStatus = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRa);
const SRC_RD_RA_CC2: CcStatus = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRd);
const DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(300);
const ONE_MS: zx::BootDuration = zx::BootDuration::from_millis(1);

async fn unattached_vconn_tcpc(
    scope: &fasync::Scope,
    port_type: PortType,
    vconn_source: bool,
) -> Arc<FakeTcpc> {
    let tcpc = FakeTcpc::new_with_config(
        scope,
        TypecConfig::new()
            .with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_role_control_settle(zx::BootDuration::ZERO)
            .with_rp_value_change(zx::BootDuration::ZERO)
            .with_vsafe0v_debounce(zx::BootDuration::ZERO)
            .with_discharge_timeout(zx::BootDuration::INFINITE)
            .with_port_type(port_type)
            .with_vconn_source(vconn_source),
        OPEN,
    );
    tcpc.sync_initial_state(None).await.unwrap();
    if vconn_source {
        assert_eq!(tcpc.vconn_writes(), vec![None]);
    } else {
        assert!(tcpc.vconn_writes().is_empty());
    }
    tcpc.clear_vconn_writes();
    tcpc
}

/// Port controller that supports `write_role_control` and `write_vbus_source`, leaving
/// `write_vconn` at the trait's default implementation.
struct DefaultVconnDriver {
    cc: Arc<Mutex<CcStatus>>,
    vbus_sourced: Arc<AtomicBool>,
    vbus_enable_calls: Arc<AtomicUsize>,
    vsafe0v: Arc<AtomicBool>,
}

struct DefaultVconnTcpc {
    handle: TestPort<DefaultVconnDriver>,
    cc: Arc<Mutex<CcStatus>>,
    vbus_sourced: Arc<AtomicBool>,
    vbus_enable_calls: Arc<AtomicUsize>,
    vsafe0v: Arc<AtomicBool>,
}

impl std::ops::Deref for DefaultVconnTcpc {
    type Target = TestPort<DefaultVconnDriver>;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl DefaultVconnTcpc {
    fn new(scope: &fasync::Scope) -> Self {
        let cc = Arc::new(Mutex::new(OPEN));
        let vbus_sourced = Arc::new(AtomicBool::new(false));
        let vbus_enable_calls = Arc::new(AtomicUsize::new(0));
        let vsafe0v = Arc::new(AtomicBool::new(true));
        let config = TypecConfig::new()
            .with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_cc_debounce(zx::BootDuration::ZERO)
            .with_role_control_settle(zx::BootDuration::ZERO)
            .with_vsafe0v_debounce(zx::BootDuration::ZERO)
            .with_discharge_timeout(zx::BootDuration::INFINITE);
        let handle = spawn_test_port(
            &scope.to_handle(),
            config,
            DefaultVconnDriver {
                cc: Arc::clone(&cc),
                vbus_sourced: Arc::clone(&vbus_sourced),
                vbus_enable_calls: Arc::clone(&vbus_enable_calls),
                vsafe0v: Arc::clone(&vsafe0v),
            },
        );
        Self { handle, cc, vbus_sourced, vbus_enable_calls, vsafe0v }
    }
}

impl PortController for DefaultVconnDriver {
    async fn read_cc_status(&mut self) -> Result<CcStatus> {
        Ok(*self.cc.lock())
    }
    async fn is_vbus_safe0v(&mut self) -> Result<bool> {
        Ok(self.vsafe0v.load(Ordering::SeqCst))
    }
    async fn is_vbus_present(&mut self) -> Result<bool> {
        Ok(false)
    }
    async fn write_role_control(&mut self, _role: RoleControl) -> Result<()> {
        Ok(())
    }
    async fn write_vbus_source(&mut self, enable: bool) -> Result<()> {
        if enable {
            self.vbus_enable_calls.fetch_add(1, Ordering::SeqCst);
        }
        self.vbus_sourced.store(enable, Ordering::SeqCst);
        Ok(())
    }
}

impl Typec for DefaultVconnDriver {
    async fn on_partner_attached(
        &mut self,
        _partner: AttachInfo,
        _wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        Ok(())
    }
    async fn on_partner_detached(&mut self, _wake_lease: Option<&zx::EventPair>) {}
}

/// Verifies that VCONN sourcing stays disabled by default even when an active cable (`SRC.Rd` +
/// `SRC.Ra`) attaches in `Attached.SRC`.
#[fuchsia::test]
async fn test_vconn_disabled_by_default() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), false).await;

    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.orientation(), Some(Orientation::Normal));
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.hw().hw_vconn, None);
    assert!(tcpc.vconn_writes().is_empty());
    tcpc.assert_tcpci_invariants();
}

/// Verifies that with `with_vconn_source(true)`, `Attached.SRC` enables VCONN before VBUS only
/// when `SRC.Ra` is present on the inactive CC pin, passes plug orientation to `write_vconn`, and
/// cuts VCONN on unplug, `set_enabled(false)`, `set_port_type(PortType::Sink)`,
/// `handle_vbus_fault`, and `recover_from_reset`.
#[fuchsia::test]
async fn test_vconn_enabled_for_active_cable_and_cut_across_teardowns() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;

    // 1. Plain Sink (`SRC.Rd` + `Open`) does not enable VCONN.
    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(!tcpc.is_vconn_enabled());
    assert!(tcpc.vconn_writes().is_empty());
    settle_cc(&tcpc, OPEN).await;

    // 2. Active cable on CC1/CC2 enables VCONN before VBUS (and before `on_partner_attached`) and
    // cuts it on unplug.
    tcpc.clear_hw_writes();
    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(tcpc.orientation(), Some(Orientation::Normal));
    assert!(tcpc.is_vconn_enabled());
    assert_eq!(tcpc.hw().hw_vconn, Some(true));
    assert_eq!(tcpc.vconn_writes(), vec![Some(Orientation::Normal)]);
    let writes = tcpc.hw_writes();
    let vconn_pos =
        writes.iter().position(|w| matches!(w, HwWrite::Vconn(Some(Orientation::Normal)))).unwrap();
    let source_pos = writes.iter().position(|w| matches!(w, HwWrite::Source(true))).unwrap();
    assert!(vconn_pos < source_pos, "expected VCONN before VBUS: {writes:?}");
    tcpc.assert_tcpci_invariants();

    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.hw().hw_vconn, Some(false));
    assert_eq!(tcpc.vconn_writes(), vec![Some(Orientation::Normal), None]);

    // 3. Reversed orientation (`SrcRa + SrcRd`) + `set_enabled(false)` cuts VCONN.
    settle_cc(&tcpc, SRC_RD_RA_CC2).await;
    assert_eq!(tcpc.orientation(), Some(Orientation::Reverse));
    assert_eq!(tcpc.vconn_writes().last(), Some(&Some(Orientation::Reverse)));
    assert!(tcpc.is_vconn_enabled());
    tcpc.set_enabled(false, None).await.unwrap();
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.hw().hw_vconn, Some(false));
    tcpc.set_enabled(true, None).await.unwrap();

    // 4. `set_port_type(PortType::Sink)` cuts VCONN.
    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert!(tcpc.is_vconn_enabled());
    tcpc.set_port_type(PortType::Sink, None).await.unwrap();
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.hw().hw_vconn, Some(false));
    tcpc.set_port_type(PortType::Drp(TryRole::None), None).await.unwrap();

    // 5. `handle_vbus_fault` cuts VCONN and holds the partner until unplug.
    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert!(tcpc.is_vconn_enabled());
    tcpc.handle_vbus_fault(None).await.unwrap();
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.hw().hw_vconn, Some(false));
    settle_cc(&tcpc, OPEN).await;

    // 6. `recover_from_reset` cuts VCONN before `on_port_reset`.
    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert!(tcpc.is_vconn_enabled());
    tcpc.set_cc(OPEN);
    tcpc.recover_from_reset(None).await.unwrap();
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.hw().hw_vconn, None);
    assert_eq!(tcpc.vconn_writes().last(), Some(&None));
    tcpc.assert_tcpci_invariants();
}

/// Verifies that enabling `with_vconn_source(true)` without overriding
/// `PortController::write_vconn` fails `Attached.SRC` before VBUS is energized and holds the
/// partner in `AttachWait.SRC`.
#[fuchsia::test(logging = false)]
async fn test_default_write_vconn_refuses_attach_before_sourcing_vbus() {
    let scope = fasync::Scope::new();
    let tcpc = DefaultVconnTcpc::new(&scope);
    tcpc.sync_initial_state(None).await.unwrap();

    tcpc.vsafe0v.store(false, Ordering::SeqCst);
    *tcpc.cc.lock() = SRC_RD_RA_CC1;
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    tcpc.vsafe0v.store(true, Ordering::SeqCst);
    let err = tcpc.handle_vbus_change(None).await.unwrap_err();
    assert!(err.to_string().contains("write_vconn"), "{err:#}");
    assert_eq!(tcpc.vbus_enable_calls.load(Ordering::SeqCst), 0);
    assert!(!tcpc.vbus_sourced.load(Ordering::SeqCst));
    assert!(!tcpc.status().vconn_enabled);
    assert_eq!(tcpc.status().state, TypecState::AttachWaitSrc);
    assert_eq!(tcpc.test_state().telemetry.source_attach_failure_count, 1);
}

/// Verifies that VCONN enable failures roll back cleanly without energizing VBUS, and that a stuck
/// VCONN disable self-disables (`Disabled`) and recovers once alerts and `set_enabled(true)` run.
#[fuchsia::test(logging = false)]
fn test_vconn_enable_failure_and_stuck_disable_recovery() {
    // 1. `write_vconn(Some(..))` fails after energizing hardware, recovery cut succeeds before
    // VBUS is enabled, and the 240 ms VCONN recovery floor stays armed across disable -> enable.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Drp(TryRole::None))
                .with_vconn_source(true)
                .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
        });
        h.sync(None).unwrap();
        h.tcpc.set_vsafe0v(false);
        h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
        h.tcpc.clear_hw_writes();
        h.tcpc.on_write_vconn(|orientation, hw| {
            if orientation.is_some() {
                hw.hw_vconn = Some(true);
                return Some(Err(anyhow::anyhow!("simulated VCONN enable failure")));
            }
            None
        });
        h.tcpc.set_vsafe0v(true);

        assert!(h.vbus_alert(None).is_err());
        assert!(!h.tcpc.is_vconn_enabled());
        assert_eq!(h.tcpc.hw().hw_vconn, Some(false));
        assert!(!h.tcpc.is_vbus_source_enabled());
        assert!(!h.tcpc.hw_writes().contains(&HwWrite::Source(true)));
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachWaitSrc);
        assert_eq!(h.tcpc.telemetry().source_attach_failure_count, 1);
        assert!(h.tcpc.events().is_empty());
        assert_eq!(h.tcpc.hw().unattached_count, 1);
        h.tcpc.assert_tcpci_invariants();

        // Hardware may have energized VCONN briefly before failing, so disabling and re-enabling
        // enforces the full 240 ms `tErrorRecovery` minimum.
        h.tcpc.clear_hooks();
        h.tcpc.set_cc(OPEN);
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
        let tcpc_enable = Arc::clone(&h.tcpc);
        let mut enable = pin!(tcpc_enable.set_enabled(true, None));
        assert!(h.exec.run_until_stalled(&mut enable).is_pending());
        assert!(!h.advance(T_ERROR_RECOVERY_VCONN_MIN - ONE_MS));
        assert!(h.tcpc.is_disabled());
        h.advance_to_expiry(ONE_MS);
        assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
        assert!(!h.tcpc.is_disabled());
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        h.cancel_scope();
    }

    // 2. Recovery `write_vconn(None)` also fails -> self-disabled -> `set_enabled(true)` cuts
    // VCONN before entering `EnableHold` and re-enables once `tErrorRecovery` elapses.
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None)).with_vconn_source(true)
    });
    h.sync(None).unwrap();
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    h.tcpc.on_write_vconn(|orientation, hw| {
        if orientation.is_some() {
            hw.hw_vconn = Some(true);
            return Some(Err(anyhow::anyhow!("simulated VCONN enable failure")));
        }
        None
    });
    h.tcpc.hw().faults.vconn_disable = Fault::Always;
    h.tcpc.set_vsafe0v(true);

    assert!(h.vbus_alert(None).is_err());
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vconn_enabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.telemetry().source_stuck_count, 1);
    h.tcpc.assert_event_count(
        |e| {
            matches!(
                e,
                CallbackEvent::PortDisabled {
                    reason: DisableReason::SourceStuck {
                        detached_partner: false,
                        vbus_source_enabled: false,
                        vconn_enabled: true,
                    },
                    ..
                }
            )
        },
        1,
    );
    h.tcpc.assert_tcpci_invariants();

    // Clearing the fault and calling `set_enabled(true)` cuts VCONN and re-enables (with zero
    // `tErrorRecovery` configured by the harness).
    h.tcpc.clear_hooks();
    h.tcpc.hw().faults.vconn_disable = Fault::Ok;
    h.tcpc.set_cc(OPEN);
    let tcpc_enable = Arc::clone(&h.tcpc);
    h.run(async move { tcpc_enable.set_enabled(true, None).await }).unwrap();
    assert!(!h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vconn_enabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.hw().hw_vconn, Some(false));
    h.cancel_scope();
}

/// Verifies that VCONN disable failures during detach or `recover_from_reset` self-disable the
/// port, do not double-count `source_stuck_count` on subsequent resets while disabled, and
/// clear cleanly once VCONN disable succeeds.
#[fuchsia::test(logging = false)]
async fn test_vconn_disable_failure_on_detach_and_reset_recovery() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;

    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert!(tcpc.is_vconn_enabled());

    tcpc.hw().faults.vconn_disable = Fault::Always;
    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::Disabled);
    assert!(tcpc.is_vconn_enabled());
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.telemetry().source_stuck_count, 1);
    tcpc.assert_event_count(
        |e| {
            matches!(
                e,
                CallbackEvent::PortDisabled {
                    reason: DisableReason::SourceStuck {
                        detached_partner: true,
                        vbus_source_enabled: false,
                        vconn_enabled: true,
                    },
                    ..
                }
            )
        },
        1,
    );
    tcpc.assert_tcpci_invariants();

    // `recover_from_reset` while already `Disabled` with stuck VCONN does not double-count.
    assert!(tcpc.recover_from_reset(None).await.is_err());
    assert_eq!(tcpc.telemetry().source_stuck_count, 1);
    assert!(tcpc.is_vconn_enabled());

    // `set_enabled(true)` fails while VCONN stays stuck and succeeds once cleared.
    assert!(tcpc.set_enabled(true, None).await.is_err());
    assert!(tcpc.is_disabled());
    assert_eq!(tcpc.telemetry().enable_failure_count, 1);

    tcpc.hw().faults.vconn_disable = Fault::Ok;
    tcpc.set_vsafe0v(false);
    // `handle_vbus_change` retries stuck VCONN cut without spuriously arming VBUS discharge.
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(!tcpc.is_vconn_enabled());
    assert!(!tcpc.is_vbus_discharge_armed());
    tcpc.set_enabled(true, None).await.unwrap();
    assert!(!tcpc.is_disabled());
}

/// Verifies that `handle_vconn_fault` stops VCONN without dropping VBUS or `Attached.SRC`, records
/// `vconn_enabled` / `vconn_fault_count` in Inspect, ignores faults when VCONN is off, and cuts
/// stuck VCONN while `Disabled`.
#[fuchsia::test(logging = false)]
async fn test_handle_vconn_fault_and_inspect() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;
    let inspector = fuchsia_inspect::Inspector::default();

    // No-op when VCONN is off.
    tcpc.handle_vconn_fault(None).await.unwrap();
    assert_eq!(tcpc.telemetry().vconn_fault_count, 0);

    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    tcpc.record_typec_inspect(inspector.root());
    assert_data_tree!(inspector, root: contains {
        vconn_enabled: true,
        vconn_fault_count: 0u64,
    });

    tcpc.clear_events();
    tcpc.handle_vconn_fault(None).await.unwrap();
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.hw().hw_vconn, Some(false));
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.events().is_empty());

    let fault_inspector = fuchsia_inspect::Inspector::default();
    tcpc.record_typec_inspect(fault_inspector.root());
    assert_data_tree!(fault_inspector, root: contains {
        vconn_enabled: false,
        vconn_fault_count: 1u64,
    });

    // Repeated fault while VCONN is already off does not double-count.
    tcpc.handle_vconn_fault(None).await.unwrap();
    assert_eq!(tcpc.telemetry().vconn_fault_count, 1);

    // Stuck VCONN while `Disabled`: `FORCE_OPEN` clears attached state best-effort, and
    // `handle_vconn_fault` retries turning VCONN off once cleared.
    settle_cc(&tcpc, OPEN).await;
    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    tcpc.hw().faults.vconn_disable = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.is_disabled() && tcpc.is_vconn_enabled());
    assert!(!tcpc.hw().hw_attached_configured);
    tcpc.hw().faults.vconn_disable = Fault::Ok;
    tcpc.handle_vconn_fault(None).await.unwrap();
    assert!(!tcpc.is_vconn_enabled());
    assert!(!tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.telemetry().vconn_fault_count, 2);

    // If `clear_attached` also failed while forcing `FORCE_OPEN`, a subsequent VBUS alert still
    // clears attached state via `retry_stuck_sources` after `handle_vconn_fault` cuts VCONN.
    tcpc.set_cc(OPEN);
    tcpc.set_enabled(true, None).await.unwrap();
    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    tcpc.hw().faults.vconn_disable = Fault::Always;
    tcpc.hw().faults.clear_attached = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(tcpc.hw().hw_attached_configured);
    tcpc.hw().faults.vconn_disable = Fault::Ok;
    tcpc.handle_vconn_fault(None).await.unwrap();
    assert!(!tcpc.is_vconn_enabled());
    assert!(tcpc.hw().hw_attached_configured);
    assert_eq!(tcpc.telemetry().vconn_fault_count, 3);
    tcpc.hw().faults.clear_attached = Fault::Ok;
    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(!tcpc.hw().hw_attached_configured);
}

/// Verifies that R2.5 Table 4-34's 240 ms `tErrorRecovery` minimum applies when the port was
/// sourcing VCONN in the preceding state, clears the extension once settled without VCONN, after
/// normal unplug, or after `ErrorRecovery`, and preserves zero-duration test configs.
#[fuchsia::test(logging = false)]
fn test_t_error_recovery_240ms_after_vconn() {
    // 1. `Attached.SRC` (with VCONN) -> `set_enabled(false)` -> `set_enabled(true)` holds 240 ms,
    // then clears `was_sourcing_vconn` so the next `set_enabled` cycle holds `error_recovery` (100 ms).
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Drp(TryRole::None))
                .with_vconn_source(true)
                .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
        });
        h.sync(None).unwrap();
        h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
        assert!(h.tcpc.is_vconn_enabled());

        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
        h.tcpc.set_cc(OPEN);
        let tcpc_enable = Arc::clone(&h.tcpc);
        let mut enable = pin!(tcpc_enable.set_enabled(true, None));
        assert!(h.exec.run_until_stalled(&mut enable).is_pending());
        // Still blocked past `DEFAULT_T_ERROR_RECOVERY` (100 ms) until 240 ms completes.
        h.advance(T_ERROR_RECOVERY_VCONN_MIN - ONE_MS);
        assert!(h.tcpc.is_disabled());
        h.advance_to_expiry(ONE_MS);
        assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
        assert!(!h.tcpc.is_disabled());

        // Subsequent disable/enable without VCONN uses `DEFAULT_T_ERROR_RECOVERY` (100 ms).
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
        let tcpc_enable = Arc::clone(&h.tcpc);
        let mut enable = pin!(tcpc_enable.set_enabled(true, None));
        assert!(h.exec.run_until_stalled(&mut enable).is_pending());
        assert!(!h.advance(DEFAULT_T_ERROR_RECOVERY - ONE_MS));
        assert!(h.tcpc.is_disabled());
        h.advance_to_expiry(ONE_MS);
        assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
        h.cancel_scope();
    }

    // 2. Normal unplug clears `was_sourcing_vconn`, so disabling in `Unattached` uses 100 ms.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Drp(TryRole::None))
                .with_vconn_source(true)
                .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
        });
        h.sync(None).unwrap();
        h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
        assert!(h.tcpc.is_vconn_enabled());
        h.cc_alert(OPEN, None).unwrap();
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);

        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
        let tcpc_enable = Arc::clone(&h.tcpc);
        let mut enable = pin!(tcpc_enable.set_enabled(true, None));
        assert!(h.exec.run_until_stalled(&mut enable).is_pending());
        assert!(!h.advance(DEFAULT_T_ERROR_RECOVERY - ONE_MS));
        h.advance_to_expiry(ONE_MS);
        assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
        h.cancel_scope();
    }

    // 3. `handle_source_supply_lost` + `retry_source_attach` -> `AttachWait.SRC` discharge timeout ->
    // `ErrorRecovery` holds 240 ms.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Drp(TryRole::None))
                .with_vconn_source(true)
                .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
                .with_discharge_timeout(DISCHARGE_TIMEOUT)
                .with_bulk_discharge_timeout(zx::BootDuration::INFINITE)
        });
        h.sync(None).unwrap();
        h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
        assert!(h.tcpc.is_vconn_enabled());
        h.tcpc.set_vsafe0v(false);
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.handle_source_supply_lost(None).await }).unwrap();
        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.retry_source_attach(None).await }).unwrap();
        h.advance_to_expiry(DISCHARGE_TIMEOUT);
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        h.tcpc.set_cc(OPEN);
        assert!(!h.advance(T_ERROR_RECOVERY_VCONN_MIN - ONE_MS));
        assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
        h.advance_to_expiry(ONE_MS);
        assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
        assert!(!h.tcpc.test_state().was_sourcing_vconn);
        h.cancel_scope();
    }

    // 4. `with_error_recovery(ZERO)` preserves immediate enable even after a VCONN session.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Drp(TryRole::None))
                .with_vconn_source(true)
                .with_error_recovery(zx::BootDuration::ZERO)
        });
        h.sync(None).unwrap();
        h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
        assert!(h.tcpc.is_vconn_enabled());

        let tcpc = Arc::clone(&h.tcpc);
        h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
        h.tcpc.set_cc(OPEN);
        let tcpc_enable = Arc::clone(&h.tcpc);
        let mut enable = pin!(tcpc_enable.set_enabled(true, None));
        assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
        assert!(!h.tcpc.is_disabled());
        h.cancel_scope();
    }
}

/// Verifies that `recover_from_reset` succeeds without self-disabling when both VBUS and VCONN
/// were confirmed off before the reset even if post-reset disable writes fail, while still
/// self-disabling (`SourceStuck`) when VCONN was actively sourcing before the reset.
#[fuchsia::test(logging = false)]
async fn test_recover_from_reset_vbus_and_vconn_confirmed_off_vs_active() {
    let scope = fasync::Scope::new();

    // 1. Confirmed off in `Attached.SNK`: post-reset disable failures do not trip `SourceStuck`.
    let tcpc = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;
    settle_cc(&tcpc, SNK_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert!(!tcpc.is_vconn_enabled());
    tcpc.hw().faults.source_disable = Fault::Always;
    tcpc.hw().faults.vconn_disable = Fault::Always;
    tcpc.recover_from_reset(None).await.unwrap();
    tcpc.wait_for_debounce().await;
    assert!(!tcpc.is_disabled());
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSnk);
    assert_eq!(tcpc.telemetry().source_stuck_count, 0);

    // 2. Actively sourcing VCONN in `Attached.SRC`: post-reset VCONN cut failure still disables
    // with `SourceStuck` even when VBUS cut succeeds, and bleeds residual VBUS.
    let active = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;
    settle_cc(&active, SRC_RD_RA_CC1).await;
    assert_eq!(active.typec_state(), TypecState::AttachedSrc);
    assert!(active.is_vconn_enabled());
    active.hw().faults.vconn_disable = Fault::Always;
    active.set_vsafe0v(false);
    active.set_cc(OPEN);
    active.clear_hw_writes();
    assert!(active.recover_from_reset(None).await.is_err());
    assert_eq!(active.typec_state(), TypecState::Disabled);
    assert!(!active.is_vbus_source_enabled());
    assert!(active.is_vbus_discharge_armed());
    assert!(active.hw_writes().contains(&HwWrite::Discharge(true)));
    assert!(active.is_vconn_enabled());
    assert_eq!(active.telemetry().source_stuck_count, 1);
    active.assert_tcpci_invariants();
}

/// Verifies that `set_port_type(PortType::Sink)` tearing down a VCONN-sourcing `Attached.SRC`
/// session enforces the 240 ms `tErrorRecovery` floor (R2.5 Table 4-34) before exiting into
/// `Unattached.SNK` and clears `was_sourcing_vconn`.
#[fuchsia::test(logging = false)]
fn test_set_port_type_vconn_teardown_holds_240ms_error_recovery() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
    });
    h.sync(None).unwrap();

    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(h.tcpc.is_vconn_enabled());

    h.tcpc.set_cc(OPEN);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_port_type(PortType::Sink, None).await }).unwrap();
    assert!(!h.tcpc.is_vconn_enabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert!(h.tcpc.test_state().was_sourcing_vconn);

    // Still in `ErrorRecovery` past 100 ms `DEFAULT_T_ERROR_RECOVERY` until 240 ms elapses.
    assert!(!h.advance(T_ERROR_RECOVERY_VCONN_MIN - ONE_MS));
    assert_eq!(h.tcpc.typec_state(), TypecState::ErrorRecovery);

    h.advance_to_expiry(ONE_MS);
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::STATIC_RD));
    assert!(!h.tcpc.test_state().was_sourcing_vconn);
    h.cancel_scope();
}

/// Verifies that if `handle_vconn_fault` cannot stop VCONN while enabled, it cuts VBUS, detaches,
/// self-disables via `DisableReason::SourceStuck`, and recovers via alerts and `set_enabled`
/// once the fault clears, while a failing `handle_vconn_fault` when already `Disabled` does not
/// double-count `source_stuck_count`.
#[fuchsia::test(logging = false)]
fn test_vconn_fault_cut_failure_escalates_and_recovers() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
            .with_discharge_timeout(zx::BootDuration::INFINITE)
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(h.tcpc.is_vconn_enabled());
    assert!(h.tcpc.is_vbus_source_enabled());

    // Fails only the first 2 VCONN-disable calls (the `retry_once` inside `ensure_vconn_off`);
    // if `handle_vconn_fault`'s escalation path re-ran `ensure_vconn_off`, call 3 would turn VCONN
    // off and still self-disable as `SourceStuck`.
    let fault_disable_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&fault_disable_calls);
    h.tcpc.on_write_vconn(move |orientation, _hw| {
        if orientation.is_none() && calls.fetch_add(1, Ordering::SeqCst) < 2 {
            Some(Err(anyhow::anyhow!("simulated VCONN disable failure")))
        } else {
            None
        }
    });
    h.tcpc.clear_events();
    // Pin that stuck-VCONN fault escalation enters `Disabled` and writes `FORCE_OPEN` before
    // `on_partner_detached` runs.
    let tcpc_gate = Arc::clone(&h.tcpc);
    let (detach_hold, mut detach_started) =
        match h.exec.run_until_stalled(&mut pin!(tcpc_gate.detach_gate().arm())) {
            Poll::Ready(armed) => armed,
            Poll::Pending => panic!("detach gate should lock immediately"),
        };
    let tcpc = Arc::clone(&h.tcpc);
    let mut fault_fut = pin!(tcpc.handle_vconn_fault(None));
    assert!(h.exec.run_until_stalled(&mut fault_fut).is_pending());
    assert_matches!(detach_started.try_recv(), Ok(Some(())));
    assert_eq!(h.tcpc.typec_state(), TypecState::Disabled);
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    drop(detach_hold);
    assert_matches!(h.exec.run_until_stalled(&mut fault_fut), Poll::Ready(Err(_)));
    h.flush();
    assert_eq!(fault_disable_calls.load(Ordering::SeqCst), 2);
    h.tcpc.clear_hooks();
    h.tcpc.hw().faults.vconn_disable = Fault::Always;
    assert!(h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_vconn_enabled());
    assert_eq!(h.tcpc.role_control(), Some(RoleControl::FORCE_OPEN));
    assert_eq!(h.tcpc.telemetry().vconn_fault_count, 1);
    assert_eq!(h.tcpc.telemetry().source_stuck_count, 1);
    h.tcpc.assert_has_event(|e| *e == CallbackEvent::Detached { lease: false });
    h.tcpc.assert_event_count(
        |e| {
            matches!(
                e,
                CallbackEvent::PortDisabled {
                    reason: DisableReason::SourceStuck {
                        detached_partner: true,
                        vbus_source_enabled: false,
                        vconn_enabled: true,
                    },
                    lease: false,
                    ..
                }
            )
        },
        1,
    );

    // Repeating `handle_vconn_fault` while already `Disabled` counts the fault without
    // double-counting `source_stuck_count`.
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.handle_vconn_fault(None).await }).is_err());
    assert_eq!(h.tcpc.telemetry().vconn_fault_count, 2);
    assert_eq!(h.tcpc.telemetry().source_stuck_count, 1);

    h.tcpc.hw().faults.vconn_disable = Fault::Ok;
    h.tcpc.set_cc(OPEN);
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(!h.tcpc.is_vconn_enabled());
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");

    h.advance_to_expiry(T_ERROR_RECOVERY_VCONN_MIN);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    assert!(!h.tcpc.is_vconn_enabled());
    assert_eq!(h.tcpc.hw().hw_vconn, Some(false));
    h.cancel_scope();
}

/// Verifies that when VCONN stays stuck after entering `Disabled`, the 240 ms `tErrorRecovery`
/// hold (R2.5 §4.5.2.2.2.1 & Table 4-34) restarts from when stuck VCONN actually turns off, across
/// both alert-driven cuts and `set_enabled(true)` cuts.
#[fuchsia::test(logging = false)]
fn test_stuck_vconn_cut_refreshes_240ms_error_recovery() {
    const STALE_ELAPSED: zx::BootDuration = zx::BootDuration::from_millis(250);

    // 1. Client `set_enabled(false)` -> VCONN cut later via CC alert (while `Disabled` skips the
    // role-synced fast path) -> `set_enabled(true)` waits 240 ms from the VCONN cut rather than
    // the initial `FORCE_OPEN`.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Drp(TryRole::None))
                .with_vconn_source(true)
                .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
                .with_discharge_timeout(zx::BootDuration::INFINITE)
        });
        h.sync(None).unwrap();
        h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
        assert!(h.tcpc.is_vconn_enabled());

        h.tcpc.set_cc(OPEN);
        h.tcpc.hw().faults.vconn_disable = Fault::Always;
        let tcpc = Arc::clone(&h.tcpc);
        assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
        assert!(h.tcpc.is_disabled());
        assert!(h.tcpc.is_role_control_synced());
        assert!(!h.tcpc.is_vbus_source_enabled());
        assert!(h.tcpc.is_vconn_enabled());

        // Advance well past 240 ms while VCONN is still stuck.
        h.advance(STALE_ELAPSED);
        h.tcpc.hw().faults.vconn_disable = Fault::Ok;
        h.cc_alert(OPEN, None).unwrap();
        assert!(h.tcpc.is_disabled());
        assert!(!h.tcpc.is_vconn_enabled());
        assert_eq!(h.tcpc.hw().hw_vconn, Some(false));

        let tcpc_enable = Arc::clone(&h.tcpc);
        let mut enable = pin!(tcpc_enable.set_enabled(true, None));
        assert!(h.exec.run_until_stalled(&mut enable).is_pending());
        h.advance(T_ERROR_RECOVERY_VCONN_MIN - ONE_MS);
        assert!(h.tcpc.is_disabled());
        h.advance_to_expiry(ONE_MS);
        assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
        assert!(!h.tcpc.is_disabled());
        h.cancel_scope();
    }

    // 2. `SourceStuck` detach followed by `set_enabled(true)` after `STALE_ELAPSED`:
    // cutting stuck VCONN during `set_enabled(true)` starts a fresh 240 ms `EnableHold`.
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
            .with_discharge_timeout(zx::BootDuration::INFINITE)
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    assert!(h.tcpc.is_vconn_enabled());

    h.tcpc.hw().faults.vconn_disable = Fault::Always;
    h.cc_alert(OPEN, None).unwrap();
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vconn_enabled());

    h.advance(STALE_ELAPSED);
    h.tcpc.hw().faults.vconn_disable = Fault::Ok;
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(!h.tcpc.is_vconn_enabled());
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");

    h.advance(T_ERROR_RECOVERY_VCONN_MIN - ONE_MS);
    assert!(h.tcpc.is_disabled());
    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    h.cancel_scope();
}

/// Verifies that cutting stuck VCONN while `Disabled` when VBUS sourcing is already off does not
/// spuriously arm VBUS discharge (which could clamp live partner VBUS), across both CC-alert
/// retries after `SourceStuck` and `set_enabled(false)`.
#[fuchsia::test(logging = false)]
fn test_stuck_vconn_only_cut_while_disabled_skips_vbus_discharge() {
    // 1. Stuck VCONN cut via CC alert after `AttachWait.SRC` failed-attach self-disable.
    {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Drp(TryRole::None))
                .with_vconn_source(true)
                .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
                .with_discharge_timeout(zx::BootDuration::INFINITE)
        });
        h.sync(None).unwrap();
        h.tcpc.set_vsafe0v(false);
        h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
        h.tcpc.on_write_vconn(|orientation, hw| {
            if orientation.is_some() {
                hw.hw_vconn = Some(true);
                return Some(Err(anyhow::anyhow!("simulated VCONN enable failure")));
            }
            None
        });
        h.tcpc.hw().faults.vconn_disable = Fault::Always;
        h.tcpc.set_vsafe0v(true);
        assert!(h.vbus_alert(None).is_err());
        assert!(h.tcpc.is_disabled());
        assert!(!h.tcpc.is_vbus_source_enabled());
        assert!(h.tcpc.is_vconn_enabled());

        // Simulate partner supplying VBUS while disabled (`!vSafe0V`) before cutting stuck VCONN.
        h.tcpc.clear_hooks();
        h.tcpc.hw().faults.vconn_disable = Fault::Ok;
        h.tcpc.set_vsafe0v(false);
        h.tcpc.clear_hw_writes();
        h.cc_alert(OPEN, None).unwrap();
        assert!(!h.tcpc.is_vconn_enabled());
        assert!(!h.tcpc.is_vbus_discharge_armed());
        assert!(!h.tcpc.hw_writes().contains(&HwWrite::Discharge(true)));
        h.cancel_scope();
    }

    // 2. Stuck VCONN retried via `set_enabled(false)`.
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
            .with_discharge_timeout(zx::BootDuration::INFINITE)
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    h.tcpc.set_cc(OPEN);
    h.tcpc.hw().faults.vconn_disable = Fault::Always;
    let tcpc = Arc::clone(&h.tcpc);
    assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
    assert!(!h.tcpc.is_vbus_source_enabled());
    assert!(h.tcpc.is_vconn_enabled());

    h.tcpc.hw().faults.vconn_disable = Fault::Ok;
    h.tcpc.set_vsafe0v(false);
    h.tcpc.clear_hw_writes();
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    assert!(!h.tcpc.is_vconn_enabled());
    assert!(!h.tcpc.is_vbus_discharge_armed());
    assert!(!h.tcpc.hw_writes().contains(&HwWrite::Discharge(true)));
    h.cancel_scope();
}

/// Verifies that `sync_initial_state` cuts any boot-left VCONN rail before sampling CC/VBUS when
/// `with_vconn_source(true)` is configured (self-disabling on cut failure), while never invoking
/// `write_vconn` when `with_vconn_source(false)`.
#[fuchsia::test(logging = false)]
async fn test_sync_initial_state_cuts_boot_vconn_only_when_configured() {
    let scope = fasync::Scope::new();

    // 1. Default (`with_vconn_source(false)`): `sync_initial_state` does not call `write_vconn`.
    let disabled = FakeTcpc::new_drp_with_config(&scope, TypecConfig::new(), OPEN);
    disabled.hw().faults.vconn_disable = Fault::Always;
    disabled.sync_initial_state(None).await.unwrap();
    assert!(disabled.vconn_writes().is_empty());
    assert!(!disabled.is_vconn_enabled());

    // 2. `with_vconn_source(true)`: `sync_initial_state` cuts boot VCONN before sampling CC/VBUS.
    let enabled =
        FakeTcpc::new_drp_with_config(&scope, TypecConfig::new().with_vconn_source(true), OPEN);
    enabled.sync_initial_state(None).await.unwrap();
    assert_eq!(enabled.vconn_writes(), vec![None]);
    assert_eq!(enabled.hw().hw_vconn, Some(false));
    assert!(!enabled.is_vconn_enabled());
}

/// Verifies that `sync_initial_state` with `with_vconn_source(true)` and failing initial VCONN cut
/// self-disables (`SourceStuck`) and keeps the 240 ms VCONN recovery floor active on re-enable.
#[fuchsia::test(logging = false)]
fn test_sync_initial_state_stuck_boot_vconn_keeps_240ms_recovery_hold() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
    });
    h.tcpc.hw().faults.vconn_disable = Fault::Always;
    assert!(h.sync(None).is_err());
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vconn_enabled());
    assert_eq!(h.tcpc.telemetry().source_stuck_count, 1);
    h.tcpc.assert_event_count(
        |e| {
            matches!(
                e,
                CallbackEvent::PortDisabled {
                    reason: DisableReason::SourceStuck {
                        detached_partner: false,
                        vbus_source_enabled: false,
                        vconn_enabled: true,
                    },
                    lease: false,
                    ..
                }
            )
        },
        1,
    );

    h.tcpc.hw().faults.vconn_disable = Fault::Ok;
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(!h.tcpc.is_vconn_enabled());
    assert!(!h.advance(T_ERROR_RECOVERY_VCONN_MIN - ONE_MS));
    assert!(h.tcpc.is_disabled());
    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    h.cancel_scope();
}

/// Verifies that an alert masking the `SRC.Ra` pin to `Open` while staying attached (`SRC.Rd` +
/// `Open`, as TCPCI Table 4-22 reports once VCONN is enabled) and a VBUS status alert in
/// `Attached.SRC` both keep VCONN enabled until detach.
#[fuchsia::test]
async fn test_vconn_persists_when_cc_alert_masks_ra_pin() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;

    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vconn_enabled());
    tcpc.clear_vconn_writes();

    tcpc.handle_vbus_change(None).await.unwrap();
    assert!(tcpc.is_vconn_enabled());
    assert!(tcpc.vconn_writes().is_empty());

    settle_cc(&tcpc, SRC_CC1).await;
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vconn_enabled());
    assert!(tcpc.vconn_writes().is_empty());

    settle_cc(&tcpc, OPEN).await;
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.vconn_writes(), vec![None]);
    tcpc.assert_tcpci_invariants();
}

/// Verifies that Source attach failure rolls back VCONN (when VBUS source enable fails) and both
/// VCONN and VBUS (when `on_partner_attached` fails), holding the partner in `AttachWait.SRC`.
#[fuchsia::test(logging = false)]
async fn test_vconn_and_vbus_rolled_back_on_vbus_or_attach_failure() {
    let scope = fasync::Scope::new();

    // 1. VBUS source enable failure after VCONN enable rolls VCONN back cleanly.
    let vbus_fail = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;
    vbus_fail.hw().faults.source_enable = Fault::Always;
    vbus_fail.set_vsafe0v(false);
    vbus_fail.set_cc(SRC_RD_RA_CC1);
    assert!(vbus_fail.handle_cc_status(None).await.is_ok());
    vbus_fail.wait_for_debounce().await;
    vbus_fail.set_vsafe0v(true);
    assert!(vbus_fail.handle_vbus_change(None).await.is_err());
    assert!(!vbus_fail.is_vconn_enabled());
    assert_eq!(vbus_fail.hw().hw_vconn, Some(false));
    assert!(!vbus_fail.is_vbus_source_enabled());
    assert_eq!(vbus_fail.vconn_writes(), vec![Some(Orientation::Normal), None]);
    assert_eq!(vbus_fail.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(vbus_fail.telemetry().source_attach_failure_count, 1);
    assert!(vbus_fail.events().is_empty());
    vbus_fail.assert_tcpci_invariants();

    // 2. `on_partner_attached` failure after VCONN + VBUS enable rolls both back cleanly.
    let attach_fail = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;
    attach_fail.hw().faults.attach = Fault::Always;
    attach_fail.set_vsafe0v(false);
    attach_fail.set_cc(SRC_RD_RA_CC1);
    assert!(attach_fail.handle_cc_status(None).await.is_ok());
    attach_fail.wait_for_debounce().await;
    attach_fail.set_vsafe0v(true);
    assert!(attach_fail.handle_vbus_change(None).await.is_err());
    assert!(!attach_fail.is_vconn_enabled());
    assert_eq!(attach_fail.hw().hw_vconn, Some(false));
    assert!(!attach_fail.is_vbus_source_enabled());
    assert!(!attach_fail.hw().vbus.local_sourced);
    assert_eq!(attach_fail.vconn_writes(), vec![Some(Orientation::Normal), None]);
    assert_eq!(attach_fail.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(attach_fail.telemetry().source_attach_failure_count, 1);
    assert!(attach_fail.events().is_empty());
    attach_fail.assert_tcpci_invariants();
}

/// Verifies that a `PortType::Drp(TryRole::Sink)` port entering `Attached.SRC` via
/// `Try.SNK -> TryWait.SRC` with an active cable (`SRC.Rd` + `SRC.Ra`) enables VCONN before VBUS.
#[fuchsia::test]
fn test_vconn_enabled_after_try_snk_fallback_to_try_wait_src() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::Sink)).with_vconn_source(true)
    });
    h.sync(None).unwrap();
    h.tcpc.clear_hw_writes();
    h.tcpc.clear_vconn_writes();

    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::TrySnk);
    assert!(!h.tcpc.is_vconn_enabled());

    h.tcpc.set_cc(OPEN);
    h.advance(DEFAULT_T_DRP_TRY);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::TryWaitSrc);
    assert!(!h.tcpc.is_vconn_enabled());
    assert!(h.tcpc.vconn_writes().is_empty());

    h.tcpc.set_cc(SRC_RD_RA_CC1);
    h.advance(DEFAULT_T_TRY_CC_DEBOUNCE);
    h.advance_to_expiry(DEFAULT_TRY_WAIT_SRC_DEBOUNCE);
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert_eq!(h.tcpc.orientation(), Some(Orientation::Normal));
    assert!(h.tcpc.is_vconn_enabled());
    assert_eq!(h.tcpc.hw().hw_vconn, Some(true));
    assert_eq!(h.tcpc.vconn_writes(), vec![Some(Orientation::Normal)]);
    let writes = h.tcpc.hw_writes();
    let vconn_pos =
        writes.iter().position(|w| matches!(w, HwWrite::Vconn(Some(Orientation::Normal)))).unwrap();
    let source_pos = writes.iter().position(|w| matches!(w, HwWrite::Source(true))).unwrap();
    assert!(vconn_pos < source_pos, "expected VCONN before VBUS: {writes:?}");
    h.tcpc.assert_tcpci_invariants();
    h.cancel_scope();
}

/// Verifies that a successful `handle_vconn_fault` clears latched VCONN ownership so a subsequent
/// `recover_from_reset` with failing `write_vconn(None)` keeps confirmed-off state instead of
/// self-disabling.
#[fuchsia::test(logging = false)]
async fn test_vconn_fault_clears_ownership_before_reset_recovery() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;

    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert!(tcpc.is_vconn_enabled());

    tcpc.handle_vconn_fault(None).await.unwrap();
    assert!(!tcpc.is_vconn_enabled());
    assert!(tcpc.is_vbus_source_enabled());

    tcpc.hw().faults.vconn_disable = Fault::Always;
    tcpc.set_cc(OPEN);
    tcpc.recover_from_reset(None).await.unwrap();
    assert!(!tcpc.is_disabled());
    assert_eq!(tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.telemetry().source_stuck_count, 0);
    tcpc.assert_tcpci_invariants();
}

/// Verifies that `handle_source_supply_lost` cuts both VCONN and VBUS, and `retry_source_attach`
/// after the `SupplyLost` hold re-enables VCONN before VBUS once `vSafe0V` holds.
#[fuchsia::test(logging = false)]
async fn test_vconn_cut_on_supply_lost_and_reenabled_before_vbus_on_retry() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;

    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert!(tcpc.is_vconn_enabled());
    assert!(tcpc.is_vbus_source_enabled());

    tcpc.clear_vconn_writes();
    tcpc.handle_source_supply_lost(None).await.unwrap();
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.hw().hw_vconn, Some(false));
    assert!(!tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.vconn_writes(), vec![None]);
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(tcpc.telemetry().source_supply_lost_count, 1);

    tcpc.clear_hw_writes();
    tcpc.clear_vconn_writes();
    tcpc.set_vsafe0v(true);
    tcpc.retry_source_attach(None).await.unwrap();
    assert_eq!(tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(tcpc.is_vconn_enabled());
    assert!(tcpc.is_vbus_source_enabled());
    assert_eq!(tcpc.vconn_writes(), vec![Some(Orientation::Normal)]);
    let writes = tcpc.hw_writes();
    let vconn_pos =
        writes.iter().position(|w| matches!(w, HwWrite::Vconn(Some(Orientation::Normal)))).unwrap();
    let source_pos = writes.iter().position(|w| matches!(w, HwWrite::Source(true))).unwrap();
    assert!(vconn_pos < source_pos, "expected VCONN before VBUS on retry: {writes:?}");
    tcpc.assert_tcpci_invariants();
}

/// Verifies that `set_enabled(false)` with failing `FORCE_OPEN` during an active VCONN session
/// (`FailedSourceDisable`) still cuts both VCONN and VBUS and detaches the partner.
#[fuchsia::test(logging = false)]
async fn test_failed_source_disable_cuts_vconn_and_vbus() {
    let scope = fasync::Scope::new();
    let tcpc = unattached_vconn_tcpc(&scope, PortType::Drp(TryRole::None), true).await;

    settle_cc(&tcpc, SRC_RD_RA_CC1).await;
    assert!(tcpc.is_vconn_enabled());
    assert!(tcpc.is_vbus_source_enabled());

    tcpc.clear_events();
    tcpc.clear_vconn_writes();
    tcpc.hw().faults.role_write = Fault::Always;
    assert!(tcpc.set_enabled(false, None).await.is_err());
    assert!(!tcpc.is_disabled());
    assert_eq!(tcpc.typec_state(), TypecState::AttachWaitSrc);
    assert!(!tcpc.is_vconn_enabled());
    assert_eq!(tcpc.hw().hw_vconn, Some(false));
    assert!(!tcpc.is_vbus_source_enabled());
    assert!(!tcpc.hw().vbus.local_sourced);
    assert_eq!(tcpc.vconn_writes(), vec![None]);
    assert_eq!(tcpc.events(), vec![CallbackEvent::Detached { lease: false }]);
    assert_eq!(tcpc.telemetry().disable_failure_count, 1);
    tcpc.assert_tcpci_invariants();
}

/// Verifies that `recover_from_reset` during an active `EnableHold` after a VCONN session
/// refreshes `pending_enable_until` to the full 240 ms `tErrorRecovery` floor (R2.5 Table 4-34).
#[fuchsia::test(logging = false)]
fn test_reset_during_enable_hold_after_vconn_refreshes_240ms() {
    const ELAPSED_BEFORE_RESET: zx::BootDuration = zx::BootDuration::from_millis(50);

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    assert!(h.tcpc.is_vconn_enabled());

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    h.tcpc.set_cc(OPEN);
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");

    h.advance(ELAPSED_BEFORE_RESET);
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
    assert!(h.tcpc.is_disabled());
    assert_eq!(h.tcpc.pending_timer(), "error_recovery");

    // Must remain held for a fresh 240 ms from the reset, not just the 190 ms remaining before.
    assert!(!h.advance(T_ERROR_RECOVERY_VCONN_MIN - ONE_MS));
    assert!(h.tcpc.is_disabled());
    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    h.cancel_scope();
}

/// Verifies that when both VBUS and VCONN are stuck while `Disabled`, cutting only VBUS while VCONN
/// stays stuck arms residual VBUS discharge and starts the `vSafe0V` timer on both
/// `set_enabled(false)` and `set_enabled(true)`.
#[fuchsia::test(logging = false)]
fn test_partial_stuck_vbus_cut_with_stuck_vconn_starts_vsafe0v_timer() {
    const VSAFE0V_DEB: zx::BootDuration = zx::BootDuration::from_millis(5);

    for use_enable_path in [false, true] {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Drp(TryRole::None))
                .with_vconn_source(true)
                .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
                .with_vsafe0v_debounce(VSAFE0V_DEB)
                .with_discharge_timeout(zx::BootDuration::INFINITE)
        });
        h.sync(None).unwrap();
        h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
        assert!(h.tcpc.is_vbus_source_enabled());
        assert!(h.tcpc.is_vconn_enabled());

        h.tcpc.set_cc(OPEN);
        h.tcpc.hw().faults.source_disable = Fault::Always;
        h.tcpc.hw().faults.vconn_disable = Fault::Always;
        let tcpc = Arc::clone(&h.tcpc);
        assert!(h.run(async move { tcpc.set_enabled(false, None).await }).is_err());
        assert!(h.tcpc.is_disabled());
        assert!(h.tcpc.is_vbus_source_enabled());
        assert!(h.tcpc.is_vconn_enabled());

        // Clear VBUS fault while VCONN remains stuck, then drive the retry path while `!vSafe0V`.
        h.tcpc.hw().faults.source_disable = Fault::Ok;
        h.tcpc.set_vsafe0v(false);
        let tcpc = Arc::clone(&h.tcpc);
        assert!(h.run(async move { tcpc.set_enabled(use_enable_path, None).await }).is_err());
        assert!(!h.tcpc.is_vbus_source_enabled());
        assert!(h.tcpc.is_vconn_enabled());
        assert!(h.tcpc.is_vbus_discharge_armed());
        assert!(h.tcpc.is_disabled());

        // Once VBUS drops to `vSafe0V`, `vsafe0v_timer` disarms discharge because it was armed.
        h.tcpc.set_vsafe0v(true);
        h.vbus_alert(None).unwrap();
        h.advance_to_expiry(VSAFE0V_DEB);
        assert!(!h.tcpc.is_vbus_discharge_armed());
        h.tcpc.assert_has_event(|e| matches!(e, CallbackEvent::Vsafe0v { .. }));
        h.cancel_scope();
    }
}

/// Verifies that if restoring `Unattached.SNK` `Rd/Rd` fails on exit from a VCONN-sourcing session,
/// the 240 ms `tErrorRecovery` floor stays armed until `Unattached.SNK` or `ErrorRecovery` settles.
#[fuchsia::test(logging = false)]
fn test_unattached_role_write_failure_preserves_240ms_vconn_recovery_hold() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    assert!(h.tcpc.is_vconn_enabled());

    // Fail `ROLE_CONTROL` write when transitioning back to `Unattached`.
    h.tcpc.hw().faults.role_write = Fault::Always;
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_detection_pending());
    assert!(!h.tcpc.is_vconn_enabled());

    // Disabling now and re-enabling after clearing `role_write` still enforces 240 ms.
    h.tcpc.hw().faults.role_write = Fault::Ok;
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    assert!(!h.advance(T_ERROR_RECOVERY_VCONN_MIN - ONE_MS));
    assert!(h.tcpc.is_disabled());
    h.advance_to_expiry(ONE_MS);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    h.cancel_scope();
}

/// Verifies that if VCONN cannot be turned off during a Source teardown (`handle_vbus_fault` or
/// `handle_source_supply_lost`), VBUS is cut and bled, the partner detaches, the port disables via
/// `DisableReason::SourceStuck`, `vSafe0V` debounce disarms discharge, and clearing the fault
/// recovers after the 240 ms VCONN floor.
#[fuchsia::test(logging = false)]
fn test_source_teardown_with_stuck_vconn_self_disables() {
    const VSAFE0V_DEB: zx::BootDuration = zx::BootDuration::from_millis(5);

    for is_vbus_fault in [true, false] {
        let mut h = FakeTimeHarness::new(OPEN, |port| {
            port.with_port_type(PortType::Drp(TryRole::None))
                .with_vconn_source(true)
                .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
                .with_vsafe0v_debounce(VSAFE0V_DEB)
                .with_discharge_timeout(zx::BootDuration::INFINITE)
        });
        h.sync(None).unwrap();
        h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
        assert!(h.tcpc.is_vbus_source_enabled());
        assert!(h.tcpc.is_vconn_enabled());

        h.tcpc.set_vsafe0v(false);
        h.tcpc.hw().faults.vconn_disable = Fault::Always;
        h.tcpc.clear_events();
        let tcpc = Arc::clone(&h.tcpc);
        let res = if is_vbus_fault {
            h.run(async move { tcpc.handle_vbus_fault(None).await })
        } else {
            h.run(async move { tcpc.handle_source_supply_lost(None).await })
        };
        assert!(res.is_err());
        assert!(!h.tcpc.is_vbus_source_enabled());
        assert!(h.tcpc.is_vconn_enabled());
        assert!(h.tcpc.is_vbus_discharge_armed());
        assert!(h.tcpc.is_disabled());
        assert_eq!(h.tcpc.telemetry().source_stuck_count, 1);
        assert_eq!(h.tcpc.telemetry().vbus_fault_count, u64::from(is_vbus_fault));
        assert_eq!(h.tcpc.telemetry().source_supply_lost_count, u64::from(!is_vbus_fault));
        h.tcpc.assert_has_event(|e| *e == CallbackEvent::Detached { lease: false });
        h.tcpc.assert_event_count(
            |e| {
                matches!(
                    e,
                    CallbackEvent::PortDisabled {
                        reason: DisableReason::SourceStuck {
                            detached_partner: true,
                            vbus_source_enabled: false,
                            vconn_enabled: true,
                        },
                        lease: false,
                        ..
                    }
                )
            },
            1,
        );

        // `vSafe0V` debounce disarms residual discharge while VCONN remains stuck.
        h.tcpc.set_vsafe0v(true);
        h.vbus_alert(None).unwrap();
        h.advance_to_expiry(VSAFE0V_DEB);
        assert!(!h.tcpc.is_vbus_discharge_armed());
        h.tcpc.assert_has_event(|e| matches!(e, CallbackEvent::Vsafe0v { .. }));

        // Clearing the VCONN disable fault lets `set_enabled(true)` stop VCONN and recover after 240 ms.
        h.tcpc.hw().faults.vconn_disable = Fault::Ok;
        h.tcpc.set_cc(OPEN);
        let tcpc_enable = Arc::clone(&h.tcpc);
        let mut enable = pin!(tcpc_enable.set_enabled(true, None));
        assert!(h.exec.run_until_stalled(&mut enable).is_pending());
        assert!(!h.tcpc.is_vconn_enabled());
        assert!(!h.advance(T_ERROR_RECOVERY_VCONN_MIN - ONE_MS));
        h.advance_to_expiry(ONE_MS);
        assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
        assert!(!h.tcpc.is_disabled());
        assert_eq!(h.tcpc.hw().hw_vconn, Some(false));
        h.cancel_scope();
    }
}

/// Verifies that with non-zero `tSRCDisconnect`, VCONN stays latched across a brief disconnect
/// glitch in `Attached.SRC` without extra `write_vconn` calls.
#[fuchsia::test(logging = false)]
fn test_vconn_stays_latched_across_src_disconnect_glitch() {
    const SRC_DISCONNECT_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(10);

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_src_disconnect(SRC_DISCONNECT_DEBOUNCE)
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(h.tcpc.is_vconn_enabled());
    h.tcpc.clear_vconn_writes();

    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(h.tcpc.is_vconn_enabled());
    h.advance(SRC_DISCONNECT_DEBOUNCE - ONE_MS);
    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::AttachedSrc);
    assert!(h.tcpc.is_vconn_enabled());
    assert!(h.tcpc.vconn_writes().is_empty());
    h.cancel_scope();
}

/// Verifies that `DetectionRetry` healing a failed `Unattached` `ROLE_CONTROL` write clears the
/// 240 ms VCONN recovery hold so a subsequent disable -> enable cycle uses normal `tErrorRecovery`.
#[fuchsia::test(logging = false)]
fn test_detection_retry_clears_vconn_recovery_hold() {
    const RETRY_DELAY: zx::BootDuration = zx::BootDuration::from_millis(250);

    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
            .with_detection_retry(RecoveryConfig::new(RETRY_DELAY, RETRY_DELAY, 1))
    });
    h.sync(None).unwrap();
    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();
    assert!(h.tcpc.is_vconn_enabled());

    // Detach with a transient `ROLE_CONTROL` write failure -> leaves `detection_pending` armed.
    h.tcpc.hw().faults.role_write = Fault::Always;
    h.cc_alert(OPEN, None).unwrap();
    assert_eq!(h.tcpc.typec_state(), TypecState::UnattachedSnk);
    assert!(h.tcpc.is_detection_pending());

    // Heal via `DetectionRetry`, which must clear `was_sourcing_vconn`.
    h.tcpc.hw().faults.role_write = Fault::Ok;
    h.advance_to_expiry(RETRY_DELAY);
    assert!(!h.tcpc.is_detection_pending());

    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();
    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    h.advance_to_expiry(DEFAULT_T_ERROR_RECOVERY);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    h.cancel_scope();
}

/// Verifies that in `recover_from_reset`, when pre-hook `write_vconn(None)` fails from `Unknown`
/// and post-hook `write_vconn(None)` succeeds for a port confirmed VCONN-off before reset,
/// `was_sourcing_vconn` is restored to `false` instead of arming a spurious 240 ms hold.
#[fuchsia::test(logging = false)]
fn test_recover_from_reset_pre_hook_vconn_failure_restores_confirmed_off_hold() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_error_recovery(DEFAULT_T_ERROR_RECOVERY)
    });
    h.sync(None).unwrap();

    // Disable first so `recover_from_reset` stays `Disabled` (not `Unattached` where
    // `sync_unattached_role_control` clears the hold) and only the line restore clears it.
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.set_enabled(false, None).await }).unwrap();

    // Fail the two pre-hook `ensure_vconn_off` calls (`retry_once`), then let post-hook succeed.
    let vconn_calls = Arc::new(AtomicUsize::new(0));
    let vconn_calls_cb = Arc::clone(&vconn_calls);
    h.tcpc.on_write_vconn(move |_, _| {
        if vconn_calls_cb.fetch_add(1, Ordering::SeqCst) < 2 {
            Some(Err(anyhow::anyhow!("transient pre-hook vconn cut failure")))
        } else {
            None
        }
    });
    let tcpc = Arc::clone(&h.tcpc);
    h.run(async move { tcpc.recover_from_reset(None).await }).unwrap();
    assert_eq!(vconn_calls.load(Ordering::SeqCst), 3);
    h.tcpc.clear_hooks();

    let tcpc_enable = Arc::clone(&h.tcpc);
    let mut enable = pin!(tcpc_enable.set_enabled(true, None));
    assert!(h.exec.run_until_stalled(&mut enable).is_pending());
    h.advance_to_expiry(DEFAULT_T_ERROR_RECOVERY);
    assert_matches!(h.exec.run_until_stalled(&mut enable), Poll::Ready(Ok(())));
    assert!(!h.tcpc.is_disabled());
    h.cancel_scope();
}

/// Verifies that if `write_vbus_source(true)` fails (leaving `had_vbus` false) and rolling back
/// VCONN then also fails, residual VBUS discharge still arms before `disable_while_sourcing`.
#[fuchsia::test(logging = false)]
fn test_failed_source_attach_vbus_and_vconn_rollback_failure_arms_residual_discharge() {
    let mut h = FakeTimeHarness::new(OPEN, |port| {
        port.with_port_type(PortType::Drp(TryRole::None))
            .with_vconn_source(true)
            .with_discharge_timeout(zx::BootDuration::INFINITE)
    });
    h.sync(None).unwrap();
    h.tcpc.set_vsafe0v(false);
    h.cc_alert(SRC_RD_RA_CC1, None).unwrap();

    // Fail VBUS enable and simulate brief residual voltage alongside a stuck VCONN cut.
    h.tcpc.hw().faults.source_enable = Fault::Always;
    h.tcpc.hw().faults.vconn_disable = Fault::Always;
    h.tcpc.on_write_vconn(|orientation, hw| {
        if orientation.is_some() {
            hw.vbus.residual_gap = true;
        }
        None
    });
    h.tcpc.set_vsafe0v(true);
    h.tcpc.clear_hw_writes();

    assert!(h.vbus_alert(None).is_err());
    assert!(h.tcpc.is_disabled());
    assert!(h.tcpc.is_vconn_enabled());
    assert!(h.tcpc.is_vbus_discharge_armed());
    assert!(h.tcpc.hw_writes().contains(&HwWrite::Discharge(true)));
    h.cancel_scope();
}
