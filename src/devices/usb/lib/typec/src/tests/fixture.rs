// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared [`FakeTcpc`] and [`MinimalTcpc`] test fixtures, synchronization gates, and fake VBUS
//! model.

use super::*;

pub(in crate::tests) async fn poll_until_oneshot<F: Future>(
    fut: Pin<&mut F>,
    rx: oneshot::Receiver<()>,
) {
    match futures::future::select(fut, rx).await {
        futures::future::Either::Right((Ok(()), _)) => {}
        _ => panic!("expected oneshot to fire while future is still pending"),
    }
}

/// Returns `true` once the peer handle of `observer` has closed.
pub(in crate::tests) fn is_lease_closed(observer: &zx::EventPair) -> bool {
    match observer
        .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
        .to_result()
    {
        Ok(signals) => signals.contains(zx::Signals::EVENTPAIR_PEER_CLOSED),
        Err(zx::Status::TIMED_OUT) => false,
        Err(status) => panic!("unexpected wait_one status: {status:?}"),
    }
}

/// Fake-time test harness driving [`FakeTcpc`] and its background `Scope` tasks deterministically.
pub(in crate::tests) struct FakeTimeHarness {
    pub(in crate::tests) tcpc: Arc<FakeTcpc>,
    // Declared before `exec` so spawned `Scope` timers drop before their `TestExecutor`.
    pub(in crate::tests) scope: Option<fasync::Scope>,
    pub(in crate::tests) exec: fasync::TestExecutor,
}

impl FakeTimeHarness {
    pub(in crate::tests) fn new(
        initial_cc: CcStatus,
        configure: impl FnOnce(TypecPort) -> TypecPort,
    ) -> Self {
        let exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let scope = fasync::Scope::new();
        let port = configure(
            TypecPort::new(scope.to_handle())
                .with_port_type(PortType::Drp(TryRole::None))
                .with_cc_debounce(zx::BootDuration::ZERO)
                .with_pd_debounce(zx::BootDuration::ZERO)
                .with_error_recovery(zx::BootDuration::ZERO)
                .with_role_control_settle(zx::BootDuration::ZERO)
                .with_rp_value_change(zx::BootDuration::ZERO)
                .with_vsafe0v_debounce(zx::BootDuration::ZERO)
                .with_discharge_timeout(zx::BootDuration::INFINITE)
                .with_detection_retry(RecoveryConfig::DISABLED)
                .with_sink_debug_accessory_mode(true),
        );
        let tcpc = FakeTcpc::new_with_port_type(port, initial_cc);
        Self { tcpc, scope: Some(scope), exec }
    }

    pub(in crate::tests) fn run<T>(&mut self, fut: impl Future<Output = T>) -> T {
        let mut fut = pin!(fut);
        match self.exec.run_until_stalled(&mut fut) {
            Poll::Ready(val) => {
                self.flush();
                val
            }
            Poll::Pending => panic!("expected future to complete without stalling"),
        }
    }

    pub(in crate::tests) fn flush(&mut self) {
        let _ = self.exec.run_until_stalled(&mut pin!(futures::future::pending::<()>()));
    }

    pub(in crate::tests) fn sync(&mut self, lease: Option<zx::EventPair>) -> Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.sync_initial_state(lease).await })
    }

    pub(in crate::tests) fn cc_alert(
        &mut self,
        cc: CcStatus,
        lease: Option<zx::EventPair>,
    ) -> Result<()> {
        self.tcpc.set_cc(cc);
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.handle_cc_status(lease).await })
    }

    pub(in crate::tests) fn vbus_alert(&mut self, lease: Option<zx::EventPair>) -> Result<()> {
        let tcpc = Arc::clone(&self.tcpc);
        self.run(async move { tcpc.handle_vbus_change(lease).await })
    }

    /// Advances fake time by `duration`, returning whether any timer expired and flushing woken
    /// scope tasks.
    pub(in crate::tests) fn advance(&mut self, duration: zx::BootDuration) -> bool {
        self.flush();
        let delta = fasync::MonotonicDuration::from_nanos(duration.into_nanos());
        self.exec.set_fake_time(self.exec.now() + delta);
        let woke = self.exec.wake_expired_timers();
        if woke {
            self.flush();
        }
        woke
    }

    /// Asserts that no timer expires `1ns` before `duration` and that a timer expires on the final
    /// `1ns` of `duration`.
    pub(in crate::tests) fn advance_to_expiry(&mut self, duration: zx::BootDuration) {
        const ONE_NS: zx::BootDuration = zx::BootDuration::from_nanos(1);
        assert!(!self.advance(duration - ONE_NS), "timer expired before {duration:?}");
        assert!(self.advance(ONE_NS), "expected timer to expire at {duration:?}");
    }

    pub(in crate::tests) fn cancel_scope(&mut self) {
        let scope = self.scope.take().expect("scope already cancelled");
        let mut fut = pin!(scope.cancel());
        assert_matches!(self.exec.run_until_stalled(&mut fut), Poll::Ready(()));
    }
}

#[derive(Clone)]
pub(in crate::tests) struct Gate {
    pub(in crate::tests) mutex: Arc<AsyncMutex<()>>,
    pub(in crate::tests) started: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl Gate {
    pub(in crate::tests) fn new() -> Self {
        Self { mutex: Arc::new(AsyncMutex::new(())), started: Arc::new(Mutex::new(None)) }
    }

    pub(in crate::tests) async fn arm(&self) -> (AsyncMutexGuard<'_, ()>, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        *self.started.lock() = Some(tx);
        (self.mutex.lock().await, rx)
    }

    pub(in crate::tests) async fn pass(&self) {
        if let Some(tx) = self.started.lock().take() {
            let _ = tx.send(());
        }
        drop(self.mutex.lock().await);
    }
}

pub(in crate::tests) struct ActiveCallbackGuard {
    active_callbacks: Arc<AtomicUsize>,
}

impl ActiveCallbackGuard {
    pub(in crate::tests) fn enter(active_callbacks: &Arc<AtomicUsize>) -> Self {
        let current = active_callbacks.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(current, 1, "committed Typec callbacks must never overlap");
        Self { active_callbacks: Arc::clone(active_callbacks) }
    }
}

impl Drop for ActiveCallbackGuard {
    fn drop(&mut self) {
        self.active_callbacks.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Physical VBUS voltage band modeled by [`FakeTcpc`].
///
/// TCPCI Rev 2.0 Ver 1.3 Table 4-25 defines `vSafe0V` below `0.8 V` and Table 4-23 defines
/// `VbusPresent` above `4.0 V` on rise (clearing below `3.5 V` on fall), so `is_vbus_safe0v`
/// and `is_vbus_present` are mutually exclusive and both read `false` across the `0.8 V..3.5 V`
/// transition band (`Gap`, and up to `4.0 V` while rising).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tests) enum VbusLevel {
    Safe0V,
    Gap,
    Present,
}

pub(in crate::tests) struct FakeVbus {
    pub(in crate::tests) residual_gap: bool,
    pub(in crate::tests) partner_drives_vbus: bool,
    local_sourced: bool,
    lingering_local_vbus: bool,
    pub(in crate::tests) override_level: Option<VbusLevel>,
    pub(in crate::tests) vsafe0v_err: Option<&'static str>,
    pub(in crate::tests) vsafe0v_err_once: Option<&'static str>,
    pub(in crate::tests) vbus_present_err: Option<&'static str>,
    pub(in crate::tests) vbus_present_err_once: Option<&'static str>,
}

impl FakeVbus {
    pub(in crate::tests) const fn new() -> Self {
        Self {
            residual_gap: false,
            partner_drives_vbus: true,
            local_sourced: false,
            lingering_local_vbus: false,
            override_level: None,
            vsafe0v_err: None,
            vsafe0v_err_once: None,
            vbus_present_err: None,
            vbus_present_err_once: None,
        }
    }

    pub(in crate::tests) fn level(&self, partner_has_rp: bool) -> VbusLevel {
        if let Some(level) = self.override_level {
            return level;
        }
        if self.local_sourced
            || self.lingering_local_vbus
            || (partner_has_rp && self.partner_drives_vbus)
        {
            VbusLevel::Present
        } else if self.residual_gap {
            VbusLevel::Gap
        } else {
            VbusLevel::Safe0V
        }
    }
}

pub(in crate::tests) const SNK_CC1: CcStatus =
    CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
pub(in crate::tests) const SNK_CC2: CcStatus =
    CcStatus::new(CcPinState::Open, CcPinState::SnkDefault);
pub(in crate::tests) const SRC_CC1: CcStatus = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
pub(in crate::tests) const OPEN: CcStatus = CcStatus::new(CcPinState::Open, CcPinState::Open);
/// `ROLE_CONTROL` once a standard CC1 Sink attach locks to `Rd/Open` (TCPCI Figure 4-24).
pub(in crate::tests) const SINK_CC1_RD: RoleControl = RoleControl {
    drp: false,
    rp_value: RpValue::Default,
    cc1: CcTermination::Rd,
    cc2: CcTermination::Open,
};
/// `ROLE_CONTROL` once a standard CC2 Sink attach locks to `Open/Rd` (TCPCI Figure 4-24).
pub(in crate::tests) const SINK_CC2_RD: RoleControl = RoleControl {
    drp: false,
    rp_value: RpValue::Default,
    cc1: CcTermination::Open,
    cc2: CcTermination::Rd,
};
/// `ROLE_CONTROL` once a DRP connection resolves as Source (TCPCI Figure 4-24).
pub(in crate::tests) const RESOLVED_SRC: RoleControl = RoleControl {
    drp: false,
    rp_value: RpValue::Default,
    cc1: CcTermination::Rp,
    cc2: CcTermination::Rp,
};

/// Creates a zero-debounce [`FakeTcpc`] with `port_type`, entered into `Unattached`.
pub(in crate::tests) async fn unattached_tcpc(
    scope: &fasync::Scope,
    port_type: PortType,
) -> Arc<FakeTcpc> {
    let tcpc = FakeTcpc::new_with_port_type(
        TypecPort::new(scope.to_handle())
            .with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_role_control_settle(zx::BootDuration::ZERO)
            .with_rp_value_change(zx::BootDuration::ZERO)
            .with_vsafe0v_debounce(zx::BootDuration::ZERO)
            .with_discharge_timeout(zx::BootDuration::INFINITE)
            .with_detection_retry(RecoveryConfig::DISABLED)
            .with_sink_debug_accessory_mode(true)
            .with_port_type(port_type),
        OPEN,
    );
    tcpc.sync_initial_state(None).await.unwrap();
    tcpc
}

/// Drives a CC change to `cc` and waits for any debounce to finish.
pub(in crate::tests) async fn settle_cc(tcpc: &Arc<FakeTcpc>, cc: CcStatus) {
    tcpc.set_cc(cc);
    tcpc.handle_cc_status(None).await.unwrap();
    tcpc.wait_for_debounce().await;
}

pub(in crate::tests) const fn has_partner_rp(cc: CcStatus) -> bool {
    cc.cc1.is_sink_rp() || cc.cc2.is_sink_rp()
}

/// Masks raw partner terminations by the port's presented `ROLE_CONTROL` (TCPCI Rev 2.0 Ver 1.3
/// §4.4.6.1 Table 4-22).
const fn mask_pin(term: CcTermination, pin: CcPinState) -> CcPinState {
    match (term, pin) {
        (
            CcTermination::Rd,
            CcPinState::SnkDefault | CcPinState::SnkPower1_5 | CcPinState::SnkPower3_0,
        ) => pin,
        (CcTermination::Rp, CcPinState::SrcRd | CcPinState::SrcRa) => pin,
        _ => CcPinState::Open,
    }
}

/// Masks raw `cc` against the port's presented `ROLE_CONTROL`, passing raw samples unmasked while
/// autonomous DRP toggling or `Looking4Connection` is active.
const fn mask_cc_by_role(cc: CcStatus, role: RoleControl, toggling: bool) -> CcStatus {
    if cc.looking4connection || (role.drp && toggling) {
        cc
    } else {
        CcStatus::new(mask_pin(role.cc1, cc.cc1), mask_pin(role.cc2, cc.cc2))
    }
}

/// Single hardware write recorded by [`FakeTcpc`] in execution order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tests) enum HwWrite {
    Role(RoleControl),
    Sink(bool),
    Discharge(bool),
    Source(bool),
}

/// A port controller fake.
pub(in crate::tests) struct FakeTcpc {
    pub(in crate::tests) port: TypecPort,
    pub(in crate::tests) raw_cc: Mutex<CcStatus>,
    pub(in crate::tests) cc_err: Mutex<Option<&'static str>>,
    pub(in crate::tests) cc_err_once: Mutex<Option<&'static str>>,
    cc_err_extra: AtomicUsize,
    pub(in crate::tests) presented_role: Mutex<RoleControl>,
    pub(in crate::tests) toggling: AtomicBool,
    pub(in crate::tests) vbus: Mutex<FakeVbus>,
    pub(in crate::tests) cc_read_count: AtomicUsize,
    pub(in crate::tests) vbus_present_read_count: AtomicUsize,
    pub(in crate::tests) unattached_count: AtomicUsize,
    pub(in crate::tests) reentrant_query_in_callbacks: AtomicBool,
    pub(in crate::tests) yield_in_callbacks: AtomicBool,
    pub(in crate::tests) active_callbacks: Arc<AtomicUsize>,
    pub(in crate::tests) fail_attach: AtomicBool,
    pub(in crate::tests) supports_vbus_discharge: AtomicBool,
    pub(in crate::tests) fail_discharge_write: AtomicBool,
    pub(in crate::tests) fail_discharge_write_once: AtomicBool,
    pub(in crate::tests) discharge_stuck_on: AtomicBool,
    pub(in crate::tests) fail_discharge_until_port_reset: AtomicBool,
    pub(in crate::tests) fail_sink_write: AtomicBool,
    pub(in crate::tests) fail_sink_write_once: AtomicBool,
    pub(in crate::tests) supports_vbus_sink: AtomicBool,
    pub(in crate::tests) sink_stuck_open: AtomicBool,
    pub(in crate::tests) hw_discharge: Mutex<Option<bool>>,
    pub(in crate::tests) hw_discharge_bleeding: AtomicBool,
    pub(in crate::tests) hw_sink: Mutex<Option<bool>>,
    pub(in crate::tests) hw_role: Mutex<Option<RoleControl>>,
    pub(in crate::tests) discharge_writes: Mutex<Vec<bool>>,
    pub(in crate::tests) discharge_write_attempts: AtomicUsize,
    pub(in crate::tests) fail_source_write: AtomicBool,
    pub(in crate::tests) fail_source_write_energizes_vbus: AtomicBool,
    pub(in crate::tests) fail_source_disable: AtomicBool,
    pub(in crate::tests) fail_source_disable_until_port_reset: AtomicBool,
    pub(in crate::tests) hold_local_vbus_after_cut: AtomicBool,
    pub(in crate::tests) source_writes: Mutex<Vec<bool>>,
    pub(in crate::tests) sink_writes: Mutex<Vec<bool>>,
    pub(in crate::tests) source_enabled_at_attach: Mutex<Option<bool>>,
    pub(in crate::tests) source_enabled_at_detach: Mutex<Option<bool>>,
    pub(in crate::tests) role_writes: Mutex<Vec<RoleControl>>,
    pub(in crate::tests) hw_writes: Mutex<Vec<HwWrite>>,
    pub(in crate::tests) fail_role_write: AtomicBool,
    pub(in crate::tests) fail_role_write_once: AtomicBool,
    pub(in crate::tests) fail_role_read_once: AtomicBool,
    pub(in crate::tests) fail_look_for_connection: AtomicBool,
    pub(in crate::tests) fail_look_for_connection_once: AtomicBool,
    pub(in crate::tests) apply_rc_looking_reads: AtomicUsize,
    pending_apply_rc_looking: AtomicUsize,
    pub(in crate::tests) toggle_count: AtomicUsize,
    pub(in crate::tests) cc_read: Gate,
    pub(in crate::tests) attach: Gate,
    pub(in crate::tests) detach: Gate,
    pub(in crate::tests) vsafe0v_read: Gate,
    pub(in crate::tests) vbus_present_read: Gate,
    pub(in crate::tests) events: Mutex<Vec<String>>,
}

impl FakeTcpc {
    pub(in crate::tests) fn reset_to_disconnected(&self) {
        let role = {
            let mut state = self.port.state.lock();
            assert!(
                !state.runner.actor_running,
                "reset_to_disconnected must not be called while the actor is running"
            );
            state.reset_to_disconnected();
            state.machine.port_type.role_control()
        };
        *self.presented_role.lock() = role;
        self.toggling.store(role.drp, Ordering::SeqCst);
        {
            let mut vbus = self.vbus.lock();
            vbus.local_sourced = false;
            vbus.lingering_local_vbus = false;
            vbus.override_level = None;
        }
        self.supports_vbus_discharge.store(true, Ordering::SeqCst);
        self.discharge_stuck_on.store(false, Ordering::SeqCst);
        self.supports_vbus_sink.store(true, Ordering::SeqCst);
        self.sink_stuck_open.store(false, Ordering::SeqCst);
        self.hold_local_vbus_after_cut.store(false, Ordering::SeqCst);
        self.fail_source_disable_until_port_reset.store(false, Ordering::SeqCst);
        *self.hw_discharge.lock() = None;
        self.hw_discharge_bleeding.store(false, Ordering::SeqCst);
        *self.hw_sink.lock() = None;
        *self.hw_role.lock() = None;
        self.hw_writes.lock().clear();
        self.discharge_write_attempts.store(0, Ordering::SeqCst);
        self.pending_apply_rc_looking.store(0, Ordering::SeqCst);
        self.fail_role_read_once.store(false, Ordering::SeqCst);
    }

    pub(in crate::tests) fn new(scope: &fasync::Scope, initial_cc: CcStatus) -> Arc<Self> {
        Self::new_drp_with_port(
            TypecPort::new(scope.to_handle())
                .with_cc_debounce(zx::BootDuration::ZERO)
                .with_pd_debounce(zx::BootDuration::ZERO)
                .with_error_recovery(zx::BootDuration::ZERO)
                .with_role_control_settle(zx::BootDuration::ZERO)
                .with_rp_value_change(zx::BootDuration::ZERO)
                .with_vsafe0v_debounce(zx::BootDuration::ZERO)
                .with_discharge_timeout(zx::BootDuration::INFINITE)
                .with_detection_retry(RecoveryConfig::DISABLED)
                .with_sink_debug_accessory_mode(true),
            initial_cc,
        )
    }

    /// Creates a [`FakeTcpc`] on `port` as a [`PortType::Drp`] port, so it accepts Sink and Source
    /// partners.
    pub(in crate::tests) fn new_drp_with_port(port: TypecPort, initial_cc: CcStatus) -> Arc<Self> {
        Self::new_with_port_type(port.with_port_type(PortType::Drp(TryRole::None)), initial_cc)
    }

    /// Creates a [`FakeTcpc`] on `port`, keeping its configured [`PortType`].
    pub(in crate::tests) fn new_with_port_type(port: TypecPort, initial_cc: CcStatus) -> Arc<Self> {
        let initial_role = port.state.lock().machine.port_type.role_control();
        Arc::new(Self {
            port,
            raw_cc: Mutex::new(initial_cc),
            cc_err: Mutex::new(None),
            cc_err_once: Mutex::new(None),
            cc_err_extra: AtomicUsize::new(0),
            presented_role: Mutex::new(initial_role),
            toggling: AtomicBool::new(initial_role.drp),
            vbus: Mutex::new(FakeVbus::new()),
            cc_read_count: AtomicUsize::new(0),
            vbus_present_read_count: AtomicUsize::new(0),
            unattached_count: AtomicUsize::new(0),
            reentrant_query_in_callbacks: AtomicBool::new(false),
            yield_in_callbacks: AtomicBool::new(false),
            active_callbacks: Arc::new(AtomicUsize::new(0)),
            fail_attach: AtomicBool::new(false),
            supports_vbus_discharge: AtomicBool::new(true),
            fail_discharge_write: AtomicBool::new(false),
            fail_discharge_write_once: AtomicBool::new(false),
            discharge_stuck_on: AtomicBool::new(false),
            fail_discharge_until_port_reset: AtomicBool::new(false),
            fail_sink_write: AtomicBool::new(false),
            fail_sink_write_once: AtomicBool::new(false),
            supports_vbus_sink: AtomicBool::new(true),
            sink_stuck_open: AtomicBool::new(false),
            hw_discharge: Mutex::new(None),
            hw_discharge_bleeding: AtomicBool::new(false),
            hw_sink: Mutex::new(None),
            hw_role: Mutex::new(None),
            discharge_writes: Mutex::new(Vec::new()),
            discharge_write_attempts: AtomicUsize::new(0),
            fail_source_write: AtomicBool::new(false),
            fail_source_write_energizes_vbus: AtomicBool::new(false),
            fail_source_disable: AtomicBool::new(false),
            fail_source_disable_until_port_reset: AtomicBool::new(false),
            hold_local_vbus_after_cut: AtomicBool::new(false),
            source_writes: Mutex::new(Vec::new()),
            sink_writes: Mutex::new(Vec::new()),
            source_enabled_at_attach: Mutex::new(None),
            source_enabled_at_detach: Mutex::new(None),
            role_writes: Mutex::new(Vec::new()),
            hw_writes: Mutex::new(Vec::new()),
            fail_role_write: AtomicBool::new(false),
            fail_role_write_once: AtomicBool::new(false),
            fail_role_read_once: AtomicBool::new(false),
            fail_look_for_connection: AtomicBool::new(false),
            fail_look_for_connection_once: AtomicBool::new(false),
            apply_rc_looking_reads: AtomicUsize::new(0),
            pending_apply_rc_looking: AtomicUsize::new(0),
            toggle_count: AtomicUsize::new(0),
            cc_read: Gate::new(),
            attach: Gate::new(),
            detach: Gate::new(),
            vsafe0v_read: Gate::new(),
            vbus_present_read: Gate::new(),
            events: Mutex::new(Vec::new()),
        })
    }

    pub(in crate::tests) fn set_cc(&self, cc: CcStatus) {
        *self.raw_cc.lock() = cc;
        *self.cc_err.lock() = None;
    }

    pub(in crate::tests) fn set_cc_err(&self, msg: &'static str) {
        *self.cc_err.lock() = Some(msg);
    }

    pub(in crate::tests) fn set_cc_err_once(&self, msg: &'static str) {
        self.set_cc_err_times(1, msg);
    }

    pub(in crate::tests) fn set_cc_err_times(&self, count: usize, msg: &'static str) {
        *self.cc_err_once.lock() = (count > 0).then_some(msg);
        self.cc_err_extra.store(count.saturating_sub(1), Ordering::SeqCst);
    }

    pub(in crate::tests) fn set_vsafe0v(&self, is_vsafe0v: bool) {
        {
            let mut vbus = self.vbus.lock();
            vbus.vsafe0v_err = None;
            vbus.override_level = None;
            vbus.residual_gap = !is_vsafe0v;
            if is_vsafe0v {
                vbus.lingering_local_vbus = false;
            }
        }
        if self.current_vbus_level() == VbusLevel::Safe0V {
            self.hw_discharge_bleeding.store(false, Ordering::SeqCst);
        }
    }

    pub(in crate::tests) fn set_vsafe0v_err(&self, msg: &'static str) {
        self.vbus.lock().vsafe0v_err = Some(msg);
    }

    pub(in crate::tests) fn set_vsafe0v_err_once(&self, msg: &'static str) {
        self.vbus.lock().vsafe0v_err_once = Some(msg);
    }

    pub(in crate::tests) fn set_vbus_present(&self, is_present: bool) {
        {
            let mut vbus = self.vbus.lock();
            vbus.vbus_present_err = None;
            vbus.override_level = None;
            vbus.partner_drives_vbus = is_present;
        }
        if self.current_vbus_level() == VbusLevel::Safe0V {
            self.hw_discharge_bleeding.store(false, Ordering::SeqCst);
        }
    }

    pub(in crate::tests) fn set_vbus_level(&self, level: VbusLevel) {
        {
            let mut vbus = self.vbus.lock();
            vbus.vsafe0v_err = None;
            vbus.vbus_present_err = None;
            vbus.override_level = Some(level);
        }
        if level == VbusLevel::Safe0V {
            self.hw_discharge_bleeding.store(false, Ordering::SeqCst);
        }
    }

    pub(in crate::tests) fn set_vbus_present_err(&self, msg: &'static str) {
        self.vbus.lock().vbus_present_err = Some(msg);
    }

    pub(in crate::tests) fn set_vbus_present_err_once(&self, msg: &'static str) {
        self.vbus.lock().vbus_present_err_once = Some(msg);
    }

    pub(in crate::tests) fn set_local_vbus_sourced(&self, sourced: bool) {
        self.vbus.lock().local_sourced = sourced;
    }

    pub(in crate::tests) fn current_vbus_level(&self) -> VbusLevel {
        let partner_rp = has_partner_rp(*self.raw_cc.lock());
        self.vbus.lock().level(partner_rp)
    }

    /// Asserts cross-register hardware-model invariants across `typec_state`,
    /// `is_vbus_source_enabled`, `hw_discharge`, `hw_sink`, `hw_role`, and
    /// `is_role_control_synced`.
    pub(in crate::tests) fn assert_tcpci_invariants(&self) {
        let state = self.typec_state();
        let hw_discharge = *self.hw_discharge.lock();
        let hw_sink = *self.hw_sink.lock();
        let expected_sink = |open| self.supports_vbus_sink.load(Ordering::SeqCst).then_some(open);
        let hw_role = *self.hw_role.lock();
        if self.is_vbus_source_enabled() {
            assert!(matches!(state, TypecState::AttachedSrc | TypecState::Disabled), "{state:?}");
            assert!(!self.port.state.lock().runner.hw.vbus_sink.is_enabled());
            assert_ne!(hw_discharge, Some(true));
            assert!(!self.is_vbus_discharge_armed());
            if state == TypecState::AttachedSrc {
                assert_eq!(hw_sink, expected_sink(false));
            } else {
                assert_ne!(hw_sink, Some(true));
            }
        }
        match state {
            TypecState::AttachedSrc => {
                let role = *self.presented_role.lock();
                assert!(
                    !role.drp && role.cc1 == CcTermination::Rp && role.cc2 == CcTermination::Rp,
                    "Attached.SRC requires static Rp/Rp ROLE_CONTROL (got {role:?})"
                );
                assert_eq!(hw_sink, expected_sink(false));
                assert_ne!(hw_discharge, Some(true));
                assert!(!self.is_vbus_discharge_armed());
            }
            TypecState::AttachedSnk | TypecState::DebugAccessorySnk => {
                assert_eq!(hw_sink, expected_sink(true));
                assert_ne!(
                    self.port.state.lock().runner.hw.vbus_discharge,
                    PowerPathState::Enabled { confirmed: true }
                );
            }
            TypecState::Disabled => {
                let cached_sink = self.port.state.lock().runner.hw.vbus_sink;
                assert_ne!(cached_sink, PowerPathState::Enabled { confirmed: true });
                match cached_sink {
                    PowerPathState::Disabled => assert_eq!(hw_sink, expected_sink(false)),
                    PowerPathState::Enabled { confirmed: false } => {
                        assert_eq!(hw_sink, expected_sink(true))
                    }
                    PowerPathState::Unknown | PowerPathState::Enabled { confirmed: true } => {}
                }
                if self.is_role_control_synced()
                    && let Some(role) = hw_role
                {
                    assert_eq!(role, RoleControl::FORCE_OPEN);
                }
            }
            _ => {}
        }
        if state != TypecState::Disabled
            && self.is_role_control_synced()
            && let Some(role) = hw_role
        {
            assert_ne!(role, RoleControl::FORCE_OPEN);
        }
        if !self.port.state.lock().machine.sink_debug_accessory_mode {
            assert_eq!(self.accessory(), None);
        }
    }
}

impl PortController for FakeTcpc {
    async fn read_cc_status(&self) -> Result<CcStatus> {
        self.cc_read_count.fetch_add(1, Ordering::SeqCst);
        let once_err = {
            let mut once = self.cc_err_once.lock();
            if self
                .cc_err_extra
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                *once
            } else {
                once.take()
            }
        };
        let sample = match once_err.or_else(|| *self.cc_err.lock()) {
            Some(msg) => Err(msg),
            None => {
                if self
                    .pending_apply_rc_looking
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    Ok(CcStatus::LOOKING4CONNECTION)
                } else {
                    let raw = *self.raw_cc.lock();
                    let role = *self.presented_role.lock();
                    Ok(mask_cc_by_role(raw, role, self.toggling.load(Ordering::SeqCst)))
                }
            }
        };
        self.cc_read.pass().await;
        sample.map_err(|msg| anyhow::anyhow!("{msg}"))
    }

    async fn is_vbus_safe0v(&self) -> Result<bool> {
        let err = {
            let mut vbus = self.vbus.lock();
            vbus.vsafe0v_err_once.take().or(vbus.vsafe0v_err)
        };
        let sample = match err {
            Some(msg) => Err(msg),
            None => Ok(self.current_vbus_level() == VbusLevel::Safe0V),
        };
        if matches!(sample, Ok(true)) {
            self.hw_discharge_bleeding.store(false, Ordering::SeqCst);
        }
        self.vsafe0v_read.pass().await;
        sample.map_err(|msg| anyhow::anyhow!("{msg}"))
    }

    async fn is_vbus_present(&self) -> Result<bool> {
        self.vbus_present_read_count.fetch_add(1, Ordering::SeqCst);
        let err = {
            let mut vbus = self.vbus.lock();
            vbus.vbus_present_err_once.take().or(vbus.vbus_present_err)
        };
        let sample = match err {
            Some(msg) => Err(msg),
            None => Ok(self.current_vbus_level() == VbusLevel::Present),
        };
        self.vbus_present_read.pass().await;
        sample.map_err(|msg| anyhow::anyhow!("{msg}"))
    }

    async fn write_vbus_discharge(&self, armed: bool) -> Result<bool> {
        self.discharge_write_attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail_discharge_until_port_reset.load(Ordering::SeqCst)
            || self.fail_discharge_write_once.swap(false, Ordering::SeqCst)
            || self.fail_discharge_write.load(Ordering::SeqCst)
        {
            return Err(anyhow::anyhow!("simulated POWER_CONTROL write failure"));
        }
        if !self.supports_vbus_discharge.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let active = armed || self.discharge_stuck_on.load(Ordering::SeqCst);
        if armed {
            assert!(
                !self.vbus.lock().local_sourced,
                "cannot arm VBUS discharge while sourcing VBUS"
            );
        }
        *self.hw_discharge.lock() = Some(active);
        self.hw_discharge_bleeding
            .store(active && self.current_vbus_level() != VbusLevel::Safe0V, Ordering::SeqCst);
        self.discharge_writes.lock().push(armed);
        self.hw_writes.lock().push(HwWrite::Discharge(armed));
        Ok(active)
    }

    async fn write_role_control(&self, role: RoleControl) -> Result<()> {
        if self.fail_role_write_once.swap(false, Ordering::SeqCst)
            || self.fail_role_write.load(Ordering::SeqCst)
        {
            return Err(anyhow::anyhow!("simulated ROLE_CONTROL write failure"));
        }
        if role.drp {
            assert!(
                role.cc1 == role.cc2 && matches!(role.cc1, CcTermination::Rp | CcTermination::Rd),
                "DRP ROLE_CONTROL requires symmetric Rp/Rp or Rd/Rd (got {role:?})"
            );
        }
        if self.vbus.lock().local_sourced {
            assert!(
                role == RoleControl::FORCE_OPEN
                    || (!role.drp
                        && role.cc1 == CcTermination::Rp
                        && role.cc2 == CcTermination::Rp),
                "cannot write non-Source ROLE_CONTROL {role:?} while sourcing VBUS"
            );
        }
        *self.hw_role.lock() = Some(role);
        *self.presented_role.lock() = role;
        self.toggling.store(false, Ordering::SeqCst);
        let apply_rc_reads = if !role.drp
            && role.cc1 == role.cc2
            && matches!(role.cc1, CcTermination::Rp | CcTermination::Rd)
        {
            self.apply_rc_looking_reads.load(Ordering::SeqCst)
        } else {
            0
        };
        self.pending_apply_rc_looking.store(apply_rc_reads, Ordering::SeqCst);
        self.role_writes.lock().push(role);
        self.hw_writes.lock().push(HwWrite::Role(role));
        Ok(())
    }

    async fn read_role_control(&self) -> Result<Option<RoleControl>> {
        if self.fail_role_read_once.swap(false, Ordering::SeqCst) {
            return Err(anyhow::anyhow!("simulated ROLE_CONTROL read failure"));
        }
        Ok(*self.hw_role.lock())
    }

    async fn look_for_connection(&self) -> Result<()> {
        if self.fail_look_for_connection_once.swap(false, Ordering::SeqCst)
            || self.fail_look_for_connection.load(Ordering::SeqCst)
        {
            return Err(anyhow::anyhow!("simulated COMMAND.Look4Connection write failure"));
        }
        let role = *self.presented_role.lock();
        assert_ne!(
            role,
            RoleControl::FORCE_OPEN,
            "cannot call look_for_connection while ROLE_CONTROL is FORCE_OPEN"
        );
        assert!(
            !self.vbus.lock().local_sourced,
            "cannot call look_for_connection while sourcing VBUS"
        );
        if role.drp
            && role.cc1 == role.cc2
            && matches!(role.cc1, CcTermination::Rp | CcTermination::Rd)
        {
            self.toggling.store(true, Ordering::SeqCst);
        }
        self.toggle_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn write_vbus_source(&self, enable: bool) -> Result<()> {
        if enable {
            assert_ne!(
                *self.hw_sink.lock(),
                Some(true),
                "cannot source VBUS while sink path is open"
            );
            assert_ne!(
                *self.hw_discharge.lock(),
                Some(true),
                "cannot source VBUS while VBUS discharge is armed"
            );
            let role = *self.presented_role.lock();
            assert!(
                !role.drp && role.cc1 == CcTermination::Rp && role.cc2 == CcTermination::Rp,
                "cannot source VBUS without static Rp/Rp ROLE_CONTROL (got {role:?})"
            );
        }
        if enable && self.fail_source_write.load(Ordering::SeqCst) {
            if self.fail_source_write_energizes_vbus.load(Ordering::SeqCst) {
                let mut vbus = self.vbus.lock();
                vbus.local_sourced = true;
                vbus.residual_gap = true;
            }
            return Err(anyhow::anyhow!("simulated VBUS source enable failure"));
        }
        if !enable
            && (self.fail_source_disable.load(Ordering::SeqCst)
                || self.fail_source_disable_until_port_reset.load(Ordering::SeqCst))
        {
            return Err(anyhow::anyhow!("simulated VBUS source disable failure"));
        }
        {
            let mut vbus = self.vbus.lock();
            if !enable
                && vbus.local_sourced
                && self.hold_local_vbus_after_cut.load(Ordering::SeqCst)
            {
                vbus.lingering_local_vbus = true;
            }
            vbus.local_sourced = enable;
        }
        self.source_writes.lock().push(enable);
        self.hw_writes.lock().push(HwWrite::Source(enable));
        Ok(())
    }

    async fn write_vbus_sink(&self, enable: bool) -> Result<bool> {
        if self.fail_sink_write_once.swap(false, Ordering::SeqCst)
            || self.fail_sink_write.load(Ordering::SeqCst)
        {
            return Err(anyhow::anyhow!("simulated SinkVbus write failure"));
        }
        if !self.supports_vbus_sink.load(Ordering::SeqCst) {
            return Ok(false);
        }
        if enable {
            assert!(
                !self.vbus.lock().local_sourced,
                "cannot open VBUS sink path while sourcing VBUS"
            );
        }
        let open = enable || self.sink_stuck_open.load(Ordering::SeqCst);
        *self.hw_sink.lock() = Some(open);
        self.sink_writes.lock().push(enable);
        self.hw_writes.lock().push(HwWrite::Sink(enable));
        Ok(open)
    }
}

impl Typec for FakeTcpc {
    fn typec(&self) -> &TypecPort {
        &self.port
    }

    async fn on_sink_rp_changed(&self, rp: RpValue, wake_lease: Option<&zx::EventPair>) {
        let _guard = ActiveCallbackGuard::enter(&self.active_callbacks);
        if self.yield_in_callbacks.load(Ordering::SeqCst) {
            fasync::yield_now().await;
        }
        self.events.lock().push(format!("sink_rp:{rp:?}:lease={}", wake_lease.is_some()));
    }

    async fn on_unattached(&self) {
        let _guard = ActiveCallbackGuard::enter(&self.active_callbacks);
        self.unattached_count.fetch_add(1, Ordering::SeqCst);
        if self.yield_in_callbacks.load(Ordering::SeqCst) {
            fasync::yield_now().await;
        }
    }

    async fn on_partner_attached(
        &self,
        role: PowerRole,
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        let _guard = ActiveCallbackGuard::enter(&self.active_callbacks);
        let expected_sink = |open| self.supports_vbus_sink.load(Ordering::SeqCst).then_some(open);
        match role {
            PowerRole::Source => {
                let role = *self.presented_role.lock();
                assert!(
                    !role.drp && role.cc1 == CcTermination::Rp && role.cc2 == CcTermination::Rp,
                    "Attached.SRC requires static Rp/Rp ROLE_CONTROL (got {role:?})"
                );
                assert_eq!(*self.hw_sink.lock(), expected_sink(false));
                assert_ne!(*self.hw_discharge.lock(), Some(true));
                assert!(self.vbus.lock().local_sourced);
            }
            PowerRole::Sink => {
                assert_eq!(*self.hw_sink.lock(), expected_sink(true));
                assert!(!self.vbus.lock().local_sourced);
            }
        }
        if self.reentrant_query_in_callbacks.load(Ordering::SeqCst) {
            let _ = self.sample_attachable_role().await.unwrap();
            let _ = self.typec_state();
            let _ = self.orientation();
            let _ = self.accessory();
        }
        self.attach.pass().await;
        if self.yield_in_callbacks.load(Ordering::SeqCst) {
            fasync::yield_now().await;
        }
        *self.source_enabled_at_attach.lock() = Some(self.is_vbus_source_enabled());
        if self.fail_attach.load(Ordering::SeqCst) {
            return Err(anyhow::anyhow!("simulated attach failure"));
        }
        self.events.lock().push(format!("attached:{role:?}:lease={}", wake_lease.is_some()));
        Ok(())
    }

    async fn on_partner_detached(&self, wake_lease: Option<&zx::EventPair>) {
        let _guard = ActiveCallbackGuard::enter(&self.active_callbacks);
        if self.reentrant_query_in_callbacks.load(Ordering::SeqCst) {
            let _ = self.sample_attachable_role().await.unwrap();
            let _ = self.typec_state();
        }
        self.detach.pass().await;
        if self.yield_in_callbacks.load(Ordering::SeqCst) {
            fasync::yield_now().await;
        }
        *self.source_enabled_at_detach.lock() = Some(self.is_vbus_source_enabled());
        self.events.lock().push(format!("detached:lease={}", wake_lease.is_some()));
    }

    async fn on_vsafe0v(&self, wake_lease: Option<&zx::EventPair>) {
        let _guard = ActiveCallbackGuard::enter(&self.active_callbacks);
        self.events.lock().push(format!("vsafe0v:lease={}", wake_lease.is_some()));
    }

    async fn on_port_disabled(&self, reason: DisableReason, wake_lease: Option<&zx::EventPair>) {
        let _guard = ActiveCallbackGuard::enter(&self.active_callbacks);
        let role = self.role_writes.lock().last().copied();
        self.events
            .lock()
            .push(format!("port_disabled:{reason:?}:{role:?}:lease={}", wake_lease.is_some()));
    }

    async fn on_port_enabling(&self, wake_lease: Option<&zx::EventPair>) {
        let _guard = ActiveCallbackGuard::enter(&self.active_callbacks);
        self.events.lock().push(format!("port_enabling:lease={}", wake_lease.is_some()));
    }

    async fn on_port_reset(&self, wake_lease: Option<&zx::EventPair>) {
        let _guard = ActiveCallbackGuard::enter(&self.active_callbacks);
        self.fail_discharge_until_port_reset.store(false, Ordering::SeqCst);
        self.fail_source_disable_until_port_reset.store(false, Ordering::SeqCst);
        self.toggling.store(false, Ordering::SeqCst);
        *self.hw_discharge.lock() = None;
        self.hw_discharge_bleeding.store(false, Ordering::SeqCst);
        *self.hw_sink.lock() = None;
        self.pending_apply_rc_looking.store(0, Ordering::SeqCst);
        *self.hw_role.lock() = None;
        *self.presented_role.lock() = self.port.state.lock().machine.port_type.role_control();
        let source = self.is_vbus_source_enabled();
        let role_writes = self.role_writes.lock().len();
        self.events.lock().push(format!(
            "port_reset:source={source}:role_writes={role_writes}:lease={}",
            wake_lease.is_some()
        ));
    }
}

pub(in crate::tests) struct MinimalTcpc {
    pub(in crate::tests) port: TypecPort,
    pub(in crate::tests) cc: Mutex<CcStatus>,
    pub(in crate::tests) vsafe0v: AtomicBool,
}

impl PortController for MinimalTcpc {
    async fn read_cc_status(&self) -> Result<CcStatus> {
        Ok(*self.cc.lock())
    }
    async fn is_vbus_safe0v(&self) -> Result<bool> {
        Ok(self.vsafe0v.load(Ordering::SeqCst))
    }
    async fn is_vbus_present(&self) -> Result<bool> {
        Ok(false)
    }
}

impl Typec for MinimalTcpc {
    fn typec(&self) -> &TypecPort {
        &self.port
    }
    async fn on_partner_attached(
        &self,
        _role: PowerRole,
        _wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        Ok(())
    }
    async fn on_partner_detached(&self, _wake_lease: Option<&zx::EventPair>) {}
}
