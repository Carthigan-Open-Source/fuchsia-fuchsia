// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Source VBUS fault/supply-loss teardown, stuck-source self-disable, `AttachWait.SRC` /
//! `TryWait.SRC` `vSafe0V` bounding, `ErrorRecovery`, and bounded self-disable recovery.

use crate::actor::{BackoffKind, CcSampleMode, PortActor, TimerKind};
use crate::cc::{PowerRole, RoleControl};
use crate::port::TypecState;
use crate::power::{DesiredHw, RoleSync, RoleTarget, Target};
use crate::runner::{DetectOpts, STUCK_VBUS_DISABLED_ERR};
use crate::state::{
    DebounceTimer, DisableOrigin, DisabledReasonLabel, HoldReason, Machine, VbusAction,
};
use crate::typec::{DisableReason, Typec, TypecExt};
use anyhow::Result;
use fuchsia_async as fasync;

/// Snapshot of an active Source session moved into `AttachWait.SRC` (`Held`) for teardown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HeldSourceSession {
    pub(crate) was_attached: bool,
    pub(crate) was_disconnecting: bool,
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

impl<T: Typec> PortActor<'_, T> {
    /// Cuts a stuck VBUS source while the port is `Disabled`, arming residual VBUS discharge +
    /// `vSafe0V` monitoring when cutting succeeds.
    pub(crate) async fn try_cut_stuck_vbus_while_disabled(self, context: &str) -> bool {
        if self.is_vbus_source_enabled() && self.ensure_vbus_source_off().await.is_err() {
            return false;
        }
        let _ = self.arm_residual_vbus_discharge(context).await;
        self.maybe_start_vsafe0v_timer(context).await;
        true
    }

    /// Disables the port because VBUS it sourced could not be cut (R2.5 §4.5.2.2.9.2). No state may
    /// drive VBUS, but `Disabled` presents high-impedance CC and never looks for a connection
    /// (§4.5.2.2.1.1), and `AttachWait.SRC` may exit to it when VBUS stays up (§4.5.2.2.8.2). The
    /// port stays disabled until [`TypecExt::set_enabled`]`(true)` (or opt-in recovery) stops
    /// sourcing. Callers have already detached any partner.
    pub(crate) async fn disable_while_sourcing(self, detached_partner: bool) {
        self.disable_while_sourcing_with_origin(detached_partner, DisableOrigin::VbusSourceStuck)
            .await;
    }

    /// Disables the port with `origin` because VBUS sourcing could not be stopped.
    pub(crate) async fn disable_while_sourcing_with_origin(
        self,
        detached_partner: bool,
        origin: DisableOrigin,
    ) {
        log::error!("VBUS sourcing could not be stopped; disabling the port");
        self.state().machine.telemetry.vbus_source_stuck_count += 1;
        self.enter_disabled_hw(
            DisableReason::VbusSourceStuck { detached_partner },
            origin,
            "while VBUS sourcing is stuck",
        )
        .await;
    }

    /// Forces `ROLE_CONTROL` open (optionally closing the sink path) and, on failure, marks role
    /// state unsynchronized and increments `disable_failure_count`.
    async fn force_open_role(self, close_sink: bool, context: &str) -> Result<()> {
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: Some(RoleTarget::BeforePower(Target::retry(RoleControl::FORCE_OPEN))),
                sink: close_sink.then_some(Target::retry(false)),
                ..DesiredHw::default()
            })
            .await;
        if let Some(e) = outcome.role_err {
            log::error!("Failed to force CC open {context}: {e:?}");
            let mut state = self.state();
            state.runner.hw.role_sync = RoleSync::ResetUnsynced;
            state.runner.hw.role_control = None;
            state.machine.telemetry.disable_failure_count += 1;
            return Err(e);
        }
        Ok(())
    }

    /// Enters `Disabled` with `origin`: cancels pending debounce timers, forces `ROLE_CONTROL`
    /// open (R2.5 §4.5.2.2.1.1), closes the sink path, schedules bounded recovery if configured,
    /// and reports `reason` through [`Typec::on_port_disabled`].
    async fn enter_disabled_hw(self, reason: DisableReason, origin: DisableOrigin, context: &str) {
        {
            let mut state = self.state();
            state.enter_disabled(origin);
            state.machine.disabled_reason = Some(DisabledReasonLabel::VbusSourceStuck);
            state.reset_connection();
            state.runner.disabled_at = Some(fasync::BootInstant::now());
        }
        let _ = self.force_open_role(true, context).await;
        self.maybe_arm_backoff();
        self.on_port_disabled(reason, self.wake_lease).await;
    }

    /// Retries recovering a stuck VBUS source with bounded exponential backoff; when disabled by
    /// [`DisableOrigin::Client`], only retries cutting a stuck VBUS source and keeps the port
    /// `Disabled`.
    pub(crate) async fn handle_self_disable_recovery(self, attempt: u8) {
        let Some(origin) = ({
            let state = self.state();
            state.can_retry_self_disable().then(|| state.machine.disabled_origin()).flatten()
        }) else {
            return;
        };
        match origin {
            DisableOrigin::Client => {
                if !self
                    .try_cut_stuck_vbus_while_disabled("after self-disable recovery VBUS cut")
                    .await
                    && self.is_backoff_exhausted(BackoffKind::SelfDisable)
                {
                    log::error!(
                        "VBUS sourcing remained stuck after {attempt} recovery attempts while disabled"
                    );
                }
            }
            DisableOrigin::VbusSourceStuck => {
                if self.is_vbus_source_enabled()
                    && !self
                        .try_cut_stuck_vbus_while_disabled("after self-disable recovery VBUS cut")
                        .await
                {
                    if self.is_backoff_exhausted(BackoffKind::SelfDisable) {
                        log::error!(
                            "VBUS sourcing remained stuck after {attempt} self-disable recovery attempts"
                        );
                    }
                    return;
                }
                if let Err(e) = self.enable_port_from_recovery().await
                    && self.is_disabled()
                    && self.is_backoff_exhausted(BackoffKind::SelfDisable)
                {
                    log::warn!(
                        "Port remained disabled after {attempt} self-disable recovery attempts: {e:?}"
                    );
                }
            }
        }
    }

    /// Bounds an unheld `AttachWait.SRC` or `TryWait.SRC` whose VBUS rose above `vSafe0V` after
    /// entry once `tCCDebounce`, `try_wait_src_debounce`, or `retry_source_attach` sees VBUS not
    /// yet at `vSafe0V`.
    pub(crate) async fn bound_late_source_wait_vbus(self) {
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
    pub(crate) async fn qualify_source_at_discharge_timeout(self) {
        if let Err(e) = self.handle_vbus_change().await {
            let should_recover = {
                let mut state = self.state();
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
    pub(crate) async fn on_source_wait_vsafe0v_timeout(self) {
        let hold_partner = {
            let mut state = self.state();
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
            let _ = self.enter_error_recovery(false).await;
        }
    }

    /// Starts `ErrorRecovery` (R2.5 §4.5.2.2.2): removes CC terminations and arms non-blocking
    /// [`TimerKind::ErrorRecovery`] for `tErrorRecovery` before entering `Unattached` (keeping any
    /// active residual VBUS discharge running).
    pub(crate) async fn enter_error_recovery(self, resample: bool) -> Result<()> {
        let error_recovery = self.port().config.error_recovery;
        {
            let mut state = self.state();
            if state.machine.is_disabled() {
                return Ok(());
            }
            state.with_machine(Machine::enter_error_recovery);
            state.clear_detection_pending();
            state.cancel_timer();
            state.clear_unarmed_discharge_timer();
            state.runner.error_recovery_resample = resample;
        }
        log::warn!("Entering ErrorRecovery");
        debug_assert!(!self.is_vbus_source_enabled());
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
    pub(crate) async fn finish_error_recovery(self) -> Result<()> {
        let resample = {
            let mut state = self.state();
            if !state.with_machine(Machine::exit_error_recovery) {
                return Ok(());
            }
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
            self.on_unattached().await;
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
    pub(crate) async fn teardown_source_session(self, cause: SourceTeardown) -> Result<()> {
        let plan = {
            let mut state = self.state();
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
                    debug_assert!(!state.runner.hw.is_source_enabled());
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
                log::warn!("{cause:?} while disabled with VBUS sourcing stuck; retrying VBUS cut");
                if !self
                    .try_cut_stuck_vbus_while_disabled("after VBUS source cut while disabled")
                    .await
                {
                    return Err(anyhow::anyhow!(STUCK_VBUS_DISABLED_ERR));
                }
                return Ok(());
            }
            TeardownPlan::Active(session) => session,
        };
        log::warn!("{cause:?}; tearing down the Source session");
        // Cut VBUS first: the fault or the missing supply is on the VBUS being sourced.
        let source_off = self.cut_source_and_detach(was_attached, "after Source teardown").await;
        if !source_off {
            self.disable_while_sourcing(was_attached).await;
            return Err(anyhow::anyhow!(STUCK_VBUS_DISABLED_ERR));
        }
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

    /// Retries a Source attach held in `AttachWait.SRC` (`AttachFailed` or `SupplyLost`).
    pub(crate) async fn retry_source_attach(self) -> Result<()> {
        let Some(prev_reason) = ({
            let mut state = self.state();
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
                let mut state = self.state();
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
