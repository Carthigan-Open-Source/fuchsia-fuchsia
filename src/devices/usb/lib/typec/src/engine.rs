// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Single-owner [`TypecPort`] state machine engine and exclusive [`PortTurn`] execution context.

use crate::cc::{PowerRole, RoleControl, RpValue};
use crate::error::{Error, Result};
use crate::port::{
    PortConfig, PortType, TypecConfig, TypecInspectSnapshot, TypecState, TypecStatus,
};
use crate::runner::PortState;
use crate::timer::{EnableStatus, PendingTimer, TimerKind, TimerOutcome, wait_timer};
use crate::typec::{PortController, Typec};
use fidl_next_fuchsia_hardware_usb_connector as fconnector;
use fuchsia_async as fasync;

/// Whether a `CC_STATUS` sample came from a runtime alert or cold-boot initial sync.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CcSampleMode {
    /// Sample `CC_STATUS` on an interrupt alert.
    Alert,
    /// Synchronize port state with initial hardware `CC_STATUS`, skipping `tCCDebounce` when a
    /// Source partner already supplies VBUS.
    InitialSync,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnGuard {
    /// Borrowed sub-context (`with_wake_lease` / `without_wake_lease`) or completed root turn.
    None,
    /// Active read-only root turn; clears `busy` on drop without poisoning.
    ReadOnly,
    /// Active mutating root turn; poisons `turn_aborted` and rolls back on drop.
    Mutating,
}

/// Exclusive single-turn execution context combining [`TypecPort`] and `&mut T`.
///
/// Root turns guard [`TypecPort`] busy state and uncommitted attach rollback across future
/// cancellation via [`Drop`].
pub(crate) struct PortTurn<'a, T> {
    pub(crate) port: &'a mut TypecPort,
    pub(crate) driver: &'a mut T,
    pub(crate) wake_lease: Option<&'a zx::EventPair>,
    guard: TurnGuard,
}

impl<T> Drop for PortTurn<'_, T> {
    fn drop(&mut self) {
        let mutating = match self.guard {
            TurnGuard::None => return,
            TurnGuard::ReadOnly => false,
            TurnGuard::Mutating => true,
        };
        self.port.state.abort_turn(mutating);
        self.port.publish_snapshot();
    }
}

impl<'a, T: PortController + Typec> PortTurn<'a, T> {
    pub(crate) fn new(
        port: &'a mut TypecPort,
        driver: &'a mut T,
        wake_lease: Option<&'a zx::EventPair>,
    ) -> Self {
        port.begin_turn();
        Self { port, driver, wake_lease, guard: TurnGuard::Mutating }
    }

    pub(crate) fn new_read_only(port: &'a mut TypecPort, driver: &'a mut T) -> Self {
        port.begin_turn();
        Self { port, driver, wake_lease: None, guard: TurnGuard::ReadOnly }
    }

    pub(crate) fn finish(mut self) {
        self.guard = TurnGuard::None;
        self.port.finish_turn();
    }

    pub(crate) fn finish_action(mut self) {
        self.guard = TurnGuard::None;
        self.port.finish_action_turn();
    }

    pub(crate) fn state(&mut self) -> &mut PortState {
        &mut self.port.state
    }

    pub(crate) fn is_vbus_source_enabled(&self) -> bool {
        self.port.state.runner.hw.is_source_enabled()
    }

    pub(crate) fn is_vconn_enabled(&self) -> bool {
        self.port.state.runner.hw.is_vconn_enabled()
    }

    pub(crate) fn is_vbus_discharge_armed(&self) -> bool {
        self.port.state.runner.hw.vbus_discharge.is_enabled()
    }

    pub(crate) fn is_disabled(&self) -> bool {
        self.port.state.machine.is_disabled()
    }

    pub(crate) fn is_role_control_synced(&self) -> bool {
        self.port.state.runner.hw.role_sync.is_role_synced()
    }

    pub(crate) const fn typec_state(&self) -> TypecState {
        self.port.state.machine.typec_state()
    }

    pub(crate) fn role_control(&self) -> Option<RoleControl> {
        self.port.state.runner.hw.role_control
    }

    pub(crate) fn orientation(&self) -> Option<fconnector::Orientation> {
        self.port.state.machine.orientation()
    }

    /// Returns a sub-context carrying `wake_lease`.
    pub(crate) fn with_wake_lease<'b>(
        &'b mut self,
        wake_lease: Option<&'b zx::EventPair>,
    ) -> PortTurn<'b, T> {
        PortTurn { port: self.port, driver: self.driver, wake_lease, guard: TurnGuard::None }
    }

    /// Returns a sub-context without the turn's wake lease so helper-armed timers only retain
    /// any wake lease they already hold.
    pub(crate) fn without_wake_lease(&mut self) -> PortTurn<'_, T> {
        self.with_wake_lease(None)
    }

    /// Arms or clears `kind`'s [`crate::timer::DeadlineSlot`]: clears the slot when `kind` has no
    /// active deadline, preserves an active countdown for `Vsafe0v` / `DischargeTimeout`, or stores
    /// the new deadline for [`TypecPort::wait_next_timer`].
    pub(crate) fn arm_timer(&mut self, kind: TimerKind) {
        self.port.arm_timer_with_lease(kind, self.wake_lease);
    }

    pub(crate) async fn notify_unattached(&mut self) {
        self.port.publish_snapshot();
        self.driver.on_unattached().await;
    }

    pub(crate) async fn notify_partner_attached_cb(&mut self, role: PowerRole) -> Result<()> {
        let partner = self.state().attach_info(role);
        self.port.publish_snapshot();
        self.driver.on_partner_attached(partner, self.wake_lease).await.map_err(Error::Driver)
    }

    pub(crate) async fn notify_sink_rp_changed(&mut self, rp: RpValue) {
        self.port.publish_snapshot();
        self.driver.on_sink_rp_changed(rp, self.wake_lease).await;
    }

    pub(crate) async fn notify_partner_detached_cb(&mut self) {
        self.port.publish_snapshot();
        self.driver.on_partner_detached(self.wake_lease).await;
    }

    pub(crate) async fn notify_vsafe0v(&mut self, wake_lease: Option<&zx::EventPair>) {
        self.port.publish_snapshot();
        self.driver.on_vsafe0v(wake_lease).await;
    }

    pub(crate) async fn notify_port_disabled(&mut self, reason: crate::typec::DisableReason) {
        self.port.publish_snapshot();
        self.driver.on_port_disabled(reason, self.wake_lease).await;
    }

    pub(crate) async fn notify_port_enabling(&mut self) {
        self.port.publish_snapshot();
        self.driver.on_port_enabling(self.wake_lease).await;
    }

    pub(crate) async fn notify_port_reset(&mut self) {
        let is_disabled = self.state().machine.is_disabled();
        self.port.publish_snapshot();
        self.driver.on_port_reset(is_disabled, self.wake_lease).await;
    }

    async fn run_unit_action(&mut self, action: UnitAction) -> Result<()> {
        match action {
            UnitAction::CcStatus(mode) => self.handle_cc_status(mode).await,
            UnitAction::VbusChange => self.handle_vbus_change().await,
            UnitAction::RefreshRoleControl => self.handle_refresh_role_control().await,
            UnitAction::SetPortType(pt) => self.handle_set_port_type(pt).await,
            UnitAction::VbusFault => {
                self.teardown_source_session(crate::source::SourceTeardown::VbusFault).await
            }
            UnitAction::VconnFault => self.handle_vconn_fault().await,
            UnitAction::SourceSupplyLost => {
                self.teardown_source_session(crate::source::SourceTeardown::SupplyLost).await
            }
            UnitAction::RetrySourceAttach => self.retry_source_attach().await,
            UnitAction::RecoverFromReset => self.recover_from_reset().await,
        }
    }

    async fn sample_attachable_role_on_hw(&mut self) -> Result<Option<PowerRole>> {
        if self.state().machine.is_disabled() || !self.state().runner.hw.role_sync.is_role_synced()
        {
            return Ok(None);
        }
        let cc_status = self.driver.read_cc_status().await.map_err(Error::Driver)?;
        let state = self.state();
        if cc_status.looking4connection {
            log::debug!(
                "Type-C port is searching for a connection (Looking4Connection); treating as disconnected"
            );
        }
        Ok(state.machine.attachable_role(cc_status))
    }
}

/// Port action dispatched by [`TypecPort::run_unit_turn`].
enum UnitAction {
    /// Sample `CC_STATUS` for an alert or initial hardware sync.
    CcStatus(CcSampleMode),
    /// Sample VBUS to qualify a pending attach, detect Sink VBUS loss, or debounce `vSafe0V`.
    VbusChange,
    /// Read `ROLE_CONTROL` from hardware and record it.
    RefreshRoleControl,
    /// Switch the port between [`PortType::Sink`] and [`PortType::Drp`].
    SetPortType(PortType),
    /// Tear down VBUS sourcing on an over-current or over-voltage fault.
    VbusFault,
    /// Stop sourcing VCONN on a VCONN over-current fault without dropping VBUS.
    VconnFault,
    /// Tear down `Attached.SRC` when the VBUS source supply goes away.
    SourceSupplyLost,
    /// Retry a Source attach held after an earlier attach failure or supply loss.
    RetrySourceAttach,
    /// Restore port state after a controller register reset or an aborted turn.
    RecoverFromReset,
}

/// Single-owner Type-C state machine engine driven directly via `&mut self` turns and
/// [`Self::wait_next_timer`] / [`Self::run_timer`].
///
/// [`TypecPort`] owns no background tasks or locks; all hardware operations ([`PortController`])
/// and policy callbacks ([`Typec`]) execute sequentially against `&mut (impl PortController + Typec)`
/// passed into each turn.
///
/// Except for [`Self::wait_next_timer`] and the read-only [`Self::refresh_role_control`] /
/// [`Self::sample_attachable_role`], dropping any mutating turn future mid-await poisons the engine:
/// - clears all armed timers (releasing their wake leases) and any pending `tErrorRecovery` hold;
/// - resets any uncommitted attach state and latches any interrupted [`Typec::on_partner_attached`]
///   or [`Typec::on_partner_detached`] callback so subsequent [`Self::recover_from_reset`] invokes
///   `on_partner_detached` strictly before [`Typec::on_port_reset`];
/// - clears `busy` and sets [`TypecStatus::turn_aborted`] (`turn_aborted` in Inspect), while
///   hardware VBUS/VCONN sourcing may remain active until recovery runs; and
/// - causes every turn (including fault handlers) except [`Self::recover_from_reset`] to return
///   `Err(Error::TurnAborted)` and timers not to fire, so direct callers must respond to
///   `Err(Error::TurnAborted)` by calling [`Self::recover_from_reset`].
pub struct TypecPort {
    pub(crate) config: PortConfig,
    pub(crate) state: PortState,
    on_publish: Option<Box<dyn FnMut(TypecInspectSnapshot) + Send>>,
    #[cfg(test)]
    on_test_publish: Option<Box<dyn FnMut(&PortState) + Send>>,
}

impl std::fmt::Debug for TypecPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypecPort").field("status", &self.status()).finish_non_exhaustive()
    }
}

impl Drop for TypecPort {
    fn drop(&mut self) {
        self.state.reset_on_drop();
        self.publish_snapshot();
    }
}

impl TypecPort {
    /// Creates a new [`TypecPort`] configured by `config`.
    pub fn new(config: TypecConfig) -> Self {
        Self {
            config: config.timing,
            state: PortState::new(&config),
            on_publish: None,
            #[cfg(test)]
            on_test_publish: None,
        }
    }

    /// Registers an observer invoked whenever turn boundaries or [`Typec`] callbacks publish an
    /// updated [`TypecInspectSnapshot`], including rollback on [`Drop`].
    pub fn with_snapshot_observer(
        mut self,
        observer: impl FnMut(TypecInspectSnapshot) + Send + 'static,
    ) -> Self {
        self.on_publish = Some(Box::new(observer));
        self
    }

    #[cfg(test)]
    pub(crate) fn set_test_observer(&mut self, observer: impl FnMut(&PortState) + Send + 'static) {
        self.on_test_publish = Some(Box::new(observer));
    }

    /// Returns the port's current [`TypecStatus`].
    pub fn status(&self) -> TypecStatus {
        self.state.status()
    }

    /// Captures an immutable [`TypecInspectSnapshot`] of the port's state and telemetry.
    pub fn inspect_snapshot(&self) -> TypecInspectSnapshot {
        TypecInspectSnapshot(self.state.snapshot())
    }

    /// Records the port's Type-C state and telemetry properties directly onto `node`.
    pub fn record_typec_inspect(&self, node: &fuchsia_inspect::Node) {
        self.inspect_snapshot().record(node);
    }

    pub(crate) fn publish_snapshot(&mut self) {
        #[cfg(test)]
        if let Some(observer) = &mut self.on_test_publish {
            observer(&self.state);
        }
        if self.on_publish.is_some() {
            let snapshot = self.inspect_snapshot();
            if let Some(observer) = &mut self.on_publish {
                observer(snapshot);
            }
        }
    }

    pub(crate) fn begin_turn(&mut self) {
        debug_assert!(!self.state.runner.turn_busy);
        self.state.runner.turn_busy = true;
        self.publish_snapshot();
    }

    /// Marks the current turn finished, clears any per-turn residual-bleed latch, and publishes
    /// updated snapshots.
    pub(crate) fn finish_turn(&mut self) {
        self.state.runner.committed_callback = None;
        self.state.runner.pending_residual_bleed = false;
        self.state.runner.turn_busy = false;
        self.publish_snapshot();
    }

    /// Arms any pending bounded backoff timer, then finishes the turn and publishes state.
    pub(crate) fn finish_action_turn(&mut self) {
        self.maybe_arm_detection_retry();
        self.finish_turn();
    }

    /// Arms or clears `kind`'s [`crate::timer::DeadlineSlot`]: clears the slot when `kind` has no
    /// active deadline, preserves an active countdown for `Vsafe0v` / `DischargeTimeout`, or stores
    /// the new deadline for [`Self::wait_next_timer`].
    pub(crate) fn arm_timer_with_lease(
        &mut self,
        kind: TimerKind,
        wake_lease: Option<&zx::EventPair>,
    ) {
        let now = fasync::BootInstant::now();
        let Some(deadline) = kind.deadline_for(&self.state, &self.config, now) else {
            kind.slot_mut(&mut self.state.runner).clear();
            return;
        };
        let slot = kind.slot_mut(&mut self.state.runner);
        if !kind.replaces_existing() && slot.retain_active(wake_lease) {
            return;
        }
        slot.replace(kind, deadline, wake_lease);
    }

    /// Arms the next bounded `detection_retry` timer when eligible and attempts remain, or clears
    /// stale backoff state otherwise.
    pub(crate) fn maybe_arm_detection_retry(&mut self) {
        if !self.state.can_retry_detection() {
            self.state.runner.detection_retry.clear();
            return;
        }
        let Some(attempt) =
            self.state.runner.detection_retry.next_attempt(self.config.detection_retry)
        else {
            return;
        };
        self.arm_timer_with_lease(TimerKind::DetectionRetry { attempt }, None);
    }

    pub(crate) fn is_detection_retry_exhausted(&self) -> bool {
        self.state.runner.detection_retry.is_exhausted(self.config.detection_retry)
    }

    /// Returns the earliest valid armed timer whose deadline is at or before `at` (clamped to now
    /// so timers never fire early), pruning any stale timer slots first.
    pub fn next_due_timer(&mut self, at: fasync::BootInstant) -> Option<PendingTimer> {
        if self.state.runner.turn_aborted {
            return None;
        }
        let at = at.min(fasync::BootInstant::now());
        let (timer, pruned) = self.state.next_valid_deadline_matching(|t| t.deadline <= at);
        if pruned {
            self.publish_snapshot();
        }
        timer
    }

    /// Awaits the next valid armed deadline timer (or pends forever if no timer is armed or a prior
    /// mutating turn was dropped before [`Self::recover_from_reset`]).
    ///
    /// Cancel-safe for use in `futures::select_biased!`.
    pub async fn wait_next_timer(&mut self) -> PendingTimer {
        if self.state.runner.turn_aborted {
            return std::future::pending().await;
        }
        let (ungated, pruned) = self.state.next_valid_deadline_matching(|_| true);
        if pruned {
            self.publish_snapshot();
        }
        match ungated {
            Some(t) => wait_timer(t).await,
            None => std::future::pending().await,
        }
    }

    /// Fires a timer returned by [`Self::wait_next_timer`] or [`Self::next_due_timer`] on
    /// `driver`, no-oping and returning `None` if the timer is not yet due or was already
    /// superseded or cancelled. Returns [`Some(TimerOutcome::EnableCompleted)`] when a deferred
    /// [`Self::set_enabled`]`(true)` `tErrorRecovery` hold finishes.
    ///
    /// Not cancel-safe: await to completion (dropping a mutating turn mid-await clears armed
    /// timers and their wake leases, rolls back uncommitted attach callbacks, clears `busy`, and sets
    /// [`TypecStatus::turn_aborted`] so every other turn returns `Err(Error::TurnAborted)` until
    /// [`Self::recover_from_reset`]).
    #[must_use]
    pub async fn run_timer(
        &mut self,
        driver: &mut (impl PortController + Typec),
        timer: PendingTimer,
    ) -> Option<TimerOutcome> {
        if self.state.runner.turn_aborted {
            return None;
        }
        if timer.kind.slot_mut(&mut self.state.runner).id() != Some(timer.id) {
            return None;
        }
        if timer.deadline > fasync::BootInstant::now() {
            return None;
        }
        if !timer.kind.can_fire(&self.state) {
            self.state.prune_stale_timer(timer.kind);
            self.publish_snapshot();
            return None;
        }
        let wake_lease = timer.kind.slot_mut(&mut self.state.runner).take_if_id(timer.id)?;
        let debounce_timer = self.state.machine.debounce_timer();
        let mut turn = PortTurn::new(self, driver, wake_lease.as_ref());
        let outcome = turn.handle_timer_expired(timer.kind, debounce_timer).await;
        turn.finish_action();
        outcome
    }

    async fn run_unit_turn(
        &mut self,
        driver: &mut (impl PortController + Typec),
        wake_lease: Option<&zx::EventPair>,
        action: UnitAction,
    ) -> Result<()> {
        if self.state.runner.turn_aborted && !matches!(action, UnitAction::RecoverFromReset) {
            return Err(Error::TurnAborted);
        }
        let is_read_only = matches!(action, UnitAction::RefreshRoleControl);
        let mut turn = if is_read_only {
            PortTurn::new_read_only(self, driver)
        } else {
            PortTurn::new(self, driver, wake_lease)
        };
        let res = turn.run_unit_action(action).await;
        if is_read_only {
            turn.finish();
        } else {
            turn.finish_action();
        }
        res
    }

    /// Processes a hardware `CC_STATUS` alert interrupt (first retrying any stuck VBUS/VCONN
    /// source cut outside Source attached states, pending `ROLE_CONTROL` sync, or pending
    /// `Unattached` connection detection). Call after clearing the interrupt so bursts coalesce in
    /// hardware.
    ///
    /// No-ops without I/O when `Disabled`, `ROLE_CONTROL` is synchronized, both VBUS and VCONN
    /// sourcing are off, and no attached controller state cleanup (`clear_attached`) is pending
    /// (including while waiting in `EnableHold` after [`Self::set_enabled`]`(true)`).
    ///
    /// Not cancel-safe: await to completion (dropping a mutating turn sets
    /// [`TypecStatus::turn_aborted`] and blocks all turns until [`Self::recover_from_reset`]).
    pub async fn handle_cc_status(
        &mut self,
        driver: &mut (impl PortController + Typec),
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        self.run_unit_turn(driver, wake_lease, UnitAction::CcStatus(CcSampleMode::Alert)).await
    }

    /// Synchronizes port state once at driver startup with initial hardware `CC_STATUS` on `driver`,
    /// returning `Err` if cutting boot sourcing, reading `ROLE_CONTROL`, writing `Unattached`
    /// `ROLE_CONTROL`, or starting detection fails.
    ///
    /// - Reads `ROLE_CONTROL` if [`TypecStatus::role_control`] is still `None` and cuts boot VBUS
    ///   and configured VCONN before sampling VBUS.
    /// - Immediately commits `Attached.SNK` / `DebugAccessory.SNK` when a Source partner already
    ///   supplies VBUS (for dead-battery boot charging); debounces `tCCDebounce` for Sink or
    ///   unpowered Source partners.
    /// - Otherwise enters `Unattached`, invokes [`Typec::on_unattached`], and starts detection.
    ///
    /// Not cancel-safe: await to completion.
    pub async fn sync_initial_state(
        &mut self,
        driver: &mut (impl PortController + Typec),
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        self.run_unit_turn(driver, wake_lease, UnitAction::CcStatus(CcSampleMode::InitialSync))
            .await
    }

    /// Processes a VBUS status change interrupt on `driver` (qualifies Source `vSafe0V` and Sink
    /// VBUS-present attaches, detaches Sink sessions on VBUS loss, retries pending cuts/sync/
    /// detection, and debounces `vsafe0v_debounce` before disarming discharge and invoking
    /// [`Typec::on_vsafe0v`]).
    ///
    /// Not cancel-safe: await to completion.
    pub async fn handle_vbus_change(
        &mut self,
        driver: &mut (impl PortController + Typec),
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        self.run_unit_turn(driver, wake_lease, UnitAction::VbusChange).await
    }

    /// Reads `ROLE_CONTROL` from hardware via [`PortController::read_role_control`] and records
    /// any returned value for [`TypecStatus::role_control`].
    ///
    /// Read-only on drop (does not poison), though it returns `Err` while
    /// [`TypecStatus::turn_aborted`] is `true`.
    pub async fn refresh_role_control(
        &mut self,
        driver: &mut (impl PortController + Typec),
    ) -> Result<()> {
        self.run_unit_turn(driver, None, UnitAction::RefreshRoleControl).await
    }

    /// Updates [`PortType`] on `driver`, keeping any active Sink session uninterrupted, deferring
    /// across Sink sessions, or stopping VBUS/VCONN sourcing, discharging residual VBUS, and
    /// tearing down Source / `Try.SNK` / `TryWait.SRC` through `ErrorRecovery`.
    ///
    /// Not cancel-safe: await to completion.
    pub async fn set_port_type(
        &mut self,
        driver: &mut (impl PortController + Typec),
        port_type: PortType,
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        self.run_unit_turn(driver, wake_lease, UnitAction::SetPortType(port_type)).await
    }

    /// Handles a VBUS over-current or over-voltage fault on `driver`, holding an active Source
    /// partner in `AttachWait.SRC` until unplug (or disabling via
    /// [`crate::DisableReason::SourceStuck`] if stopping VBUS fails).
    ///
    /// Not cancel-safe: await to completion.
    pub async fn handle_vbus_fault(
        &mut self,
        driver: &mut (impl PortController + Typec),
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        self.run_unit_turn(driver, wake_lease, UnitAction::VbusFault).await
    }

    /// Handles a VCONN overcurrent fault on `driver`, stopping VCONN without tearing down VBUS or
    /// the connection (or tearing down and disabling if stopping VCONN fails).
    ///
    /// Callers masking individual fault bits (for example keeping VCONN OCP masked while
    /// persistent) should clear the hardware fault status *after* `handle_vconn_fault` stops
    /// VCONN so an immediately re-asserting short circuit is not masked or cleared prematurely.
    ///
    /// Not cancel-safe: await to completion.
    pub async fn handle_vconn_fault(
        &mut self,
        driver: &mut (impl PortController + Typec),
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        self.run_unit_turn(driver, wake_lease, UnitAction::VconnFault).await
    }

    /// Handles loss of the VBUS boost supply in Source attached states on `driver`, cutting VBUS
    /// and holding the partner in `AttachWait.SRC` (`supply_lost`) until [`Self::retry_source_attach`].
    ///
    /// Not cancel-safe: await to completion.
    pub async fn handle_source_supply_lost(
        &mut self,
        driver: &mut (impl PortController + Typec),
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        self.run_unit_turn(driver, wake_lease, UnitAction::SourceSupplyLost).await
    }

    /// Retries a held Source attach once supply is available on `driver`.
    ///
    /// Not cancel-safe: await to completion.
    pub async fn retry_source_attach(
        &mut self,
        driver: &mut (impl PortController + Typec),
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        self.run_unit_turn(driver, wake_lease, UnitAction::RetrySourceAttach).await
    }

    /// Enables (`true`) or disables (`false`) port CC terminations on `driver`, returning
    /// `Ok(EnableStatus::Holding)` if enabling must wait for the remaining `tErrorRecovery` hold.
    ///
    /// When `Ok(EnableStatus::Holding)` is returned, keep pumping [`Self::wait_next_timer`] /
    /// [`Self::run_timer`] until the hold ends via one of:
    /// 1. [`Self::run_timer`] returning [`Some(TimerOutcome::EnableCompleted)`] at expiry;
    /// 2. [`Self::set_enabled`]`(false)` cancelling the hold inline;
    /// 3. another [`Self::set_enabled`]`(true)` after the deadline finishing inline (making any
    ///    earlier timer token return `None` from [`Self::run_timer`]);
    /// 4. dropping a mutating turn mid-await, which clears the hold and sets
    ///    [`TypecStatus::turn_aborted`] until [`Self::recover_from_reset`] (a non-aborted
    ///    `recover_from_reset` refreshes the hold deadline without ending it).
    ///
    /// Not cancel-safe: await to completion.
    pub async fn set_enabled(
        &mut self,
        driver: &mut (impl PortController + Typec),
        enabled: bool,
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<EnableStatus> {
        if self.state.runner.turn_aborted {
            return Err(Error::TurnAborted);
        }
        let mut turn = PortTurn::new(self, driver, wake_lease);
        let res = if enabled {
            turn.enable_port().await
        } else {
            turn.disable_port().await.map(|()| EnableStatus::Complete)
        };
        turn.finish_action();
        res
    }

    /// Recovers from a controller register reset (or an aborted mutating turn) on `driver` by
    /// cutting any active VBUS/VCONN sourcing, detaching any partner, invoking
    /// [`Typec::on_port_reset`], restoring `Disabled` (`FORCE_OPEN`), pulsing `ErrorRecovery`
    /// (`FORCE_OPEN` for `tErrorRecovery` when `TypecConfig::with_reset_error_recovery(true)` is
    /// set), or restoring `Unattached` (`ROLE_CONTROL` + detection), and clearing
    /// [`TypecStatus::turn_aborted`].
    ///
    /// Not cancel-safe: await to completion.
    pub async fn recover_from_reset(
        &mut self,
        driver: &mut (impl PortController + Typec),
        wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        self.run_unit_turn(driver, wake_lease, UnitAction::RecoverFromReset).await
    }

    /// Samples `CC_STATUS` via [`PortController::read_cc_status`] and returns the instantaneous
    /// attachable [`PowerRole`] without mutating port state or poisoning on drop (returns
    /// `Err(Error::TurnAborted)` while [`TypecStatus::turn_aborted`] is `true`).
    pub async fn sample_attachable_role(
        &mut self,
        driver: &mut (impl PortController + Typec),
    ) -> Result<Option<PowerRole>> {
        if self.state.runner.turn_aborted {
            return Err(Error::TurnAborted);
        }
        let mut turn = PortTurn::new_read_only(self, driver);
        let res = turn.sample_attachable_role_on_hw().await;
        turn.finish();
        res
    }
}
