// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Source VBUS fault/supply-loss teardown, stuck-source self-disable, `AttachWait.SRC` /
//! `TryWait.SRC` `vSafe0V` bounding, and `ErrorRecovery`.

use crate::cc::{PowerRole, RoleControl};
use crate::engine::{CcSampleMode, PortTurn};
use crate::error::{Error, Result};
use crate::port::TypecState;
use crate::power::{DesiredHw, RoleSync, RoleTarget, Target};
use crate::runner::DetectOpts;
use crate::state::{DebounceTimer, DisabledReasonLabel, HoldReason, Machine, VbusAction};
use crate::timer::TimerKind;
use crate::typec::{DisableReason, PortController, Typec};
use fuchsia_async as fasync;

/// Snapshot of an active Source session moved into `AttachWait.SRC` (`Held`) for teardown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HeldSourceSession {
    pub(crate) was_attached: bool,
    pub(crate) was_disconnecting: bool,
}

/// Whether an attached partner existed or must be notified via [`Typec::on_partner_detached`] when
/// self-disabling after a stuck VBUS/VCONN cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StuckSourceDetach {
    /// No attached partner was active.
    NoPartner,
    /// An attached partner was already detached by the caller (e.g. reset recovery).
    AlreadyDetached,
    /// Tear down the attached partner via [`Typec::on_partner_detached`] after `FORCE_OPEN`.
    DetachNow,
}

impl StuckSourceDetach {
    /// Maps whether a partner is currently attached to the corresponding [`Self`] mode.
    pub(crate) const fn from_attached(was_attached: bool) -> Self {
        if was_attached { Self::DetachNow } else { Self::NoPartner }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TeardownPlan {
    DisabledStuckSource,
    Active(HeldSourceSession),
}

/// Why a Source session ends while its partner may still be attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceTeardown {
    /// A VBUS over-current or over-voltage fault; the partner stays held until it is unplugged.
    VbusFault,
    /// The supply VBUS is sourced from went away; the attach may be retried once it returns.
    SupplyLost,
}

/// Why [`PortTurn::enter_error_recovery`] was entered (controls log severity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorRecoveryReason {
    /// VBUS failed to reach `vSafe0V` before `discharge_timeout` / `tBulkDischarge`.
    DischargeTimeout,
    /// Runtime `set_port_type` tore down an incompatible active session.
    PortTypeChange,
    /// Recovery from a controller register reset with `reset_error_recovery` enabled.
    RegisterReset,
    /// Recovery from an aborted turn with `reset_error_recovery` enabled.
    AbortedTurn,
}

impl<T: PortController + Typec> PortTurn<'_, T> {
    /// Cuts a stuck VBUS or VCONN source while the port is `Disabled`, clearing any remaining
    /// attached state and arming residual VBUS discharge + `vSafe0V` monitoring whenever VBUS was
    /// sourcing and stops (even if VCONN stays stuck).
    pub(crate) async fn try_cut_stuck_sources_while_disabled(&mut self, context: &str) -> bool {
        debug_assert!(self.is_disabled());
        let had_vbus = self.is_vbus_source_enabled();
        let cut_ok = self.cut_sourced_power(context).await;
        let _ = self.ensure_attached_cleared().await;
        if had_vbus && !self.is_vbus_source_enabled() {
            self.maybe_start_vsafe0v_timer(context).await;
        }
        cut_ok
    }

    /// Disables the port because VBUS or VCONN it sourced could not be cut (R2.5 §4.5.2.2.9.2). No
    /// state may drive VBUS, but `Disabled` presents high-impedance CC and never looks for a
    /// connection (§4.5.2.2.1.1), and `AttachWait.SRC` may exit to it when VBUS stays up
    /// (§4.5.2.2.8.2). Enters `Disabled(SourceStuck)`, forces `ROLE_CONTROL` open (attempting
    /// `clear_attached` best-effort so a reachable controller clears `AutoDischargeDisconnect`
    /// instead of entering `Connected_Invalid`, while a failing bus still drops `Rp`) before
    /// invoking `on_partner_detached`, closes the sink path, starts `vSafe0V` monitoring if needed,
    /// and reports `DisableReason::SourceStuck` through [`Typec::on_port_disabled`]. The port stays
    /// disabled until `set_enabled(true)`, alerts, or resets stop sourcing.
    pub(crate) async fn disable_while_sourcing(&mut self, detach: StuckSourceDetach) {
        let (detached_partner, notify_detach) = match detach {
            StuckSourceDetach::NoPartner => (false, false),
            StuckSourceDetach::AlreadyDetached => (true, false),
            StuckSourceDetach::DetachNow => (true, true),
        };
        log::error!("VBUS or VCONN sourcing could not be stopped; disabling the port");
        {
            let state = self.state();
            state.machine.telemetry.source_stuck_count += 1;
            state.enter_disabled(DisabledReasonLabel::SourceStuck);
            state.machine.disabled_reason = Some(DisabledReasonLabel::SourceStuck);
            state.reset_connection();
            state.runner.disabled_at = Some(fasync::BootInstant::now());
        }
        let _ = self.force_open_role(true, "while sourcing is stuck").await;
        if notify_detach {
            self.notify_detached().await;
        }
        self.maybe_start_vsafe0v_timer("while sourcing is stuck").await;
        let vbus_source_enabled = self.is_vbus_source_enabled();
        let vconn_enabled = self.is_vconn_enabled();
        self.notify_port_disabled(DisableReason::SourceStuck {
            detached_partner,
            vbus_source_enabled,
            vconn_enabled,
        })
        .await;
    }

    /// Forces `ROLE_CONTROL` open (optionally closing the sink path) and, on failure, marks role
    /// state unsynchronized and increments `disable_failure_count`.
    async fn force_open_role(&mut self, close_sink: bool, context: &str) -> Result<()> {
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: Some(RoleTarget::BeforePower(Target::retry(RoleControl::FORCE_OPEN))),
                sink: close_sink.then_some(Target::retry(false)),
                ..DesiredHw::default()
            })
            .await;
        if let Some(e) = outcome.role_err {
            log::error!("Failed to force CC open {context}: {e:?}");
            let state = self.state();
            state.runner.hw.role_sync = RoleSync::ResetUnsynced;
            state.runner.hw.role_control = None;
            state.machine.telemetry.disable_failure_count += 1;
            return Err(e);
        }
        Ok(())
    }

    /// Bounds an unheld `AttachWait.SRC` or `TryWait.SRC` whose VBUS rose above `vSafe0V` after
    /// entry once `tCCDebounce`, `try_wait_src_debounce`, or `retry_source_attach` sees VBUS not
    /// yet at `vSafe0V`.
    pub(crate) async fn bound_late_source_wait_vbus(&mut self) {
        let (should_bound_late_vbus, in_try_wait_src) = {
            let state = self.state();
            (
                !state.runner.hw.vbus_discharge.is_enabled()
                    && !state.runner.discharge_timer.is_active()
                    && state.machine.needs_vsafe0v_bound(),
                state.machine.typec_state() == TypecState::TryWaitSrc,
            )
        };
        if !should_bound_late_vbus {
            return;
        }
        if in_try_wait_src {
            self.reconcile_try_wait_src_vbus("for late VBUS rise in TryWait.SRC").await;
        } else {
            let _ = self.arm_residual_vbus_discharge("for late VBUS rise in AttachWait.SRC").await;
        }
    }

    /// Qualifies an unheld `AttachWait.SRC` or `TryWait.SRC` waiting on `vSafe0V` after
    /// `handle_discharge_timeout` observed `vSafe0V` directly and disarmed discharge, recovering to
    /// `Unattached` if a status read fails.
    pub(crate) async fn qualify_source_at_discharge_timeout(&mut self) {
        if let Err(e) = self.handle_vbus_change().await {
            let should_recover = {
                let state = self.state();
                let still_waiting =
                    state.machine.vbus_action() == VbusAction::QualifyAttach(PowerRole::Source);
                if still_waiting {
                    log::error!(
                        "Failed to qualify Source attach at vSafe0V after discharge timeout: {e:?}"
                    );
                    state.cancel_debounce();
                }
                still_waiting
            };
            if should_recover {
                self.recover_from_source_qualify_error().await;
            }
        } else {
            self.bound_late_source_wait_vbus().await;
        }
    }

    /// Handles `DischargeTimeout` expiry while `needs_vsafe0v_bound()` holds in `AttachWait.SRC`
    /// or `TryWait.SRC`: exits through `ErrorRecovery` on the first consecutive timeout and holds a
    /// Sink partner (`HoldReason::DischargeTimeout`) until unplug on the second (falling back to
    /// `ErrorRecovery` if CC no longer shows an attachable Sink; R2.5 §4.5.2.2.8.2).
    pub(crate) async fn on_source_wait_vsafe0v_timeout(&mut self) {
        let hold_partner = {
            let state = self.state();
            if !state.machine.needs_vsafe0v_bound() {
                return;
            }
            if state.machine.record_source_vsafe0v_timeout() {
                state.machine.reset_discharge_timeouts();
                if state.machine.has_attachable_source_cc() {
                    let _ = state.hold_source_partner(HoldReason::DischargeTimeout);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if hold_partner {
            log::warn!(
                "VBUS stayed above vSafe0V after ErrorRecovery; holding partner until unplug"
            );
        } else {
            let _ = self.enter_error_recovery(false, ErrorRecoveryReason::DischargeTimeout).await;
        }
    }

    /// Starts `ErrorRecovery` (R2.5 §4.5.2.2.2): removes CC terminations and arms non-blocking
    /// [`TimerKind::ErrorRecovery`] for `tErrorRecovery` before entering `Unattached` (keeping any
    /// active residual VBUS discharge running).
    pub(crate) async fn enter_error_recovery(
        &mut self,
        resample: bool,
        reason: ErrorRecoveryReason,
    ) -> Result<()> {
        let error_recovery = {
            let state = &mut self.port.state;
            if state.machine.is_disabled() {
                return Ok(());
            }
            let error_recovery = state.error_recovery_duration(&self.port.config);
            state.with_machine(Machine::enter_error_recovery);
            state.clear_detection_pending();
            state.cancel_timer();
            state.clear_unarmed_discharge_timer();
            state.runner.error_recovery_resample = resample;
            error_recovery
        };
        match reason {
            ErrorRecoveryReason::DischargeTimeout => {
                log::warn!("Entering ErrorRecovery (discharge timeout)");
            }
            ErrorRecoveryReason::PortTypeChange => {
                log::info!("Entering ErrorRecovery (port type change)");
            }
            ErrorRecoveryReason::RegisterReset => {
                log::info!("Entering ErrorRecovery (register reset)");
            }
            ErrorRecoveryReason::AbortedTurn => {
                log::info!("Entering ErrorRecovery (aborted turn)");
            }
        }
        debug_assert!(!self.state().runner.hw.is_any_source_enabled());
        let role_res = self.force_open_role(false, "for ErrorRecovery").await;
        let finish_res = if error_recovery > zx::BootDuration::ZERO {
            self.arm_timer(TimerKind::ErrorRecovery);
            self.maybe_start_vsafe0v_timer("after entering ErrorRecovery").await;
            Ok(())
        } else {
            self.finish_error_recovery().await
        };
        role_res.and(finish_res)
    }

    /// Completes `ErrorRecovery` once `tErrorRecovery` elapses: enters `Unattached`, restores
    /// terminations, invokes `on_unattached`, and starts connection detection.
    pub(crate) async fn finish_error_recovery(&mut self) -> Result<()> {
        let resample = {
            let state = self.state();
            if !state.with_machine(Machine::exit_error_recovery) {
                return Ok(());
            }
            state.clear_vconn_recovery_hold();
            std::mem::take(&mut state.runner.error_recovery_resample)
        };
        let target = self.state().machine.unattached_role_control();
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: Some(RoleTarget::Unattached(Target::retry(target))),
                ..DesiredHw::default()
            })
            .await;
        if self.state().runner.hw.role_sync.is_role_synced() {
            self.notify_unattached().await;
        }
        let res = if let Some(e) = outcome.role_err {
            self.record_detection_failure(true);
            self.arm_timer(TimerKind::Debounce { allow_recovery: true });
            Err(e)
        } else {
            let opts =
                if resample { DetectOpts::LIFECYCLE } else { DetectOpts::AFTER_ERROR_RECOVERY };
            self.finish_unattached_detection(opts).await
        };
        self.maybe_start_vsafe0v_timer("after ErrorRecovery").await;
        res
    }

    /// Tears down a Source session (`Attached.SRC`, or for a VBUS fault an active/waiting
    /// `AttachWait.SRC`) and holds the partner in `AttachWait.SRC`; outside one, only handles a
    /// stuck source while disabled.
    pub(crate) async fn teardown_source_session(&mut self, cause: SourceTeardown) -> Result<()> {
        let plan = {
            let state = self.state();
            if state.machine.is_disabled() {
                if !state.runner.hw.is_source_enabled() {
                    return Ok(());
                }
                if cause == SourceTeardown::VbusFault {
                    state.machine.telemetry.vbus_fault_count += 1;
                }
                TeardownPlan::DisabledStuckSource
            } else {
                let source_session = match cause {
                    SourceTeardown::VbusFault => state.machine.has_faultable_source_session(),
                    SourceTeardown::SupplyLost => {
                        state.machine.typec_state() == TypecState::AttachedSrc
                    }
                };
                if !source_session {
                    debug_assert!(!state.runner.hw.is_any_source_enabled());
                    return Ok(());
                }
                let telemetry = &mut state.machine.telemetry;
                let reason = match cause {
                    SourceTeardown::VbusFault => {
                        telemetry.vbus_fault_count += 1;
                        HoldReason::VbusFault
                    }
                    SourceTeardown::SupplyLost => {
                        telemetry.source_supply_lost_count += 1;
                        HoldReason::SupplyLost
                    }
                };
                TeardownPlan::Active(state.hold_source_partner(reason))
            }
        };
        let HeldSourceSession { was_attached, was_disconnecting } = match plan {
            TeardownPlan::DisabledStuckSource => {
                log::warn!("{cause:?} while disabled with sourcing stuck; retrying source cut");
                if !self
                    .try_cut_stuck_sources_while_disabled("after stuck source cut while disabled")
                    .await
                {
                    return Err(Error::SourceStuck);
                }
                return Ok(());
            }
            TeardownPlan::Active(session) => session,
        };
        log::warn!("{cause:?}; tearing down the Source session");
        // Cut VCONN and VBUS before detaching and clearing `AutoDischargeDisconnect`
        // (`EnableVconn = 0` -> `DisableSourceVbus` -> `AutoDischargeDisconnect = 0`, TCPCI Rev
        // 2.0 Ver 1.3 Figure 4-25 p.95).
        if !self.cut_source_and_detach_or_disable(was_attached, "after Source teardown").await {
            return Err(Error::SourceStuck);
        }
        // Best-effort: logs and leaves `needs_clear_attached` set so the next role write retries.
        let _ = self.ensure_attached_cleared().await;
        // `hold_source_partner` cancelled an uncommitted `tSRCDisconnect` and restored the
        // committed `cc_status`; re-sample CC now so a genuine unplug exits `Held` to `Unattached`
        // while a brief glitch back to `SRC.Rd` stays held for `reason`.
        if was_disconnecting && !self.is_disabled() {
            self.handle_cc_status(CcSampleMode::Alert).await?;
        }
        if self.state().machine.debounce_timer() == Some(DebounceTimer::BulkDischarge)
            && !self.is_disabled()
        {
            self.arm_timer(TimerKind::Debounce { allow_recovery: false });
        }
        Ok(())
    }

    /// Handles a VCONN overcurrent fault (`FAULT_STATUS` B1, TCPCI Rev 2.0 Ver 1.3 Table 4-24):
    /// counts the fault, turns VCONN off, and clears latched VCONN ownership; by library policy,
    /// leaves VBUS and an `Attached.SRC` connection up (instead of tearing down the session).
    /// Outside active or stuck VCONN sourcing, returns `Ok(())` without recording a fault. If
    /// stopping VCONN fails while enabled, cuts VBUS, detaches, self-disables via
    /// `DisableReason::SourceStuck`, and returns `Err`.
    pub(crate) async fn handle_vconn_fault(&mut self) -> Result<()> {
        let was_disabled = {
            let state = self.state();
            if !state.runner.hw.is_vconn_enabled() {
                return Ok(());
            }
            state.machine.telemetry.vconn_fault_count += 1;
            state.machine.is_disabled()
        };
        log::warn!("VCONN fault; stopping VCONN sourcing");
        if self.ensure_vconn_off().await.is_err() {
            if was_disabled {
                return Err(Error::SourceStuck);
            }
            let was_attached = self.state().detach_and_reset_connection();
            let _ = self.cut_sourced_vbus("after stuck VCONN fault").await;
            self.disable_while_sourcing(StuckSourceDetach::from_attached(was_attached)).await;
            return Err(Error::SourceStuck);
        }
        self.state().with_machine(Machine::clear_attached_vconn);
        if was_disabled {
            let _ = self.ensure_attached_cleared().await;
        }
        Ok(())
    }

    /// Retries a Source attach held in `AttachWait.SRC` (`AttachFailed` or `SupplyLost`).
    pub(crate) async fn retry_source_attach(&mut self) -> Result<()> {
        let Some(prev_reason) = ({
            let state = self.state();
            let prev_reason = state.with_machine(Machine::retry_held_source_attach);
            if prev_reason.is_some() {
                state.cancel_timer();
                let _ = state.cancel_vsafe0v_timer();
            }
            prev_reason
        }) else {
            return Ok(());
        };
        // As on entering `AttachWait.SRC`, load any residual VBUS down to `vSafe0V` within the
        // discharge bound (R2.5 §4.5.2.2.8.1).
        let _ = self.arm_residual_vbus_discharge("on Source attach retry").await;
        let res = self.handle_vbus_change().await;
        if res.is_err() {
            let arm_bulk_discharge = {
                let state = self.state();
                if state.with_machine(|m| m.rehold_waiting_source(prev_reason)) {
                    state.cancel_pending_timers();
                }
                !state.machine.is_disabled()
                    && state.machine.debounce_timer() == Some(DebounceTimer::BulkDischarge)
            };
            if arm_bulk_discharge {
                self.arm_timer(TimerKind::Debounce { allow_recovery: false });
            }
            return res;
        }
        self.bound_late_source_wait_vbus().await;
        Ok(())
    }
}
