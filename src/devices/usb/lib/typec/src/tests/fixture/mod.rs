// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared [`FakeTcpc`] and [`MinimalTcpc`] test fixtures, synchronization gates, and fake VBUS
//! model.

mod harness;
mod hw;
mod test_port;
mod vbus;

pub(in crate::tests) use harness::*;
pub(in crate::tests) use hw::*;
pub(crate) use test_port::TimerGate;
pub(in crate::tests) use test_port::{TestPort, spawn_test_port};
pub(in crate::tests) use vbus::*;

use crate::tests::*;

/// Driver side of a [`FakeTcpc`] moved into [`spawn_test_port`].
pub(in crate::tests) struct FakeTcpcDriver(pub(in crate::tests) Arc<FakeTcpcHw>);

/// A port controller fake pairing a [`TestPort`] with shared mock hardware controls.
#[derive(Clone)]
pub(in crate::tests) struct FakeTcpc {
    pub(in crate::tests) handle: TestPort<FakeTcpcDriver>,
    shared: Arc<FakeTcpcHw>,
}

impl std::ops::Deref for FakeTcpc {
    type Target = TestPort<FakeTcpcDriver>;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl FakeTcpc {
    /// Returns the current [`TypecState`].
    pub(in crate::tests) fn typec_state(&self) -> TypecState {
        self.handle.status().state
    }

    /// Returns `true` if attached (`Attached.SNK`, `DebugAccessory.SNK`, or Source states).
    pub(in crate::tests) fn is_connected(&self) -> bool {
        self.handle.status().is_connected()
    }

    /// Returns the attached [`PowerRole`], if connected.
    pub(in crate::tests) fn attached_power_role(&self) -> Option<PowerRole> {
        self.handle.status().attached_power_role()
    }

    /// Returns cable plug [`fconnector::Orientation`], or `None` when unattached or unoriented.
    pub(in crate::tests) fn orientation(&self) -> Option<fconnector::Orientation> {
        self.handle.status().orientation
    }

    /// Returns the active [`Accessory`] mode, if any.
    pub(in crate::tests) fn accessory(&self) -> Option<Accessory> {
        self.handle.status().accessory
    }

    /// Returns the committed Sink `Rp` level, or `None` unless attached as a Sink.
    pub(in crate::tests) fn sink_rp_level(&self) -> Option<RpValue> {
        self.handle.status().sink_rp_level
    }

    /// Returns the most recent processed [`CcStatus`] (`Open` while disabled).
    pub(in crate::tests) fn cc_status(&self) -> CcStatus {
        self.handle.status().cc_status
    }

    /// Returns the last written or read `ROLE_CONTROL`, or `None` when unknown or after reset.
    pub(in crate::tests) fn role_control(&self) -> Option<RoleControl> {
        self.handle.status().role_control
    }

    /// Returns `true` if VBUS discharge is armed (or a disarm write failed).
    pub(in crate::tests) fn is_vbus_discharge_armed(&self) -> bool {
        self.handle.status().vbus_discharge_armed
    }

    /// Returns the current [`PortType`].
    pub(in crate::tests) fn port_type(&self) -> PortType {
        self.handle.status().port_type
    }

    /// Returns `true` while VBUS sourcing is active or a stop write failed.
    pub(in crate::tests) fn is_vbus_source_enabled(&self) -> bool {
        self.handle.status().vbus_source_enabled
    }

    /// Returns `true` while VCONN sourcing is active or a stop write failed.
    pub(in crate::tests) fn is_vconn_enabled(&self) -> bool {
        self.handle.status().vconn_enabled
    }

    /// Returns `true` if the port is `Disabled`.
    pub(in crate::tests) fn is_disabled(&self) -> bool {
        self.handle.status().is_disabled()
    }

    /// Returns `true` unless a failed reset recovery or `set_enabled(true)` left `ROLE_CONTROL`
    /// unsynchronized.
    pub(in crate::tests) fn is_role_control_synced(&self) -> bool {
        self.handle.status().role_control_synced
    }

    /// Returns `true` if an `Unattached` `ROLE_CONTROL` / `Look4Connection` write failed or
    /// `role_control_synced` is `false` while enabled.
    pub(in crate::tests) fn is_detection_pending(&self) -> bool {
        self.handle.status().detection_pending
    }

    /// Returns `true` if a debounce timer or async operation is currently in flight.
    pub(in crate::tests) fn is_busy(&self) -> bool {
        self.handle.status().busy
    }

    /// Returns the [`DebounceDirection`] of an active attach or disconnect debounce, if any.
    pub(in crate::tests) fn active_debounce_direction(&self) -> Option<DebounceDirection> {
        self.handle.status().active_debounce_direction
    }

    /// Zero-debounce [`TypecConfig`] defaults used across unit tests.
    pub(in crate::tests) const fn default_config() -> TypecConfig {
        TypecConfig::new()
            .with_cc_debounce(zx::BootDuration::ZERO)
            .with_pd_debounce(zx::BootDuration::ZERO)
            .with_error_recovery(zx::BootDuration::ZERO)
            .with_role_control_settle(zx::BootDuration::ZERO)
            .with_rp_value_change(zx::BootDuration::ZERO)
            .with_vsafe0v_debounce(zx::BootDuration::ZERO)
            .with_discharge_timeout(zx::BootDuration::INFINITE)
            .with_detection_retry(RecoveryConfig::DISABLED)
            .with_sink_debug_accessory_mode(true)
    }

    /// Locks simulated hardware state.
    ///
    /// Callers must drop the returned guard before awaiting or calling other [`FakeTcpc`]
    /// methods, which also acquire this non-reentrant lock.
    pub(in crate::tests) fn hw(&self) -> fuchsia_sync::MutexGuard<'_, HwState> {
        self.shared.hw()
    }

    fn hooks(&self) -> fuchsia_sync::MutexGuard<'_, HwHooks> {
        self.shared.hooks()
    }

    pub(in crate::tests) fn role_writes(&self) -> Vec<RoleControl> {
        self.hw().writes.role_writes()
    }

    pub(in crate::tests) fn sink_writes(&self) -> Vec<bool> {
        self.hw().writes.sink_writes()
    }

    pub(in crate::tests) fn discharge_writes(&self) -> Vec<bool> {
        self.hw().writes.discharge_writes()
    }

    pub(in crate::tests) fn clear_discharge_writes(&self) {
        self.hw().writes.clear_discharge_writes();
    }

    pub(in crate::tests) fn source_writes(&self) -> Vec<bool> {
        self.hw().writes.source_writes()
    }

    pub(in crate::tests) fn clear_source_writes(&self) {
        self.hw().writes.clear_source_writes();
    }

    pub(in crate::tests) fn vconn_writes(&self) -> Vec<Option<fconnector::Orientation>> {
        self.hw().writes.vconn_writes()
    }

    pub(in crate::tests) fn clear_vconn_writes(&self) {
        self.hw().writes.clear_vconn_writes();
    }

    pub(in crate::tests) fn clear_sink_writes(&self) {
        self.hw().writes.clear_sink_writes();
    }

    pub(in crate::tests) fn clear_role_writes(&self) {
        self.hw().writes.clear_role_writes();
    }

    pub(in crate::tests) fn hw_writes(&self) -> Vec<HwWrite> {
        self.shared.hw_writes()
    }

    pub(in crate::tests) fn clear_hw_writes(&self) {
        self.hw().writes.clear_hw_writes();
    }

    pub(in crate::tests) fn events(&self) -> Vec<CallbackEvent> {
        self.shared.events()
    }

    pub(in crate::tests) fn clear_events(&self) {
        self.hw().events.clear();
    }

    #[track_caller]
    pub(in crate::tests) fn assert_has_event(&self, pred: impl Fn(&CallbackEvent) -> bool) {
        let events = self.events();
        assert!(events.iter().any(pred), "expected matching event in {events:?}");
    }

    #[track_caller]
    pub(in crate::tests) fn assert_event_count(
        &self,
        pred: impl Fn(&CallbackEvent) -> bool,
        expected: usize,
    ) {
        let events = self.events();
        let actual = events.iter().filter(|e| pred(e)).count();
        assert_eq!(actual, expected, "unexpected matching event count in {events:?}");
    }

    pub(in crate::tests) fn pending_timer(&self) -> &'static str {
        self.test_state().pending_timer
    }

    pub(in crate::tests) fn telemetry(&self) -> Telemetry {
        self.test_state().telemetry
    }

    pub(in crate::tests) fn hold_reason(&self) -> Option<HoldReason> {
        self.test_state().hold_reason
    }

    pub(in crate::tests) fn try_deadline(&self) -> Option<zx::BootInstant> {
        self.test_state().try_deadline
    }

    pub(in crate::tests) fn cached_sink(&self) -> PowerPathState {
        self.test_state().vbus_sink
    }

    pub(in crate::tests) fn needs_clear_attached(&self) -> bool {
        self.test_state().needs_clear_attached
    }

    pub(in crate::tests) fn cached_discharge(&self) -> PowerPathState {
        self.test_state().vbus_discharge
    }

    pub(in crate::tests) fn vbus_seen_below_present(&self) -> bool {
        self.test_state().vbus_seen_below_present
    }

    pub(in crate::tests) fn is_discharge_timer_active(&self) -> bool {
        self.test_state().discharge_timer_active
    }

    pub(in crate::tests) fn is_vsafe0v_timer_active(&self) -> bool {
        self.test_state().vsafe0v_timer_active
    }

    /// Installs an override for `read_cc_status`. Runs with `hooks` and `state` locked (calling
    /// `FakeTcpc` methods inside the hook deadlocks); returning `Some(res)` returns `res` instead
    /// of reading masked `raw_cc`.
    pub(in crate::tests) fn on_read_cc_status(
        &self,
        hook: impl FnMut(&mut HwState) -> Option<Result<CcStatus>> + Send + 'static,
    ) {
        self.hooks().read_cc_status = Some(Box::new(hook));
    }

    /// Installs an override for `write_role_control`. Runs with `hooks` and `state` locked
    /// (calling `FakeTcpc` methods inside the hook deadlocks); returning `Some(res)`
    /// short-circuits register updates and `WriteLog` recording.
    pub(in crate::tests) fn on_write_role_control(
        &self,
        hook: impl FnMut(RoleControl, &mut HwState) -> Option<Result<()>> + Send + 'static,
    ) {
        self.hooks().write_role_control = Some(Box::new(hook));
    }

    /// Installs an override for `write_vbus_source`. Runs with `hooks` and `state` locked
    /// (calling `FakeTcpc` methods inside the hook deadlocks); returning `Some(res)`
    /// short-circuits `vbus.local_sourced` updates and `WriteLog` recording.
    pub(in crate::tests) fn on_write_vbus_source(
        &self,
        hook: impl FnMut(bool, &mut HwState) -> Option<Result<()>> + Send + 'static,
    ) {
        self.hooks().write_vbus_source = Some(Box::new(hook));
    }

    /// Installs an override for `write_vconn`. Runs with `hooks` and `state` locked (calling
    /// `FakeTcpc` methods inside the hook deadlocks); returning `Some(res)` short-circuits
    /// `hw_vconn` updates and `WriteLog` recording.
    pub(in crate::tests) fn on_write_vconn(
        &self,
        hook: impl FnMut(Option<fconnector::Orientation>, &mut HwState) -> Option<Result<()>>
        + Send
        + 'static,
    ) {
        self.hooks().write_vconn = Some(Box::new(hook));
    }

    pub(in crate::tests) fn clear_hooks(&self) {
        self.hooks().clear();
    }

    pub(in crate::tests) fn cc_read_gate(&self) -> &Gate {
        &self.shared.cc_read
    }

    pub(in crate::tests) fn attach_gate(&self) -> &Gate {
        &self.shared.attach
    }

    pub(in crate::tests) fn detach_gate(&self) -> &Gate {
        &self.shared.detach
    }

    pub(in crate::tests) fn vsafe0v_read_gate(&self) -> &Gate {
        &self.shared.vsafe0v_read
    }

    pub(in crate::tests) async fn reset_to_disconnected(&self) {
        assert!(
            !self.is_busy(),
            "reset_to_disconnected must not be called while the actor is running"
        );
        let (tx, rx) = oneshot::channel();
        self.handle
            .test_mutate(move |state| {
                state.reset_to_disconnected();
                let _ = tx.send(state.machine.port_type.role_control());
            })
            .await;
        let role = rx.await.unwrap();
        self.shared.reset_hw(role);
    }

    pub(in crate::tests) fn new(scope: &fasync::Scope, initial_cc: CcStatus) -> Arc<Self> {
        Self::new_drp_with_config(scope, Self::default_config(), initial_cc)
    }

    /// Creates a [`FakeTcpc`] with `config` forced to [`PortType::Drp`], so it accepts Sink and
    /// Source partners.
    pub(in crate::tests) fn new_drp_with_config(
        scope: &fasync::Scope,
        config: TypecConfig,
        initial_cc: CcStatus,
    ) -> Arc<Self> {
        Self::new_with_config(
            scope,
            config.with_port_type(PortType::Drp(TryRole::None)),
            initial_cc,
        )
    }

    /// Creates a [`FakeTcpc`] on `scope` keeping `config`'s configured [`PortType`].
    pub(in crate::tests) fn new_with_config(
        scope: &fasync::Scope,
        config: TypecConfig,
        initial_cc: CcStatus,
    ) -> Arc<Self> {
        let hw = FakeTcpcHw::new(&config, initial_cc);
        let handle = spawn_test_port(&scope.to_handle(), config, FakeTcpcDriver(Arc::clone(&hw)));
        Arc::new(Self { handle, shared: hw })
    }

    pub(in crate::tests) fn driver(&self) -> FakeTcpcDriver {
        FakeTcpcDriver(Arc::clone(&self.shared))
    }

    pub(in crate::tests) fn set_cc(&self, cc: CcStatus) {
        let mut hw = self.hw();
        hw.raw_cc = cc;
        hw.faults.cc_read.clear_always();
    }

    pub(in crate::tests) fn set_vsafe0v(&self, is_vsafe0v: bool) {
        let mut hw = self.hw();
        hw.faults.vsafe0v.clear_always();
        hw.vbus.override_level = None;
        hw.vbus.residual_gap = !is_vsafe0v;
        if is_vsafe0v {
            hw.vbus.lingering_local_vbus = false;
        }
        if hw.current_vbus_level() == VbusLevel::Safe0V {
            hw.hw_discharge_bleeding = false;
        }
    }

    pub(in crate::tests) fn set_vbus_present(&self, is_present: bool) {
        let mut hw = self.hw();
        hw.faults.vbus_present.clear_always();
        hw.vbus.override_level = None;
        hw.vbus.partner_drives_vbus = is_present;
        if hw.current_vbus_level() == VbusLevel::Safe0V {
            hw.hw_discharge_bleeding = false;
        }
    }

    pub(in crate::tests) fn set_vbus_level(&self, level: VbusLevel) {
        let mut hw = self.hw();
        hw.faults.vsafe0v.clear_always();
        hw.faults.vbus_present.clear_always();
        hw.vbus.override_level = Some(level);
        if level == VbusLevel::Safe0V {
            hw.hw_discharge_bleeding = false;
        }
    }

    pub(in crate::tests) fn current_vbus_level(&self) -> VbusLevel {
        self.hw().current_vbus_level()
    }

    /// Asserts cross-register hardware-model invariants across `typec_state`,
    /// `is_vbus_source_enabled`, `hw_discharge`, `hw_sink`, `hw_role`, and
    /// `is_role_control_synced`.
    pub(in crate::tests) fn assert_tcpci_invariants(&self) {
        let state = self.typec_state();
        let (hw_discharge, hw_sink, hw_role, presented_role, sink_mode) = {
            let hw = self.hw();
            (hw.hw_discharge, hw.hw_sink, hw.hw_role, hw.presented_role, hw.sink_mode)
        };
        let expected_sink = |open| (sink_mode != PowerRailMode::Unsupported).then_some(open);
        if self.is_vbus_source_enabled() {
            assert!(matches!(state, TypecState::AttachedSrc | TypecState::Disabled), "{state:?}");
            assert!(!self.cached_sink().is_enabled());
            assert_ne!(hw_discharge, Some(true));
            assert!(!self.is_vbus_discharge_armed());
            if state == TypecState::AttachedSrc {
                assert_eq!(hw_sink, expected_sink(false));
            } else {
                assert_ne!(hw_sink, Some(true));
            }
        }
        if self.is_vconn_enabled() {
            assert!(matches!(state, TypecState::AttachedSrc | TypecState::Disabled), "{state:?}");
        }
        match state {
            TypecState::AttachedSrc => {
                assert!(
                    !presented_role.drp
                        && presented_role.cc1 == CcTermination::Rp
                        && presented_role.cc2 == CcTermination::Rp,
                    "Attached.SRC requires static Rp/Rp ROLE_CONTROL (got {presented_role:?})"
                );
                assert_eq!(hw_sink, expected_sink(false));
                assert_ne!(hw_discharge, Some(true));
                assert!(!self.is_vbus_discharge_armed());
            }
            TypecState::AttachedSnk | TypecState::DebugAccessorySnk => {
                assert_eq!(hw_sink, expected_sink(true));
                assert_ne!(self.cached_discharge(), PowerPathState::Enabled { confirmed: true });
            }
            TypecState::Disabled => {
                let cached_sink = self.cached_sink();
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
            TypecState::ErrorRecovery => {
                if self.is_role_control_synced()
                    && let Some(role) = hw_role
                {
                    assert_eq!(role, RoleControl::FORCE_OPEN);
                }
            }
            _ => {}
        }
        if !matches!(state, TypecState::Disabled | TypecState::ErrorRecovery)
            && self.is_role_control_synced()
            && let Some(role) = hw_role
        {
            assert_ne!(role, RoleControl::FORCE_OPEN);
        }
        if !self.test_state().sink_debug_accessory_mode {
            assert_eq!(self.accessory(), None);
        }
    }
}

impl PortController for FakeTcpcDriver {
    async fn read_cc_status(&mut self) -> Result<CcStatus> {
        let sample = {
            let mut hooks = self.0.hooks();
            let mut hw = self.0.hw();
            hw.cc_read_count += 1;
            match hw.faults.cc_read.check("simulated CC_STATUS read failure") {
                Err(e) => Err(e),
                Ok(()) => {
                    hooks.read_cc_status.as_mut().and_then(|hook| hook(&mut hw)).unwrap_or_else(
                        || Ok(mask_cc_by_role(hw.raw_cc, hw.presented_role, hw.toggling)),
                    )
                }
            }
        };
        self.0.cc_read.pass().await;
        sample
    }

    async fn is_vbus_safe0v(&mut self) -> Result<bool> {
        let sample = {
            let mut hw = self.0.hw();
            match hw.faults.vsafe0v.check("simulated vSafe0V read failure") {
                Err(e) => Err(e),
                Ok(()) => {
                    let is_safe0v = hw.current_vbus_level() == VbusLevel::Safe0V;
                    if is_safe0v {
                        hw.hw_discharge_bleeding = false;
                    }
                    Ok(is_safe0v)
                }
            }
        };
        self.0.vsafe0v_read.pass().await;
        sample
    }

    async fn is_vbus_present(&mut self) -> Result<bool> {
        let mut hw = self.0.hw();
        hw.vbus_present_read_count += 1;
        hw.faults.vbus_present.check("simulated VbusPresent read failure")?;
        Ok(hw.current_vbus_level() == VbusLevel::Present)
    }

    async fn write_vbus_discharge(&mut self, armed: bool) -> Result<bool> {
        let mut hw = self.0.hw();
        hw.discharge_write_attempts += 1;
        if armed {
            assert!(!hw.vbus.local_sourced, "cannot arm VBUS discharge while sourcing VBUS");
        }
        hw.faults.discharge.check("simulated POWER_CONTROL write failure")?;
        if hw.discharge_mode == PowerRailMode::Unsupported {
            return Ok(false);
        }
        let active = armed || hw.discharge_mode == PowerRailMode::StuckEnabled;
        hw.hw_discharge = Some(active);
        hw.hw_discharge_bleeding = active && hw.current_vbus_level() != VbusLevel::Safe0V;
        hw.writes.push(HwWrite::Discharge(armed));
        Ok(active)
    }

    async fn write_role_control(&mut self, role: RoleControl) -> Result<()> {
        let mut hooks = self.0.hooks();
        let mut hw = self.0.hw();
        assert!(
            !hw.hw_attached_configured
                || (role == RoleControl::FORCE_OPEN
                    && (hw.vbus.local_sourced
                        || hw.hw_vconn == Some(true)
                        || hw.vbus_cut_failed
                        || hw.vconn_cut_failed)),
            "must clear attached state before writing ROLE_CONTROL {role:?}"
        );
        if role.drp {
            assert!(
                role.cc1 == role.cc2 && matches!(role.cc1, CcTermination::Rp | CcTermination::Rd),
                "DRP ROLE_CONTROL requires symmetric Rp/Rp or Rd/Rd (got {role:?})"
            );
        }
        if hw.vbus.local_sourced {
            assert!(
                role == RoleControl::FORCE_OPEN
                    || (!role.drp
                        && role.cc1 == CcTermination::Rp
                        && role.cc2 == CcTermination::Rp),
                "cannot write non-Source ROLE_CONTROL {role:?} while sourcing VBUS"
            );
        }
        hw.faults.role_write.check("simulated ROLE_CONTROL write failure")?;
        if let Some(hook) = hooks.write_role_control.as_mut()
            && let Some(res) = hook(role, &mut hw)
        {
            return res;
        }
        hw.hw_role = Some(role);
        hw.presented_role = role;
        hw.toggling = false;
        hw.writes.push(HwWrite::Role(role));
        Ok(())
    }

    async fn read_role_control(&mut self) -> Result<Option<RoleControl>> {
        let mut hw = self.0.hw();
        hw.faults.role_read.check("simulated ROLE_CONTROL read failure")?;
        Ok(hw.hw_role)
    }

    async fn look_for_connection(&mut self) -> Result<()> {
        let mut hw = self.0.hw();
        assert!(
            !hw.hw_attached_configured,
            "must clear attached state before calling look_for_connection"
        );
        let role = hw.presented_role;
        assert_ne!(
            role,
            RoleControl::FORCE_OPEN,
            "cannot call look_for_connection while ROLE_CONTROL is FORCE_OPEN"
        );
        assert!(!hw.vbus.local_sourced, "cannot call look_for_connection while sourcing VBUS");
        hw.faults.look_for_connection.check("simulated COMMAND.Look4Connection write failure")?;
        if role.drp
            && role.cc1 == role.cc2
            && matches!(role.cc1, CcTermination::Rp | CcTermination::Rd)
        {
            hw.toggling = true;
        }
        hw.toggle_count += 1;
        Ok(())
    }

    async fn write_vbus_source(&mut self, enable: bool) -> Result<()> {
        let mut hooks = self.0.hooks();
        let mut hw = self.0.hw();
        if enable {
            assert_ne!(hw.hw_sink, Some(true), "cannot source VBUS while sink path is open");
            assert_ne!(
                hw.hw_discharge,
                Some(true),
                "cannot source VBUS while VBUS discharge is armed"
            );
            let role = hw.presented_role;
            assert!(
                !role.drp && role.cc1 == CcTermination::Rp && role.cc2 == CcTermination::Rp,
                "cannot source VBUS without static Rp/Rp ROLE_CONTROL (got {role:?})"
            );
        }
        if enable {
            hw.faults.source_enable.check("simulated VBUS source enable failure")?;
        } else if let Err(e) =
            hw.faults.source_disable.check("simulated VBUS source disable failure")
        {
            hw.vbus_cut_failed = true;
            return Err(e);
        }
        if let Some(hook) = hooks.write_vbus_source.as_mut()
            && let Some(res) = hook(enable, &mut hw)
        {
            return res;
        }
        if !enable {
            hw.vbus_cut_failed = false;
        }
        hw.vbus.local_sourced = enable;
        hw.writes.push(HwWrite::Source(enable));
        Ok(())
    }

    async fn write_vconn(&mut self, orientation: Option<fconnector::Orientation>) -> Result<()> {
        let mut hooks = self.0.hooks();
        let mut hw = self.0.hw();
        if let Some(orientation) = orientation {
            assert!(
                hw.hw_role.is_some_and(|rc| !rc.drp && rc.is_static_rp())
                    && !hw.presented_role.drp
                    && hw.presented_role.is_static_rp(),
                "cannot source VCONN without static Rp/Rp ROLE_CONTROL (hw={:?}, presented={:?})",
                hw.hw_role,
                hw.presented_role
            );
            assert_eq!(
                hw.raw_cc.orientation(),
                Some(orientation),
                "VCONN orientation {orientation:?} must match committed CC orientation"
            );
            hw.faults.vconn_enable.check("simulated VCONN enable failure")?;
        } else if let Err(e) = hw.faults.vconn_disable.check("simulated VCONN disable failure") {
            hw.vconn_cut_failed = true;
            return Err(e);
        }
        if let Some(hook) = hooks.write_vconn.as_mut()
            && let Some(res) = hook(orientation, &mut hw)
        {
            return res;
        }
        if orientation.is_none() {
            hw.vconn_cut_failed = false;
        }
        hw.hw_vconn = Some(orientation.is_some());
        hw.writes.push(HwWrite::Vconn(orientation));
        Ok(())
    }

    async fn write_vbus_sink(&mut self, enable: bool) -> Result<bool> {
        let mut hw = self.0.hw();
        if enable {
            assert!(!hw.vbus.local_sourced, "cannot open VBUS sink path while sourcing VBUS");
        }
        hw.faults.sink.check("simulated SinkVbus write failure")?;
        if hw.sink_mode == PowerRailMode::Unsupported {
            return Ok(false);
        }
        let open = enable || hw.sink_mode == PowerRailMode::StuckEnabled;
        hw.hw_sink = Some(open);
        hw.writes.push(HwWrite::Sink(enable));
        Ok(open)
    }

    async fn configure_attached(
        &mut self,
        role: PowerRole,
        orientation: fconnector::Orientation,
    ) -> Result<()> {
        let mut hw = self.0.hw();
        let presented = hw.presented_role;
        assert!(
            !presented.drp && presented != RoleControl::FORCE_OPEN,
            "must not configure attached state while ROLE_CONTROL is {presented:?}"
        );
        assert!(
            !hw.hw_attached_configured,
            "must clear previous attached controller state before configure_attached"
        );
        assert!(
            !hw.vbus.local_sourced && hw.hw_vconn != Some(true),
            "must call configure_attached before enabling VBUS or VCONN sourcing"
        );
        hw.configure_attached_attempts += 1;
        hw.faults.configure_attached.check("simulated configure_attached failure")?;
        hw.hw_attached_configured = true;
        hw.writes.push(HwWrite::ConfigureAttached(role, orientation));
        Ok(())
    }

    async fn clear_attached(&mut self) -> Result<()> {
        let mut hw = self.0.hw();
        hw.clear_attached_attempts += 1;
        hw.faults.clear_attached.check("simulated clear_attached failure")?;
        hw.hw_attached_configured = false;
        hw.writes.push(HwWrite::ClearAttached);
        Ok(())
    }
}

impl Typec for FakeTcpcDriver {
    async fn on_sink_rp_changed(&mut self, rp: RpValue, wake_lease: Option<&zx::EventPair>) {
        let should_yield = self.0.hw().yield_in_callbacks;
        if should_yield {
            fasync::yield_now().await;
        }
        self.0.hw().events.push(CallbackEvent::SinkRp { rp, lease: wake_lease.is_some() });
    }

    async fn on_unattached(&mut self) {
        let should_yield = {
            let mut hw = self.0.hw();
            hw.unattached_count += 1;
            hw.yield_in_callbacks
        };
        if should_yield {
            fasync::yield_now().await;
        }
    }

    async fn on_partner_attached(
        &mut self,
        partner: AttachInfo,
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        let role = partner.role;
        let should_yield = {
            let hw = self.0.hw();
            let expected_sink = |open| (hw.sink_mode != PowerRailMode::Unsupported).then_some(open);
            match role {
                PowerRole::Source => {
                    let presented = hw.presented_role;
                    assert!(
                        !presented.drp
                            && presented.cc1 == CcTermination::Rp
                            && presented.cc2 == CcTermination::Rp,
                        "Attached.SRC requires static Rp/Rp ROLE_CONTROL (got {presented:?})"
                    );
                    assert_eq!(hw.hw_sink, expected_sink(false));
                    assert_ne!(hw.hw_discharge, Some(true));
                    assert!(hw.vbus.local_sourced);
                }
                PowerRole::Sink => {
                    assert_eq!(hw.hw_sink, expected_sink(true));
                    assert!(!hw.vbus.local_sourced);
                }
            }
            hw.yield_in_callbacks
        };
        self.0.attach.pass().await;
        if should_yield {
            fasync::yield_now().await;
        }
        let mut hw = self.0.hw();
        if partner.vconn_enabled {
            assert_eq!(hw.hw_vconn, Some(true));
        }
        hw.source_enabled_at_attach = Some(hw.vbus.local_sourced);
        hw.last_attach_info = Some(partner);
        hw.faults.attach.check("simulated attach failure")?;
        hw.events.push(CallbackEvent::Attached { role, lease: wake_lease.is_some() });
        Ok(())
    }

    async fn on_partner_detached(&mut self, wake_lease: Option<&zx::EventPair>) {
        let should_yield = self.0.hw().yield_in_callbacks;
        self.0.detach.pass().await;
        if should_yield {
            fasync::yield_now().await;
        }
        let mut hw = self.0.hw();
        hw.source_enabled_at_detach = Some(hw.vbus.local_sourced);
        hw.events.push(CallbackEvent::Detached { lease: wake_lease.is_some() });
    }

    async fn on_vsafe0v(&mut self, wake_lease: Option<&zx::EventPair>) {
        self.0.hw().events.push(CallbackEvent::Vsafe0v { lease: wake_lease.is_some() });
    }

    async fn on_port_disabled(
        &mut self,
        reason: DisableReason,
        wake_lease: Option<&zx::EventPair>,
    ) {
        let mut hw = self.0.hw();
        let role = hw.writes.role_writes().last().copied();
        hw.events.push(CallbackEvent::PortDisabled { reason, role, lease: wake_lease.is_some() });
    }

    async fn on_port_enabling(&mut self, wake_lease: Option<&zx::EventPair>) {
        self.0.hw().events.push(CallbackEvent::PortEnabling { lease: wake_lease.is_some() });
    }

    async fn on_port_reset(&mut self, is_disabled: bool, wake_lease: Option<&zx::EventPair>) {
        let mut hw = self.0.hw();
        let source = hw.vbus.local_sourced;
        hw.last_reset_disabled = Some(is_disabled);
        hw.faults.clear_until_reset();
        hw.toggling = false;
        hw.hw_discharge = None;
        hw.hw_vconn = None;
        hw.hw_discharge_bleeding = false;
        hw.hw_attached_configured = false;
        hw.vbus_cut_failed = false;
        hw.vconn_cut_failed = false;
        hw.hw_sink = None;
        hw.hw_role = None;
        hw.presented_role = hw.reset_role;
        let role_writes = hw.writes.role_writes().len();
        hw.events.push(CallbackEvent::PortReset {
            source,
            role_writes,
            lease: wake_lease.is_some(),
        });
    }
}

pub(in crate::tests) struct MinimalTcpc {
    pub(in crate::tests) cc: Arc<Mutex<CcStatus>>,
    pub(in crate::tests) vsafe0v: Arc<AtomicBool>,
}

impl MinimalTcpc {
    pub(in crate::tests) fn new(cc: CcStatus, vsafe0v: bool) -> Self {
        Self { cc: Arc::new(Mutex::new(cc)), vsafe0v: Arc::new(AtomicBool::new(vsafe0v)) }
    }

    pub(in crate::tests) fn spawn(
        scope: &fasync::Scope,
        config: TypecConfig,
        cc: CcStatus,
        vsafe0v: bool,
    ) -> (TestPort<MinimalTcpc>, Arc<Mutex<CcStatus>>, Arc<AtomicBool>) {
        let driver = Self::new(cc, vsafe0v);
        let cc = Arc::clone(&driver.cc);
        let vsafe0v = Arc::clone(&driver.vsafe0v);
        let handle = spawn_test_port(&scope.to_handle(), config, driver);
        (handle, cc, vsafe0v)
    }
}

impl PortController for MinimalTcpc {
    async fn read_cc_status(&mut self) -> Result<CcStatus> {
        Ok(*self.cc.lock())
    }
    async fn is_vbus_safe0v(&mut self) -> Result<bool> {
        Ok(self.vsafe0v.load(Ordering::SeqCst))
    }
    async fn is_vbus_present(&mut self) -> Result<bool> {
        Ok(false)
    }
}

impl Typec for MinimalTcpc {
    async fn on_partner_attached(
        &mut self,
        _partner: AttachInfo,
        _wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        Ok(())
    }
    async fn on_partner_detached(&mut self, _wake_lease: Option<&zx::EventPair>) {}
}
