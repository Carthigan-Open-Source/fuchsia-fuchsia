// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! VBUS sink/discharge tracking, `ROLE_CONTROL` presentation, and cached controller writes.

use crate::cc::{CcTermination, PowerRole, RoleControl};
use crate::engine::PortTurn;
use crate::error::{Error, Result};
use crate::port::{PortType, TypecState};
use crate::runner::{PortState, retry_once};
use crate::timer::{DischargeTimeoutKind, TimerKind};
use crate::typec::{PortController, Typec};
use fidl_next_fuchsia_hardware_usb_connector::Orientation;
use fuchsia_async as fasync;

/// Cached hardware switch state for [`crate::PortController::write_vbus_discharge`] and
/// [`crate::PortController::write_vbus_sink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PowerPathState {
    /// No confirmed write yet, or an enable (`true`) write failed when not enabled.
    Unknown,
    /// Last confirmed write disabled/disarmed the path (`false`), or `write_vbus_discharge(true)`
    /// / `write_vbus_sink(true)` reported `Ok(false)` (unsupported or externally managed).
    Disabled,
    /// Active, or potentially still active after a write error or `vSafe0V` dip; `confirmed = false`
    /// forces the next write in either direction and schedules disarm retries.
    Enabled { confirmed: bool },
}

impl PowerPathState {
    pub(crate) const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled { .. })
    }

    pub(crate) const fn is_unconfirmed_enabled(self) -> bool {
        matches!(self, Self::Enabled { confirmed: false })
    }

    pub(crate) const fn matches_confirmed(self, enabled: bool) -> bool {
        matches!(
            (self, enabled),
            (Self::Enabled { confirmed: true }, true) | (Self::Disabled, false)
        )
    }

    const fn after_write_error(self) -> Self {
        if self.is_enabled() { Self::Enabled { confirmed: false } } else { Self::Unknown }
    }
}

/// Sync status of hardware `ROLE_CONTROL` and `Unattached` connection detection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoleSync {
    /// `ROLE_CONTROL` and connection detection match the port's state.
    Synced,
    /// `ROLE_CONTROL` was not wiped by a reset, while an enabled `Unattached` `ROLE_CONTROL`
    /// write or `Look4Connection` failed and is pending retry.
    DetectionPending,
    /// A controller register reset or failed `set_enabled(true)` `ROLE_CONTROL` write left
    /// `ROLE_CONTROL` unsynchronized; `CC_STATUS` must not be decoded and `Disabled` must rewrite
    /// `FORCE_OPEN`.
    ResetUnsynced,
}

impl RoleSync {
    /// Whether `ROLE_CONTROL` has been confirmed since startup or the last register reset.
    pub(crate) const fn is_role_synced(self) -> bool {
        !matches!(self, Self::ResetUnsynced)
    }

    /// Records a successful `write_role_control`: clears `ResetUnsynced` to `Synced` when
    /// `disabled`, or to `DetectionPending` when enabled until `Unattached` detection
    /// (`Look4Connection` or leaving `Unattached`) completes.
    pub(crate) fn on_role_written(&mut self, disabled: bool) {
        if *self == Self::ResetUnsynced {
            *self = if disabled { Self::Synced } else { Self::DetectionPending };
        }
    }

    /// Marks `Unattached` detection as needing retry without downgrading `ResetUnsynced`.
    pub(crate) fn mark_detection_pending(&mut self) {
        if *self == Self::Synced {
            *self = Self::DetectionPending;
        }
    }

    /// Clears `DetectionPending` once `Unattached` detection completes or the port leaves
    /// `Unattached`, preserving `ResetUnsynced`.
    pub(crate) fn clear_detection_pending(&mut self) {
        if *self == Self::DetectionPending {
            *self = Self::Synced;
        }
    }
}

/// Cached VBUS source state written through [`crate::PortController::write_vbus_source`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceState {
    /// Initial or post-reset state before `write_vbus_source(false)` has been confirmed.
    Unknown,
    /// Confirmed off (`write_vbus_source(false)` succeeded).
    Off,
    /// `write_vbus_source(true)` was issued (succeeded, or failed with a failed recovery cut), or
    /// an initial or post-reset cut failed.
    Enabled,
}

/// Cached power-path and `ROLE_CONTROL` sync state controlled by [`crate::TypecPort`].
pub(crate) struct HardwareState {
    /// Last `ROLE_CONTROL` confirmed written to or read from hardware, or `None` before the first
    /// write or read or after a controller register reset (for Inspect and port-owned checks).
    pub(crate) role_control: Option<RoleControl>,
    /// When hardware `ROLE_CONTROL` last changed via [`PortTurn::commit_role_control`], for
    /// settling static (`DRP = 0`) CC terminations before re-sampling `CC_STATUS`.
    pub(crate) last_role_write_at: Option<fasync::BootInstant>,
    /// Cached state written through [`crate::PortController::write_vbus_source`].
    pub(crate) vbus_source: SourceState,
    /// Cached state written through [`crate::PortController::write_vconn`].
    pub(crate) vconn: SourceState,
    /// Cached state of [`crate::PortController::write_vbus_discharge`].
    pub(crate) vbus_discharge: PowerPathState,
    /// Cached state of [`crate::PortController::write_vbus_sink`].
    pub(crate) vbus_sink: PowerPathState,
    /// Whether VBUS has been observed below `vVBUSPresent` since the current VBUS discharge was
    /// armed, distinguishing external partner VBUS arrival in `Unattached` from our own decaying
    /// 5 V Source rail.
    pub(crate) vbus_seen_below_present: bool,
    /// Sync status of `ROLE_CONTROL` and `Unattached` connection detection.
    pub(crate) role_sync: RoleSync,
    /// Whether [`crate::PortController::clear_attached`] must run before writing `ROLE_CONTROL`
    /// or restarting connection detection (initialized `true` at cold boot so any bootloader-armed
    /// state clears first; cleared on confirmed `clear_attached` or controller register reset).
    pub(crate) needs_clear_attached: bool,
}

impl HardwareState {
    pub(crate) const fn new() -> Self {
        Self {
            role_control: None,
            last_role_write_at: None,
            vbus_source: SourceState::Unknown,
            vconn: SourceState::Unknown,
            vbus_discharge: PowerPathState::Unknown,
            vbus_sink: PowerPathState::Unknown,
            vbus_seen_below_present: false,
            role_sync: RoleSync::Synced,
            needs_clear_attached: true,
        }
    }

    pub(crate) const fn is_source_enabled(&self) -> bool {
        matches!(self.vbus_source, SourceState::Enabled)
    }

    pub(crate) const fn is_vconn_enabled(&self) -> bool {
        matches!(self.vconn, SourceState::Enabled)
    }

    pub(crate) const fn is_any_source_enabled(&self) -> bool {
        self.is_source_enabled() || self.is_vconn_enabled()
    }

    pub(crate) const fn is_source_confirmed_off(&self) -> bool {
        matches!(self.vbus_source, SourceState::Off)
    }

    pub(crate) const fn is_vconn_confirmed_off(&self) -> bool {
        matches!(self.vconn, SourceState::Off)
    }

    pub(crate) fn allows_best_effort_clear_attached(&self, role: RoleControl) -> bool {
        role == RoleControl::FORCE_OPEN && self.is_any_source_enabled()
    }

    /// Invalidates cached hardware power-path and termination assumptions after a controller
    /// register reset, preserving [`SourceState::Enabled`] so recovery still cuts an active VBUS
    /// source or VCONN rail and resetting non-enabled VBUS/VCONN states to
    /// [`SourceState::Unknown`] so recovery re-confirms sourcing is off.
    pub(crate) fn invalidate_after_controller_reset(&mut self) {
        self.role_control = None;
        self.last_role_write_at = None;
        if self.vbus_source != SourceState::Enabled {
            self.vbus_source = SourceState::Unknown;
        }
        if self.vconn != SourceState::Enabled {
            self.vconn = SourceState::Unknown;
        }
        self.vbus_discharge = PowerPathState::Unknown;
        self.vbus_sink = PowerPathState::Unknown;
        self.vbus_seen_below_present = false;
        self.role_sync = RoleSync::ResetUnsynced;
        self.needs_clear_attached = false;
    }

    /// Returns the static `ROLE_CONTROL` target to commit for `role` when attached.
    ///
    /// [`PortType::Sink`] ports without `DRP = 1` keep [`RoleControl::STATIC_RD`] (so non-TCPCI
    /// fixed-`Rd` controllers whose `write_role_control` only accepts `STATIC_RD` succeed) unless
    /// single-pin `Rd/Open` matching `sink_pin` was already presented at boot; otherwise standard
    /// single-pin Sink attaches lock to `Rd/Open` or `Open/Rd` while `DebugAccessory.SNK` keeps
    /// `Rd/Rd`, and Sources use `Rp/Rp`.
    pub(crate) fn desired_attach_role(
        &self,
        port_type: PortType,
        role: PowerRole,
        sink_pin: Option<Orientation>,
    ) -> RoleControl {
        let base = self.role_control.unwrap_or_else(|| port_type.role_control());
        match role {
            PowerRole::Sink => {
                if port_type == PortType::Sink && !self.role_control.is_some_and(|rc| rc.drp) {
                    if let Some(rc) = self.role_control
                        && rc_matches_sink_pin(rc, sink_pin)
                    {
                        rc
                    } else {
                        RoleControl::STATIC_RD
                    }
                } else {
                    base.resolved(PowerRole::Sink, sink_pin)
                }
            }
            PowerRole::Source => base.resolved(PowerRole::Source, None),
        }
    }

    /// Returns `true` when hardware `ROLE_CONTROL` has not yet committed the expected static
    /// terminations for an attached session in `role`.
    pub(crate) fn needs_role_commit(
        &self,
        port_type: PortType,
        role: PowerRole,
        sink_pin: Option<Orientation>,
    ) -> bool {
        if !self.role_sync.is_role_synced() {
            return true;
        }
        let expected = self.desired_attach_role(port_type, role, sink_pin);
        self.role_control
            .is_none_or(|rc| rc.drp || rc.cc1 != expected.cc1 || rc.cc2 != expected.cc2)
    }

    /// Returns a replacement static `ROLE_CONTROL` only when entering `AttachWait(role)` with a
    /// known non-DRP `FORCE_OPEN` or opposite-role termination (e.g. left by a bootloader). Normal
    /// `DRP = 1` and matching static roles stay untouched across `AttachWait` and commit `DRP = 0`
    /// on `Attached` (TCPCI Rev 2.0 Ver 1.3 Figure 4-24).
    pub(crate) const fn attach_wait_role_fix(&self, role: PowerRole) -> Option<RoleControl> {
        let Some(rc) = self.role_control else {
            return None;
        };
        if rc.drp {
            return None;
        }
        match role {
            PowerRole::Sink
                if !matches!(rc.cc1, CcTermination::Rd) && !matches!(rc.cc2, CcTermination::Rd) =>
            {
                Some(RoleControl::STATIC_RD)
            }
            PowerRole::Source
                if !matches!(rc.cc1, CcTermination::Rp) || !matches!(rc.cc2, CcTermination::Rp) =>
            {
                Some(rc.resolved(PowerRole::Source, None))
            }
            _ => None,
        }
    }
}

const fn rc_matches_sink_pin(rc: RoleControl, sink_pin: Option<Orientation>) -> bool {
    !rc.drp
        && match sink_pin {
            Some(Orientation::Normal) => {
                matches!((rc.cc1, rc.cc2), (CcTermination::Rd, CcTermination::Open))
            }
            Some(Orientation::Reverse) => {
                matches!((rc.cc1, rc.cc2), (CcTermination::Open, CcTermination::Rd))
            }
            _ => matches!((rc.cc1, rc.cc2), (CcTermination::Rd, CcTermination::Rd)),
        }
}

/// Classification of VBUS on entering or bounding `TryWait.SRC`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TryWaitSrcVbus {
    /// Already at or below `vSafe0V`.
    Safe0v,
    /// Above `vSafe0V` and below `vVBUSPresent`; safe to bleed with hardware discharge.
    Residual,
    /// Live 5 V partner VBUS or unreadable `is_vbus_present()`; skip hardware discharge so live
    /// VBUS is not clamped, while keeping the `DischargeTimeout` safety bound active.
    PartnerLive,
}

/// VBUS state observed on entering `Unattached`, used by [`UnattachedPowerPlan::decide`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnattachedVbus {
    /// Below `vSafe0V`.
    Safe0v,
    /// Above `vSafe0V` from an ended session or an already-confirmed residual discharge not yet
    /// observed below `vVBUSPresent`.
    Residual,
    /// Above `vSafe0V` and below `vVBUSPresent` on a non-detach entry when VBUS has already been
    /// seen below `vVBUSPresent` or discharge is not yet confirmed armed.
    SubPresentGap,
    /// Live 5 V partner VBUS on a non-detach entry when VBUS has already been seen below
    /// `vVBUSPresent` or discharge is not yet confirmed armed.
    PartnerLive,
}

/// Power-path actions [`PortTurn::plan_unattached_power`] selects when entering `Unattached`,
/// reconciled by [`PortTurn::reconcile_hw`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnattachedPowerPlan {
    /// Whether to close any open or unknown VBUS sink path (`write_vbus_sink(false)`).
    pub(crate) close_sink: bool,
    /// Whether VBUS discharge should be armed (`true`) or disarmed (`false`).
    pub(crate) arm_discharge: bool,
}

impl UnattachedPowerPlan {
    /// Chooses whether `Unattached` closes the sink path and arms VBUS discharge:
    /// - [`UnattachedVbus::Safe0v`]: VBUS is already below `vSafe0V`, so close any sink path and
    ///   disarm discharge.
    /// - [`UnattachedVbus::PartnerLive`]: entering `Unattached` without a prior detach while 5 V
    ///   partner VBUS is present (when discharge is not confirmed armed or VBUS has already been
    ///   seen below `vVBUSPresent`, e.g. dead-battery sinking, a held Sink whose CC glitched
    ///   `SNK.Open` under load, or a legacy Type-A-to-C cable whose VBUS mated before CC settled)
    ///   preserves the sink path and disarms discharge rather than clamping live partner VBUS.
    /// - [`UnattachedVbus::Residual`] | [`UnattachedVbus::SubPresentGap`]: close the sink path and
    ///   arm discharge to bleed residual or sub-`vVBUSPresent` VBUS to `vSafe0V`.
    pub(crate) const fn decide(vbus: UnattachedVbus) -> Self {
        match vbus {
            UnattachedVbus::Safe0v => Self { close_sink: true, arm_discharge: false },
            UnattachedVbus::PartnerLive => Self { close_sink: false, arm_discharge: false },
            UnattachedVbus::Residual | UnattachedVbus::SubPresentGap => {
                Self { close_sink: true, arm_discharge: true }
            }
        }
    }
}

/// Hardware register or power-path target paired with its transient-error retry behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target<T> {
    value: T,
    retry: bool,
}

impl<T> Target<T> {
    /// Attempts the hardware write once without retrying on error.
    pub(crate) const fn once(value: T) -> Self {
        Self { value, retry: false }
    }

    /// Retries the hardware write once on a transient error via [`retry_once`].
    pub(crate) const fn retry(value: T) -> Self {
        Self { value, retry: true }
    }
}

/// Desired `ROLE_CONTROL` write phase relative to power-path updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoleTarget {
    /// Enforce terminations (`FORCE_OPEN` or session `DRP = 0` commit) before touching power paths.
    BeforePower(Target<RoleControl>),
    /// Re-synchronize `ROLE_CONTROL::FORCE_OPEN` while disabled before closing power paths.
    Disabled(Target<RoleControl>),
    /// Present `Unattached` terminations after sink/discharge updates.
    Unattached(Target<RoleControl>),
}

/// Target hardware configuration reconciled by [`PortTurn::reconcile_hw`] /
/// [`PortTurn::reconcile_hw_strict`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DesiredHw {
    pub(crate) role: Option<RoleTarget>,
    pub(crate) sink: Option<Target<bool>>,
    pub(crate) discharge: Option<Target<bool>>,
}

/// Non-fatal per-step errors from [`PortTurn::reconcile_hw`].
#[derive(Default)]
pub(crate) struct ReconcileOutcome {
    pub(crate) role_err: Option<Error>,
    pub(crate) sink_err: Option<Error>,
}

/// Returns the static `ROLE_CONTROL` (`DRP = 0`) to commit on attaching as `role` (single-pin
/// `Rd/Open` or `Open/Rd` for standard Sink attach, `Rd/Rd` for `DebugAccessory.SNK` or fixed
/// `PortType::Sink`, or `Rp/Rp` for Source), or `None` if hardware already matches (TCPCI Rev 2.0
/// Ver 1.3 Figure 4-24).
pub(crate) fn desired_attach_role(state: &PortState, role: PowerRole) -> Option<RoleControl> {
    let sink_pin = state.machine.standard_sink_orientation();
    if !state.runner.hw.needs_role_commit(state.machine.port_type, role, sink_pin) {
        return None;
    }
    Some(state.runner.hw.desired_attach_role(state.machine.port_type, role, sink_pin))
}

// Macro because `FnMut` closures cannot return futures borrowing `&mut self`.
macro_rules! attempt {
    ($retry:expr, $action:expr, $op:expr) => {
        if $retry { retry_once!($action, $op) } else { $op.await }
    };
}

impl<T: PortController + Typec> PortTurn<'_, T> {
    /// Reads VBUS thresholds and computes the [`UnattachedPowerPlan`] for entering `Unattached`.
    pub(crate) async fn plan_unattached_power(
        &mut self,
        detached_from: Option<PowerRole>,
    ) -> (UnattachedVbus, UnattachedPowerPlan) {
        let detached = detached_from.is_some();
        let (already_discharging, seen_below_present) = {
            let state = self.state();
            (
                state.runner.hw.vbus_discharge.matches_confirmed(true),
                state.runner.hw.vbus_seen_below_present,
            )
        };
        let safe0v = self.driver.is_vbus_safe0v().await.unwrap_or_else(|e| {
            log::warn!("Failed to read vSafe0V; assuming VBUS is above vSafe0V: {e:?}");
            false
        });
        let vbus = if safe0v {
            UnattachedVbus::Safe0v
        } else if detached || (already_discharging && !seen_below_present) {
            UnattachedVbus::Residual
        } else if self.driver.is_vbus_present().await.unwrap_or_else(|e| {
            log::warn!(
                "Failed to read VBUS presence on Unattached entry; assuming live VBUS: {e:?}"
            );
            true
        }) {
            UnattachedVbus::PartnerLive
        } else {
            UnattachedVbus::SubPresentGap
        };
        (vbus, UnattachedPowerPlan::decide(vbus))
    }

    /// Updates `vbus_seen_below_present` and arms `DischargeTimeout` if an unconfirmed-enabled
    /// discharge remains active after `!plan.arm_discharge` reconciliation (armed cases are bounded
    /// inside [`Self::reconcile_hw`]).
    pub(crate) fn finish_unattached_power_tracking(
        &mut self,
        detached_from: Option<PowerRole>,
        vbus: UnattachedVbus,
        plan: UnattachedPowerPlan,
    ) {
        match detached_from {
            Some(PowerRole::Source) => {
                self.state().runner.hw.vbus_seen_below_present = false;
            }
            Some(PowerRole::Sink) if self.is_vbus_discharge_armed() => {
                self.state().runner.hw.vbus_seen_below_present = true;
            }
            None if vbus == UnattachedVbus::SubPresentGap && self.is_vbus_discharge_armed() => {
                self.state().runner.hw.vbus_seen_below_present = true;
            }
            Some(PowerRole::Sink) | None => {}
        }
        if !plan.arm_discharge && self.is_vbus_discharge_armed() {
            self.arm_timer(TimerKind::DischargeTimeout(DischargeTimeoutKind::Initial));
        }
    }

    async fn apply_role_target(&mut self, target: RoleTarget, abort_on_err: bool) -> Result<()> {
        let (is_unattached, action, role_target) = match target {
            RoleTarget::BeforePower(t) => (false, "commit ROLE_CONTROL", t),
            RoleTarget::Disabled(t) => (false, "resynchronize disabled ROLE_CONTROL", t),
            RoleTarget::Unattached(t) => (true, "present Unattached ROLE_CONTROL", t),
        };
        let role = role_target.value;
        // Pre-clear outside attempt() so a transient clear_attached error does not nest 2x2 retries.
        let best_effort_clear = self.state().runner.hw.allows_best_effort_clear_attached(role);
        if let Err(e) = self.ensure_attached_cleared().await {
            if !best_effort_clear {
                if is_unattached {
                    self.state().runner.hw.role_sync.mark_detection_pending();
                }
                return Err(e);
            }
            log::warn!(
                "Proceeding with ROLE_CONTROL {role:?} after clear_attached failed while sourcing is stuck: {e:?}"
            );
        }
        let res = attempt!(role_target.retry, action, self.write_role_control_if_changed(role));
        if let Err(ref e) = res
            && is_unattached
        {
            self.state().runner.hw.role_sync.mark_detection_pending();
            if !abort_on_err {
                log::warn!("Failed to present Unattached ROLE_CONTROL {role:?}: {e:?}");
            }
        }
        res
    }

    async fn reconcile_hw_inner(
        &mut self,
        desired: DesiredHw,
        abort_on_err: bool,
    ) -> (ReconcileOutcome, Option<Error>) {
        let mut outcome = ReconcileOutcome::default();

        if let Some(role @ (RoleTarget::BeforePower(_) | RoleTarget::Disabled(_))) = desired.role
            && let Err(e) = self.apply_role_target(role, abort_on_err).await
        {
            if abort_on_err {
                return (outcome, Some(e));
            }
            outcome.role_err = Some(e);
        }

        if let Some(Target { value: false, retry }) = desired.sink
            && let Err(e) = attempt!(retry, "close VBUS sink path", self.set_vbus_sink(false))
        {
            if abort_on_err {
                return (outcome, Some(e));
            }
            log::error!("Failed to close VBUS sink path: {e:?}");
            outcome.sink_err = Some(e);
        }

        if let Some(Target { value: arm, retry }) = desired.discharge {
            let action = if arm { "arm VBUS discharge" } else { "disarm VBUS discharge" };
            if let Err(e) = attempt!(retry, action, self.set_vbus_discharge(arm)) {
                if abort_on_err {
                    return (outcome, Some(e));
                }
                log::warn!("Failed to {action}: {e:?}");
            }
            // Re-arm the safety bound whenever discharge remains armed (or an `AttachWait.SRC`
            // `vSafe0V` bound is active), even if this arm write failed or reported unsupported.
            if arm {
                let (armed, needs_bound) = {
                    let state = self.state();
                    (
                        state.runner.hw.vbus_discharge.is_enabled(),
                        state.machine.needs_vsafe0v_bound(),
                    )
                };
                if needs_bound {
                    self.arm_vsafe0v_bound();
                } else if armed {
                    self.arm_timer(TimerKind::DischargeTimeout(DischargeTimeoutKind::Initial));
                }
            }
        }

        if let Some(role @ RoleTarget::Unattached(_)) = desired.role
            && let Err(e) = self.apply_role_target(role, abort_on_err).await
        {
            if abort_on_err {
                return (outcome, Some(e));
            }
            outcome.role_err = Some(e);
        }

        if let Some(Target { value: true, retry }) = desired.sink
            && let Err(e) = attempt!(retry, "open VBUS sink path", self.set_vbus_sink(true))
        {
            if abort_on_err {
                return (outcome, Some(e));
            }
            outcome.sink_err = Some(e);
        }

        (outcome, None)
    }

    /// Reconciles hardware registers (`ROLE_CONTROL`, sink path, and VBUS discharge) toward
    /// `desired` in safe teardown-before-bringup order (`BeforePower`/`Disabled` role → close sink
    /// → discharge → `Unattached` role → open sink).
    ///
    /// Close-sink, discharge, and `Unattached` `ROLE_CONTROL` failures are logged directly without
    /// aborting later steps; pre-power/disabled `role` and `sink` failures are returned in
    /// [`ReconcileOutcome`] for caller handling.
    pub(crate) async fn reconcile_hw(&mut self, desired: DesiredHw) -> ReconcileOutcome {
        self.reconcile_hw_inner(desired, false).await.0
    }

    /// Reconciles hardware registers toward `desired` in safe teardown-before-bringup order,
    /// aborting immediately on the first failed step.
    pub(crate) async fn reconcile_hw_strict(&mut self, desired: DesiredHw) -> Result<()> {
        match self.reconcile_hw_inner(desired, true).await.1 {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Writes `target` through [`Self::commit_role_control`] unless it is already presented and
    /// synchronized. Callers must run `ensure_attached_cleared` beforehand unless forcing open
    /// while sourcing stays stuck.
    pub(crate) async fn write_role_control_if_changed(
        &mut self,
        target: RoleControl,
    ) -> Result<()> {
        debug_assert!(
            !self.state().runner.hw.needs_clear_attached
                || self.state().runner.hw.allows_best_effort_clear_attached(target)
        );
        let needs_write = {
            let state = self.state();
            !state.runner.hw.role_sync.is_role_synced()
                || state.runner.hw.role_control != Some(target)
        };
        if needs_write {
            self.commit_role_control(target).await?;
        }
        Ok(())
    }

    /// Retries stopping a stuck VBUS or VCONN source outside `Attached.SRC`, clearing any
    /// remaining attached state while disabled and arming residual discharge + `vSafe0V`
    /// monitoring once a stuck VBUS source is cut.
    pub(crate) async fn retry_stuck_sources(&mut self, context: &str) {
        let (retry_vconn, retry_vbus, retry_clear) = {
            let state = self.state();
            let hw = &state.runner.hw;
            (
                hw.is_vconn_enabled() && !state.machine.should_source_vconn(),
                hw.is_source_enabled() && !state.machine.typec_state().is_sourcing_vbus(),
                state.machine.is_disabled() && hw.needs_clear_attached,
            )
        };
        if !retry_vconn && !retry_vbus && !retry_clear {
            return;
        }
        if retry_vconn {
            let _ = self.ensure_vconn_off().await;
        }
        let vbus_cut = retry_vbus && self.ensure_vbus_source_off().await.is_ok();
        if self.is_disabled() {
            let _ = self.ensure_attached_cleared().await;
        }
        if vbus_cut {
            if self.state().machine.allows_vsafe0v_disarm() {
                let _ = self.arm_residual_vbus_discharge(context).await;
                self.maybe_start_vsafe0v_timer(context).await;
            } else {
                self.state().runner.pending_residual_bleed = false;
            }
        }
    }

    /// Ensures VBUS sourcing is off ([`SourceState::Off`]), retrying once on a transient error.
    pub(crate) async fn ensure_vbus_source_off(&mut self) -> Result<()> {
        let current = self.state().runner.hw.vbus_source;
        if current == SourceState::Off {
            return Ok(());
        }
        // Snapshot before retrying: a failed write from `Unknown` promotes `vbus_source` to
        // `Enabled` before retry, and cold-boot unknown cuts must not latch residual bleed.
        let was_enabled = current == SourceState::Enabled;
        retry_once!("stop sourcing VBUS", self.set_vbus_source(false))
            .inspect_err(|e| log::error!("Failed to stop sourcing VBUS: {e:?}"))?;
        if was_enabled {
            self.state().runner.pending_residual_bleed = true;
        }
        Ok(())
    }

    /// Ensures VCONN sourcing is off ([`SourceState::Off`]), retrying once on a transient error.
    pub(crate) async fn ensure_vconn_off(&mut self) -> Result<()> {
        let (vconn, vconn_source) = {
            let state = self.state();
            (state.runner.hw.vconn, state.machine.vconn_source)
        };
        if vconn == SourceState::Off || (vconn == SourceState::Unknown && !vconn_source) {
            return Ok(());
        }
        retry_once!("stop sourcing VCONN", self.disable_vconn())
            .inspect_err(|e| log::error!("Failed to stop sourcing VCONN: {e:?}"))
    }

    /// Bleeds residual VBUS on our own rail toward `vSafe0V` (`was_sourcing`, an already-armed
    /// discharge across a controller reset, `AttachWait.SRC`, or `TryWait.SRC`), bounding it with
    /// `DischargeTimeout`; in `AttachWait.SRC` and `TryWait.SRC` the bound runs even if the
    /// discharge write itself fails or reports unsupported. Returns `true` when VBUS was still above
    /// `vSafe0V`.
    pub(crate) async fn arm_residual_vbus_discharge(&mut self, context: &str) -> bool {
        if !self.should_bleed_residual_vbus(context).await {
            self.state().runner.pending_residual_bleed = false;
            return false;
        }
        let _ = self
            .reconcile_hw(DesiredHw { discharge: Some(Target::once(true)), ..DesiredHw::default() })
            .await;
        self.state().runner.pending_residual_bleed = false;
        true
    }

    /// Cuts VBUS this port was sourcing and starts discharging residual VBUS toward `vSafe0V`
    /// (R2.5 §4.5.2.2.9.2: VBUS must be off within `tVBUSOFF`), returning whether VBUS sourcing is
    /// now off.
    pub(crate) async fn cut_sourced_vbus(&mut self, context: &str) -> bool {
        if !self.is_vbus_source_enabled() {
            return true;
        }
        if self.ensure_vbus_source_off().await.is_ok() {
            let _ = self.arm_residual_vbus_discharge(context).await;
            true
        } else {
            false
        }
    }

    /// Cuts VCONN and VBUS this port was sourcing and starts discharging residual VBUS toward
    /// `vSafe0V` before partner callbacks run (R2.5 §4.5.2.2.9.2: VBUS must be off within `tVBUSOFF`
    /// of leaving `Attached.SRC`), returning whether both VCONN and VBUS sourcing are now off.
    pub(crate) async fn cut_sourced_power(&mut self, context: &str) -> bool {
        let vconn_off = self.ensure_vconn_off().await.is_ok();
        let vbus_off = self.cut_sourced_vbus(context).await;
        vconn_off && vbus_off
    }

    /// Disables VCONN sourcing through [`crate::PortController::write_vconn`]`(None)`.
    ///
    /// If disabling fails from [`SourceState::Unknown`], promotes state to [`SourceState::Enabled`]
    /// and keeps the 240 ms VCONN recovery floor armed. Once a stuck VCONN rail turns off while
    /// `Disabled`, refreshes `disabled_at` so `tErrorRecovery` starts after VCONN stops.
    async fn disable_vconn(&mut self) -> Result<()> {
        debug_assert_ne!(self.state().runner.hw.vconn, SourceState::Off);
        let vconn_res = self.driver.write_vconn(None).await.map_err(Error::Driver);
        if let Err(e) = vconn_res {
            let state = self.state();
            if state.runner.hw.vconn == SourceState::Unknown {
                state.runner.hw.vconn = SourceState::Enabled;
                state.runner.was_sourcing_vconn = true;
            }
            return Err(e);
        }
        let state = self.state();
        let was_enabled = state.runner.hw.vconn == SourceState::Enabled;
        state.runner.hw.vconn = SourceState::Off;
        if was_enabled && state.machine.is_disabled() {
            // R2.5 §4.5.2.2.2.1 & Table 4-34: `ErrorRecovery` must not drive VCONN, so the
            // 240 ms recovery hold starts once stuck VCONN actually turns off.
            state.runner.disabled_at = Some(fasync::BootInstant::now());
        }
        Ok(())
    }

    /// Enables VCONN sourcing for `orientation` through [`crate::PortController::write_vconn`].
    ///
    /// If enabling fails, performs a best-effort `write_vconn(None)` in case the hardware began
    /// sourcing VCONN before returning an error, marking [`SourceState::Off`] if that recovery cut
    /// succeeds or [`SourceState::Enabled`] if it fails.
    pub(crate) async fn enable_vconn(&mut self, orientation: Orientation) -> Result<()> {
        if self.state().runner.hw.vconn == SourceState::Enabled {
            return Ok(());
        }
        debug_assert_eq!(self.state().machine.vconn_orientation(), Some(orientation));
        if !self.is_role_control_synced() {
            return Err(Error::Driver(anyhow::anyhow!(
                "refusing to source VCONN while ROLE_CONTROL is not synchronized"
            )));
        }
        if self.role_control().is_none_or(|rc| !rc.is_static_rp()) {
            return Err(Error::Driver(anyhow::anyhow!(
                "refusing to source VCONN without static Rp/Rp ROLE_CONTROL"
            )));
        }
        {
            let state = self.state();
            // Mark Enabled before the write so a cancelled turn still cuts this rail on recovery.
            state.runner.hw.vconn = SourceState::Enabled;
            state.runner.was_sourcing_vconn = true;
        }
        if let Err(e) = self.driver.write_vconn(Some(orientation)).await.map_err(Error::Driver) {
            match retry_once!(
                "stop sourcing VCONN after failed enable",
                self.driver.write_vconn(None)
            ) {
                Ok(()) => {
                    let state = self.state();
                    state.runner.hw.vconn = SourceState::Off;
                    state.runner.was_sourcing_vconn = true;
                }
                Err(stop_err) => {
                    log::error!("Failed to stop sourcing VCONN after failed enable: {stop_err:?}");
                    let state = self.state();
                    state.runner.hw.vconn = SourceState::Enabled;
                    state.runner.was_sourcing_vconn = true;
                }
            }
            return Err(e);
        }
        let state = self.state();
        state.runner.hw.vconn = SourceState::Enabled;
        state.runner.was_sourcing_vconn = true;
        Ok(())
    }

    /// Enables or disables VBUS sourcing through [`crate::PortController::write_vbus_source`].
    ///
    /// If enabling fails, performs a best-effort `write_vbus_source(false)` in case the hardware
    /// began sourcing before returning an error, marking [`SourceState::Off`] if that recovery
    /// cut succeeds or [`SourceState::Enabled`] if it fails.
    pub(crate) async fn set_vbus_source(&mut self, enable: bool) -> Result<()> {
        let current = self.state().runner.hw.vbus_source;
        if !enable && current == SourceState::Off {
            return Ok(());
        }
        if enable {
            if self.typec_state() != TypecState::AttachedSrc {
                return Err(Error::Driver(anyhow::anyhow!("VBUS is sourced only in Attached.SRC")));
            }
            if current == SourceState::Enabled {
                return Ok(());
            }
            if !self.is_role_control_synced() {
                return Err(Error::Driver(anyhow::anyhow!(
                    "refusing to source VBUS while ROLE_CONTROL is not synchronized"
                )));
            }
            if self.role_control().is_none_or(|rc| !rc.is_static_rp()) {
                return Err(Error::Driver(anyhow::anyhow!(
                    "refusing to source VBUS without static Rp/Rp ROLE_CONTROL"
                )));
            }
            if !self.state().runner.hw.vbus_sink.matches_confirmed(false) {
                return Err(Error::Driver(anyhow::anyhow!(
                    "refusing to source VBUS while VBUS sink path is not closed"
                )));
            }
            if self.is_vbus_discharge_armed() {
                return Err(Error::Driver(anyhow::anyhow!(
                    "refusing to source VBUS while VBUS discharge is armed"
                )));
            }
            // Mark Enabled before the write so a cancelled turn still cuts this rail on recovery.
            self.state().runner.hw.vbus_source = SourceState::Enabled;
            if let Err(e) = self.driver.write_vbus_source(true).await.map_err(Error::Driver) {
                match retry_once!(
                    "stop sourcing VBUS after failed enable",
                    self.driver.write_vbus_source(false)
                ) {
                    Ok(()) => {
                        let state = self.state();
                        state.runner.hw.vbus_source = SourceState::Off;
                        state.runner.pending_residual_bleed = true;
                    }
                    Err(stop_err) => {
                        log::error!(
                            "Failed to stop sourcing VBUS after failed enable: {stop_err:?}"
                        );
                        self.state().runner.hw.vbus_source = SourceState::Enabled;
                    }
                }
                return Err(e);
            }
            let state = self.state();
            state.runner.hw.vbus_source = SourceState::Enabled;
            state.runner.pending_residual_bleed = false;
            debug_assert!(
                !(state.runner.hw.is_source_enabled()
                    && (state.runner.hw.vbus_discharge.is_enabled()
                        || !state.runner.hw.vbus_sink.matches_confirmed(false)))
            );
            return Ok(());
        }
        if let Err(e) = self.driver.write_vbus_source(false).await.map_err(Error::Driver) {
            let state = self.state();
            // A caller may invoke `sync_initial_state` after an earlier lifecycle call (for
            // example `set_port_type`) already armed discharge or opened the sink path while
            // `vbus_source` was still `Unknown`; only mark sourcing active when neither path is
            // engaged so mutual exclusion holds.
            if state.runner.hw.vbus_source == SourceState::Unknown
                && !state.runner.hw.vbus_discharge.is_enabled()
                && !state.runner.hw.vbus_sink.is_enabled()
            {
                state.runner.hw.vbus_source = SourceState::Enabled;
            }
            return Err(e);
        }
        self.state().runner.hw.vbus_source = SourceState::Off;
        Ok(())
    }

    /// Applies [`crate::PortController::configure_attached`], retrying once on error, and marks
    /// `needs_clear_attached` beforehand so even a partial failure triggers
    /// [`Self::ensure_attached_cleared`] before the next `ROLE_CONTROL` write or `Look4Connection`.
    pub(crate) async fn apply_configure_attached(
        &mut self,
        action: &str,
        role: PowerRole,
        orientation: Orientation,
    ) -> Result<()> {
        self.state().runner.hw.needs_clear_attached = true;
        retry_once!(action, self.driver.configure_attached(role, orientation))
            .map_err(Error::Driver)
    }

    /// Clears controller state set by [`Self::apply_configure_attached`], retrying once on error,
    /// before allowing `ROLE_CONTROL` writes or `Look4Connection`.
    pub(crate) async fn ensure_attached_cleared(&mut self) -> Result<()> {
        if !self.state().runner.hw.needs_clear_attached {
            return Ok(());
        }
        retry_once!("clear attached controller state", self.driver.clear_attached())
            .map_err(Error::Driver)
            .inspect_err(|e| log::error!("Failed to clear attached controller state: {e:?}"))?;
        self.state().runner.hw.needs_clear_attached = false;
        Ok(())
    }

    /// Restarts connection detection with `COMMAND.Look4Connection` once the port is enabled and
    /// unattached, first presenting the `Unattached` sub-state's `ROLE_CONTROL`.
    ///
    /// TCPCI requires this both to start DRP toggling and to restart detection for a fixed role
    /// (TCPCI Rev 2.0 Ver 1.3 §4.4.8 Table 4-27).
    pub(crate) async fn start_look_for_connection(&mut self) -> Result<()> {
        if self.is_disabled() || !self.typec_state().is_unattached() {
            return Ok(());
        }
        // `write_role_control_if_changed` skips writing when `ROLE_CONTROL` is already synced and
        // unchanged, so clear attached state explicitly before `COMMAND.Look4Connection`
        // (TCPCI Rev 2.0 Ver 1.3 Table 4-27 p.68, Figure 4-25 p.95).
        if let Err(e) = self.ensure_attached_cleared().await {
            self.state().runner.hw.role_sync.mark_detection_pending();
            return Err(e);
        }
        let target = self.state().machine.unattached_role_control();
        let res = match self.write_role_control_if_changed(target).await {
            Ok(()) => retry_once!("issue Look4Connection", self.driver.look_for_connection())
                .map_err(Error::Driver)
                .inspect_err(|e| {
                    log::warn!("Failed to issue Look4Connection: {e:?}");
                }),
            Err(e) => {
                log::warn!(
                    "Failed to present Unattached ROLE_CONTROL {target:?} before Look4Connection: {e:?}"
                );
                Err(e)
            }
        };
        if res.is_err() {
            self.state().runner.hw.role_sync.mark_detection_pending();
        } else {
            self.state().clear_detection_pending();
        }
        res
    }

    /// Spawns the `vSafe0V` debounce timer when VBUS discharge is armed in an eligible state and
    /// VBUS is already at `vSafe0V`, or upgrades an already-running `vSafe0V` timer's wake lease
    /// without resetting its countdown.
    pub(crate) async fn maybe_start_vsafe0v_timer(&mut self, context: &str) {
        let wake_lease = self.wake_lease;
        let should_check = {
            let state = self.state();
            if !state.can_disarm_vsafe0v() {
                false
            } else if state.runner.vsafe0v_timer.is_active() {
                let _ = state.runner.vsafe0v_timer.retain_active(wake_lease);
                false
            } else {
                true
            }
        };
        if should_check {
            match self.driver.is_vbus_safe0v().await {
                Ok(true) => self.arm_timer(TimerKind::Vsafe0v),
                Ok(false) => {}
                Err(e) => log::warn!("Failed to read vSafe0V {context}: {e:?}"),
            }
        }
    }

    /// Reads whether residual VBUS discharge should be armed above `vSafe0V` (`was_sourcing`,
    /// `AttachWait.SRC`, or an already-armed discharge across a controller reset).
    pub(crate) async fn should_bleed_residual_vbus(&mut self, context: &str) -> bool {
        !self.driver.is_vbus_safe0v().await.unwrap_or_else(|e| {
            log::warn!("Failed to read vSafe0V {context}; arming discharge: {e:?}");
            false
        })
    }

    /// Classifies VBUS before bleeding residual VBUS in `TryWait.SRC` so live 5 V partner VBUS
    /// (or an unreadable VBUS state) is bounded by `DischargeTimeout` without engaging hardware
    /// discharge.
    async fn classify_try_wait_src_vbus(&mut self, context: &str) -> TryWaitSrcVbus {
        if self.driver.is_vbus_safe0v().await.unwrap_or_else(|e| {
            log::warn!("Failed to read vSafe0V {context}; assuming VBUS is above vSafe0V: {e:?}");
            false
        }) {
            return TryWaitSrcVbus::Safe0v;
        }
        if self.driver.is_vbus_present().await.unwrap_or_else(|e| {
            log::warn!("Failed to read VBUS presence {context}; assuming live VBUS: {e:?}");
            true
        }) {
            TryWaitSrcVbus::PartnerLive
        } else {
            TryWaitSrcVbus::Residual
        }
    }

    /// Classifies VBUS in `TryWait.SRC` and either bleeds sub-`vVBUSPresent` residual VBUS (when
    /// hardware `ROLE_CONTROL` is confirmed static `Rp/Rp`) or disarms/bounds VBUS via
    /// `DischargeTimeout` without clamping live 5 V partner VBUS or unconfirmed-`Rp/Rp` ports.
    pub(crate) async fn reconcile_try_wait_src_vbus(&mut self, context: &str) {
        let allow_arm = {
            let state = self.state();
            state.runner.hw.role_sync.is_role_synced()
                && state.runner.hw.role_control.is_some_and(RoleControl::is_static_rp)
        };
        let vbus = self.classify_try_wait_src_vbus(context).await;
        let discharge = match vbus {
            TryWaitSrcVbus::Safe0v | TryWaitSrcVbus::PartnerLive => {
                self.is_vbus_discharge_armed().then_some(Target::once(false))
            }
            TryWaitSrcVbus::Residual => allow_arm.then_some(Target::once(true)),
        };
        if let Some(discharge) = discharge {
            let _ = self
                .reconcile_hw(DesiredHw { discharge: Some(discharge), ..DesiredHw::default() })
                .await;
        }
        match vbus {
            TryWaitSrcVbus::Safe0v => {}
            TryWaitSrcVbus::Residual => {
                if self.is_vbus_discharge_armed() {
                    self.state().runner.hw.vbus_seen_below_present = true;
                }
                if !allow_arm {
                    self.arm_vsafe0v_bound();
                }
            }
            TryWaitSrcVbus::PartnerLive => {
                self.arm_vsafe0v_bound();
            }
        }
    }

    /// Arms `DischargeTimeout` while `needs_vsafe0v_bound()` holds, replacing any stale disarm
    /// retry timer even when hardware discharge was skipped to protect live partner VBUS.
    fn arm_vsafe0v_bound(&mut self) {
        let state = self.state();
        if !state.machine.needs_vsafe0v_bound() {
            return;
        }
        state.runner.clear_disarm_retry();
        self.arm_timer(TimerKind::DischargeTimeout(DischargeTimeoutKind::Initial));
    }

    /// Disarms VBUS discharge at `vSafe0V` and, if still in `Unattached` (including while
    /// disabled), invokes [`Typec::on_vsafe0v`] with any cancelled timer wake lease or the turn's
    /// lease.
    pub(crate) async fn complete_vsafe0v_discharge(&mut self) -> Result<()> {
        let timer_lease = self.disarm_vbus_discharge().await?;
        if self.state().machine.allows_on_vsafe0v() {
            let turn_lease = self.wake_lease;
            self.notify_vsafe0v(timer_lease.as_ref().or(turn_lease)).await;
        }
        Ok(())
    }

    /// Disarms VBUS discharge, retrying once on a transient bus error, and returns any wake lease
    /// held by a cancelled `vSafe0V` debounce timer.
    pub(crate) async fn disarm_vbus_discharge(&mut self) -> Result<Option<zx::EventPair>> {
        retry_once!("disarm VBUS discharge", self.set_vbus_discharge(false))
    }

    async fn disarm_discharge_on_live_vbus(&mut self, context: &str) {
        let allowed = {
            let state = self.state();
            state.can_disarm_vsafe0v()
                && (state.machine.allows_on_vsafe0v()
                    || state.machine.typec_state() == TypecState::TryWaitSrc)
        };
        if !allowed {
            return;
        }
        if let Err(e) = self.disarm_vbus_discharge().await {
            log::warn!("Failed to disarm VBUS discharge {context}: {e:?}");
        }
        if self.state().machine.typec_state() == TypecState::TryWaitSrc {
            self.arm_vsafe0v_bound();
        }
    }

    /// Updates sub-`vVBUSPresent` tracking while VBUS discharge is armed in `Unattached` without an
    /// active `vSafe0V` timer, and disarms discharge if 5 V partner VBUS is present after VBUS was
    /// observed below `vVBUSPresent` or after a prior disarm failed.
    pub(crate) async fn check_unattached_discharge_live_vbus(
        &mut self,
        vbus_present: Option<bool>,
    ) {
        if !self.state().can_disarm_unattached_discharge() {
            return;
        }
        let present_res = match vbus_present {
            Some(present) => Ok(present),
            None => self.driver.is_vbus_present().await,
        };
        match present_res {
            Ok(false) => {
                let state = self.state();
                if state.can_disarm_unattached_discharge() {
                    state.runner.hw.vbus_seen_below_present = true;
                }
            }
            Ok(true) => {
                let should_disarm = {
                    let state = self.state();
                    state.runner.hw.vbus_seen_below_present
                        || state.runner.hw.vbus_discharge.is_unconfirmed_enabled()
                };
                if should_disarm {
                    self.disarm_discharge_on_live_vbus("on live VBUS in Unattached").await;
                }
            }
            // Keep an already-bounded bleed running across a transient read fault rather than
            // stopping residual discharge on an unreadable bus.
            Err(e) => {
                log::warn!("Failed to read VBUS presence while discharging in Unattached: {e:?}");
            }
        }
    }

    /// Re-issues `write_vbus_discharge(true)` when VBUS bounces back above `vSafe0V` after a
    /// `vSafe0V` dip: TCPCI `ForceDischarge` controllers stop their discharge circuit below
    /// `VBUS_STOP_DISCHARGE_THRESHOLD` (or `vSafe0V`) without clearing
    /// `POWER_CONTROL.ForceDischarge` and require a new `0 -> 1` edge to resume discharging
    /// (TCPCI Rev 2.0 Ver 1.3 §4.4.18.2, §4.4.5.4.3).
    ///
    /// If `is_vbus_present()` sees 5 V partner VBUS after VBUS already dipped to `vSafe0V`,
    /// disarms discharge in `Unattached` or `TryWait.SRC` (re-arming `TryWait.SRC`'s
    /// `DischargeTimeout` bound so level-triggered discharge hardware also removes its load) and
    /// skips re-arming in `AttachWait.SRC`. An `is_vbus_present()` read error assumes live VBUS
    /// and skips re-arming so a Source plugging in concurrently is not clamped.
    pub(crate) async fn rearm_vbus_discharge_after_bounce(&mut self) {
        if !self.state().can_disarm_vsafe0v() {
            return;
        }
        match self.driver.is_vbus_present().await {
            Ok(false) => {
                self.state().runner.hw.vbus_seen_below_present = true;
            }
            Ok(true) => {
                self.disarm_discharge_on_live_vbus("on live VBUS after vSafe0V bounce").await;
                return;
            }
            Err(e) => {
                log::warn!(
                    "Failed to read VBUS presence on vSafe0V bounce; skipping discharge re-arm: {e:?}"
                );
                return;
            }
        }
        // Edge-triggered `ForceDischarge` hardware stops below `vSafe0V`, so hardware discharge is
        // no longer confirmed active until `write_vbus_discharge(true)` runs again.
        self.state().runner.hw.vbus_discharge = PowerPathState::Enabled { confirmed: false };
        if let Err(e) = self.set_vbus_discharge(true).await {
            log::warn!("Failed to re-arm VBUS discharge after vSafe0V bounce: {e:?}");
        }
        if self.is_vbus_discharge_armed() {
            // Keep any existing `discharge_timer` lease without extending an unrelated turn wake
            // lease across a `vSafe0V` bounce if `discharge_timer` already expired.
            self.without_wake_lease()
                .arm_timer(TimerKind::DischargeTimeout(DischargeTimeoutKind::Initial));
        }
    }

    /// Arms or disarms VBUS discharge through [`crate::PortController::write_vbus_discharge`] and
    /// records whether hardware discharge is active, invalidating the cached confirmation on error
    /// and returning any wake lease held by cancelled `vSafe0V` or discharge-timeout timers.
    pub(crate) async fn set_vbus_discharge(
        &mut self,
        armed: bool,
    ) -> Result<Option<zx::EventPair>> {
        if armed && self.is_vbus_source_enabled() {
            return Err(Error::Driver(anyhow::anyhow!(
                "refusing to arm VBUS discharge while sourcing VBUS"
            )));
        }
        if self.state().runner.hw.vbus_discharge.matches_confirmed(armed) {
            return Ok(None);
        }
        let was_enabled = self.state().runner.hw.vbus_discharge.is_enabled();
        let now_armed = match self.driver.write_vbus_discharge(armed).await {
            Ok(true) if !armed => {
                self.state().runner.hw.vbus_discharge =
                    PowerPathState::Enabled { confirmed: false };
                return Err(Error::Driver(anyhow::anyhow!(
                    "write_vbus_discharge(false) reported VBUS discharge still armed"
                )));
            }
            Ok(now_armed) => armed && now_armed,
            Err(e) => {
                let state = self.state();
                // Mark failed writes from an enabled state as unconfirmed enabled for recovery;
                // keep `Unknown` when not previously enabled so `is_vbus_discharge_armed()` stays
                // false.
                state.runner.hw.vbus_discharge = state.runner.hw.vbus_discharge.after_write_error();
                return Err(Error::Driver(e));
            }
        };
        let state = self.state();
        if !now_armed || !was_enabled {
            state.runner.hw.vbus_seen_below_present = false;
        }
        state.runner.hw.vbus_discharge = if now_armed {
            PowerPathState::Enabled { confirmed: true }
        } else {
            PowerPathState::Disabled
        };
        let lease = if !now_armed {
            let discharge_lease = state.runner.discharge_timer.take_wake_lease_and_clear();
            state.take_vsafe0v_lease().or(discharge_lease)
        } else {
            None
        };
        debug_assert!(
            !(state.runner.hw.is_source_enabled() && state.runner.hw.vbus_discharge.is_enabled())
        );
        Ok(lease)
    }

    /// Opens or closes the sink path through [`crate::PortController::write_vbus_sink`] and records
    /// whether a controller-managed sink path is open, marking failed closes from an open state as
    /// unconfirmed enabled so `vbus_sink_enabled` stays `true` and neither direction is skipped on
    /// retry.
    pub(crate) async fn set_vbus_sink(&mut self, enable: bool) -> Result<()> {
        if enable && self.is_vbus_source_enabled() {
            return Err(Error::Driver(anyhow::anyhow!(
                "refusing to open VBUS sink path while sourcing VBUS"
            )));
        }
        if self.state().runner.hw.vbus_sink.matches_confirmed(enable) {
            return Ok(());
        }
        let now_enabled = match self.driver.write_vbus_sink(enable).await {
            Ok(true) if !enable => {
                self.state().runner.hw.vbus_sink = PowerPathState::Enabled { confirmed: false };
                return Err(Error::Driver(anyhow::anyhow!(
                    "write_vbus_sink(false) reported VBUS sink path still enabled"
                )));
            }
            Ok(now_enabled) => enable && now_enabled,
            Err(e) => {
                let state = self.state();
                state.runner.hw.vbus_sink = state.runner.hw.vbus_sink.after_write_error();
                return Err(Error::Driver(e));
            }
        };
        let state = self.state();
        state.runner.hw.vbus_sink = if now_enabled {
            PowerPathState::Enabled { confirmed: true }
        } else {
            PowerPathState::Disabled
        };
        debug_assert!(
            !(state.runner.hw.is_source_enabled() && state.runner.hw.vbus_sink.is_enabled())
        );
        Ok(())
    }

    /// Writes `role_control` through [`crate::PortController::write_role_control`] and records it
    /// once confirmed, leaving any prior cached value intact on error. When resynchronizing an
    /// unsynchronized `Disabled` port with [`RoleControl::FORCE_OPEN`], refreshes `disabled_at` so
    /// `tErrorRecovery` runs from when open terminations were restored.
    pub(crate) async fn commit_role_control(&mut self, role_control: RoleControl) -> Result<()> {
        self.driver.write_role_control(role_control).await.map_err(Error::Driver)?;
        let state = self.state();
        let now = fasync::BootInstant::now();
        let disabled = state.machine.is_disabled();
        let was_unsynced = !state.runner.hw.role_sync.is_role_synced();
        let changed = state.runner.hw.role_control != Some(role_control);
        state.runner.hw.role_control = Some(role_control);
        if changed {
            state.runner.hw.last_role_write_at = Some(now);
        }
        state.runner.hw.role_sync.on_role_written(disabled);
        if disabled && was_unsynced && role_control == RoleControl::FORCE_OPEN {
            state.runner.disabled_at = Some(now);
            if state.runner.enable_hold_timer.is_active() {
                let hold_lease = state.runner.enable_hold_timer.take_wake_lease_and_clear();
                let turn_lease = self.wake_lease;
                self.with_wake_lease(hold_lease.as_ref().or(turn_lease))
                    .arm_timer(TimerKind::EnableHold);
            }
        }
        Ok(())
    }

    /// Refreshes [`HardwareState::role_control`] from hardware without modifying
    /// [`HardwareState::role_sync`].
    pub(crate) async fn handle_refresh_role_control(&mut self) -> Result<()> {
        if let Some(role_control) = self.driver.read_role_control().await.map_err(Error::Driver)? {
            self.state().runner.hw.role_control = Some(role_control);
        }
        Ok(())
    }

    /// Samples the driver VBUS predicate required to qualify an attach in `role` (`is_vbus_safe0v`
    /// for [`PowerRole::Source`], `is_vbus_present` for [`PowerRole::Sink`]).
    pub(crate) async fn is_vbus_ready(&mut self, role: Option<PowerRole>) -> Result<bool> {
        match role {
            Some(PowerRole::Source) => {
                debug_assert!(!self.is_vbus_source_enabled());
                self.driver.is_vbus_safe0v().await.map_err(Error::Driver)
            }
            Some(PowerRole::Sink) => {
                debug_assert!(!self.is_vbus_source_enabled());
                self.driver.is_vbus_present().await.map_err(Error::Driver)
            }
            None => Ok(false),
        }
    }
}
