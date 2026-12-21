// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Async transition runner and port state synchronization for [`crate::state::Machine`].

use crate::cc::{CcStatus, PowerRole, RoleControl};
use crate::engine::{CcSampleMode, PortTurn};
use crate::error::{Error, Result};
use crate::port::{
    AttachInfo, DebounceDirection, PortConfig, PortSnapshot, PortType, T_ERROR_RECOVERY_MIN,
    T_ERROR_RECOVERY_VCONN_MIN, TypecConfig, TypecState, TypecStatus,
};
use crate::power::{
    DesiredHw, HardwareState, ReconcileOutcome, RoleTarget, SourceState, VbusClass,
    desired_attach_role,
};
use crate::source::{ErrorRecoveryReason, HeldSourceSession, StuckSourceDetach};
use crate::state::{
    DebounceTimer, DisabledReasonLabel, Effect, Event, HoldReason, Machine, Step, VbusAction,
};
use crate::timer::{DeadlineSlot, EnableStatus, PendingTimer, TimerKind, TimerOutcome};
use crate::typec::{DisableReason, PortController, Typec};
use fuchsia_async as fasync;

/// Step execution policy for [`PortTurn::execute_step`].
#[derive(Clone, Copy)]
struct StepExec {
    /// Whether a bus read error after `tCCDebounce` triggers a recovery `CC_STATUS` resample.
    allow_recovery: bool,
    /// Whether an `Unattached` `ROLE_CONTROL` or `Look4Connection` error is returned to the
    /// caller (`sync_initial_state`) rather than deferred until the next alert or enable.
    propagate_unattached_err: bool,
}

impl StepExec {
    const RUNTIME: Self = Self { allow_recovery: true, propagate_unattached_err: false };
    const INITIAL_SYNC: Self = Self { allow_recovery: true, propagate_unattached_err: true };
}

/// Scope and telemetry policy for [`PortTurn::reconcile_disabled_hw`].
#[derive(Clone, Copy)]
enum DisabledSync {
    /// Resynchronize `ROLE_CONTROL::FORCE_OPEN` without counting `disable_failure_count` or
    /// touching the sink path (used on unrelated alerts).
    RoleOnly,
    /// Resynchronize `FORCE_OPEN` and close any unclosed sink path, counting
    /// `disable_failure_count` on `ROLE_CONTROL` failure (used on `set_enabled(false)`).
    Full,
}

/// Options controlling [`PortTurn::finish_unattached_detection`] and
/// [`PortTurn::sync_unattached_detection`].
#[derive(Clone, Copy)]
pub(crate) struct DetectOpts {
    /// Re-sample `CC_STATUS` around `Look4Connection` to detect an already-present partner.
    resample: bool,
    /// Increment `enable_failure_count` if `ROLE_CONTROL` or `Look4Connection` fails.
    count_failure: bool,
    /// When sampling enters `AttachWait`, allow one `CC_STATUS` resample recovery if `tCCDebounce` fails.
    allow_recovery: bool,
}

impl DetectOpts {
    pub(crate) const LIFECYCLE: Self =
        Self { resample: true, count_failure: true, allow_recovery: true };
    pub(crate) const ALERT_RETRY: Self =
        Self { resample: true, count_failure: false, allow_recovery: true };
    pub(crate) const AFTER_ERROR_RECOVERY: Self =
        Self { resample: false, count_failure: true, allow_recovery: false };
}

struct DisableSourceCut {
    all_off: bool,
    vbus_cut: bool,
}

struct ResetSnapshot {
    was_aborted: bool,
    was_attached: bool,
    source_confirmed_off_before_reset: bool,
    vconn_confirmed_off_before_reset: bool,
    was_sourcing_vconn_before_reset: bool,
    was_sourcing_any: bool,
    needs_residual_bleed: bool,
    had_enable_hold: bool,
    rescued_lease: Option<zx::EventPair>,
    enable_lease: Option<zx::EventPair>,
}

impl<T: PortController + Typec> PortTurn<'_, T> {
    /// Cuts any startup-unknown VCONN or VBUS source, recording `SourceStuck` if stopping
    /// fails while `Disabled` (or self-disabling if enabled).
    async fn ensure_boot_sources_off(&mut self) -> Result<()> {
        let need_vconn = self.state().runner.hw.vconn == SourceState::Unknown
            && self.state().machine.vconn_source;
        let need_vbus = self.state().runner.hw.vbus_source == SourceState::Unknown;
        if !need_vconn && !need_vbus {
            return Ok(());
        }
        let vconn_res = if need_vconn { self.ensure_vconn_off().await } else { Ok(()) };
        let vbus_res = if need_vbus { self.ensure_vbus_source_off().await } else { Ok(()) };
        let res = vconn_res.and(vbus_res);
        if res.is_err() && self.state().runner.hw.is_any_source_enabled() {
            if self.is_disabled() {
                let state = self.state();
                debug_assert!(!state.runner.enable_hold_timer.is_active());
                state.machine.telemetry.source_stuck_count += 1;
                state.machine.relabel_disabled(DisabledReasonLabel::SourceStuck);
            } else {
                self.disable_while_sourcing(StuckSourceDetach::NoPartner).await;
            }
        }
        res
    }

    async fn sample_initial_vbus(&mut self, cc: CcStatus) -> (bool, Option<Error>) {
        let role = self.state().machine.initial_vbus_role(cc);
        match self.is_vbus_ready(role).await {
            Ok(ready) => (ready, None),
            // Fall back to `vbus_ready = false` so a static partner still enters `AttachWait`
            // (`tCCDebounce`) instead of staying stranded in `Unattached`.
            Err(e) => {
                log::warn!(
                    "Failed to read VBUS status during initial sync; debouncing attach: {e:?}"
                );
                (false, Some(e))
            }
        }
    }

    pub(crate) async fn handle_cc_status(&mut self, mode: CcSampleMode) -> Result<()> {
        if mode == CcSampleMode::Alert {
            let state = self.state();
            if state.machine.is_disabled()
                && state.runner.hw.role_synced
                && !state.runner.hw.is_any_source_enabled()
                && !state.runner.hw.needs_clear_attached
            {
                return Ok(());
            }
        }
        let initial_sync = mode == CcSampleMode::InitialSync;
        // Sampled first: `ensure_boot_sources_off` may self-disable the port.
        let was_disabled = self.is_disabled();
        let boot_source_res = self.ensure_boot_sources_off().await;
        if was_disabled {
            if boot_source_res.is_ok()
                && (self.state().runner.hw.is_any_source_enabled()
                    || self.state().runner.hw.needs_clear_attached)
            {
                let _ = self.try_cut_stuck_sources_while_disabled("on disabled CC alert").await;
            }
            if !self.is_role_control_synced() {
                self.reconcile_disabled_hw(DisabledSync::RoleOnly).await?;
            }
            return boot_source_res;
        }
        boot_source_res?;
        debug_assert!(
            (!self.is_vbus_source_enabled()
                || self.state().machine.typec_state().is_sourcing_vbus())
                && (!self.is_vconn_enabled() || self.state().machine.should_source_vconn())
        );
        // Synchronize `ROLE_CONTROL` before `read_cc_status()` so hardware stops decoding against
        // reset/stale terminations, while deferring `Look4Connection` until after `read_cc_status()`
        // so toggling does not wipe an already-resolved partner sample (TCPCI Figure 4-19).
        let synced_unattached = self.sync_unattached_role_control(initial_sync).await?;

        if initial_sync && self.role_control().is_none() {
            self.handle_refresh_role_control().await?;
        }
        let cc = self.driver.read_cc_status().await.map_err(Error::Driver)?;
        let (vbus_ready, vbus_err) =
            if initial_sync { self.sample_initial_vbus(cc).await } else { (false, None) };

        let now = fasync::BootInstant::now().into_zx();
        let (was_unattached, step) = {
            let state = self.state();
            let was_unattached = state.machine.typec_state().is_unattached();
            let allow_immediate_sink_attach = state.runner.hw.may_have_debounced_boot_sink();
            let step = if initial_sync {
                state.transition_initial(cc, vbus_ready, allow_immediate_sink_attach, now)
            } else {
                state.transition(Event::CcChanged(cc), now)
            };
            (was_unattached, step)
        };
        let stayed_unattached = was_unattached
            && matches!(
                step,
                Step::Absorbed
                    | Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, .. }))
            );
        let res = if synced_unattached && stayed_unattached {
            if initial_sync {
                let _ = self.reconcile_unattached_hw(None, None).await;
            }
            let opts =
                DetectOpts { resample: true, count_failure: initial_sync, allow_recovery: true };
            self.finish_unattached_detection(opts).await
        } else {
            let exec = if initial_sync { StepExec::INITIAL_SYNC } else { StepExec::RUNTIME };
            self.execute_step(step, exec).await
        };
        match vbus_err {
            Some(e) => Err(e),
            None => res,
        }
    }

    pub(crate) async fn handle_vbus_change(&mut self) -> Result<()> {
        // Sampled first: `ensure_boot_sources_off` may self-disable the port.
        let was_disabled = self.is_disabled();
        let boot_source_res = self.ensure_boot_sources_off().await;
        if !was_disabled && boot_source_res.is_err() {
            return boot_source_res;
        }
        let action = self.state().machine.vbus_action();
        let res = match action {
            VbusAction::QualifyAttach(role) => self.qualify_vbus_attach(role).await,
            VbusAction::CheckSinkDisconnect => self.check_sink_vbus_loss().await,
            VbusAction::NoTransition => self.poll_unattached_vbus(boot_source_res.is_ok()).await,
        };
        boot_source_res.and(res)
    }

    /// Qualifies a pending `AttachWait.{SNK,SRC}` (`WaitingForVbus`) once its VBUS predicate holds.
    async fn qualify_vbus_attach(&mut self, role: PowerRole) -> Result<()> {
        match self.is_vbus_ready(Some(role)).await {
            Ok(false) => {
                if role == PowerRole::Source && self.state().cancel_vsafe0v_timer() {
                    self.rearm_vbus_discharge_after_bounce().await;
                }
                return Ok(());
            }
            Err(e) => return Err(e),
            Ok(true) => {}
        }

        let cc = self.driver.read_cc_status().await.map_err(Error::Driver)?;
        let now = fasync::BootInstant::now().into_zx();
        let (step, arm_vsafe0v) = {
            let state = self.state();
            let step = state.transition(Event::VbusChanged { cc, vbus_ready: true }, now);
            // If `WaitingForVbus` re-evaluated into `AttachWait.SRC` (e.g. CC pin swap or `Ra/Ra`)
            // while residual VBUS discharge remained armed, `vSafe0V` is already confirmed here.
            let arm_vsafe0v = role == PowerRole::Source
                && step == Step::Advanced(None)
                && state.can_disarm_vsafe0v();
            (step, arm_vsafe0v)
        };
        let res = self.execute_step(step, StepExec::RUNTIME).await;
        if res.is_ok() && arm_vsafe0v {
            self.arm_timer(TimerKind::Vsafe0v);
        }
        res
    }

    /// Detaches an `Attached.SNK` or `DebugAccessory.SNK` session when VBUS falls below
    /// `vSinkDisconnect` (USB Type-C R2.5 §4.5.2.2.5.2, §4.5.2.2.19.2).
    async fn check_sink_vbus_loss(&mut self) -> Result<()> {
        match self.driver.is_vbus_present().await {
            Ok(true) => return Ok(()),
            Err(e) => return Err(Error::Driver(e)),
            Ok(false) => {}
        }

        let (cc, cc_err) = match self.driver.read_cc_status().await {
            Ok(cc) => (cc, None),
            // VBUS loss detaches a Sink whatever CC reads (R2.5 §4.5.2.2.5.2), so an unreadable CC
            // must not keep it attached.
            Err(e) => {
                log::warn!("Failed to read CC status on Sink VBUS loss; detaching: {e:?}");
                (CcStatus::default(), Some(Error::Driver(e)))
            }
        };
        let now = fasync::BootInstant::now().into_zx();
        let step = self.state().transition(Event::VbusChanged { cc, vbus_ready: false }, now);
        let res = self.execute_step(step, StepExec::RUNTIME).await;
        match cc_err {
            Some(e) => Err(e),
            None => res,
        }
    }

    /// Re-synchronizes `ROLE_CONTROL` if a prior register reset failed to rewrite it, closes an
    /// open or unknown sink path in `Unattached` or held `AttachWait.SNK` once live partner VBUS
    /// drops (or retries closing an unconfirmed `Disabled` sink path), retries pending `Unattached`
    /// connection detection, and debounces `vSafe0V` while residual VBUS discharge is armed in
    /// `Unattached`, `Disabled`, or `AttachWait.SRC`.
    async fn poll_unattached_vbus(&mut self, retry_stuck_source: bool) -> Result<()> {
        let mut res = Ok(());
        let mut vbus_present = None;
        let mut vbus_present_failed = false;
        if retry_stuck_source
            && self.is_disabled()
            && (self.state().runner.hw.is_any_source_enabled()
                || self.state().runner.hw.needs_clear_attached)
        {
            let _ = self.try_cut_stuck_sources_while_disabled("on VBUS alert").await;
        }
        if self.state().has_unclosed_disabled_sink() {
            if let Err(e) = self.set_vbus_sink(false).await {
                log::error!("Failed to close VBUS sink path while disabled: {e:?}");
                res = Err(e);
            }
        } else if self.state().has_deferred_open_sink() {
            match self.driver.is_vbus_present().await {
                Ok(false) => {
                    vbus_present = Some(false);
                    if let Err(e) = self.set_vbus_sink(false).await {
                        log::error!("Failed to close VBUS sink path after VBUS loss: {e:?}");
                    }
                }
                Ok(true) => {
                    vbus_present = Some(true);
                }
                Err(e) => {
                    vbus_present_failed = true;
                    log::warn!("Failed to read VBUS presence for deferred sink close: {e:?}");
                    res = Err(Error::Driver(e));
                }
            }
        }

        if self.is_disabled() {
            if !self.is_role_control_synced()
                && let Err(e) = self.reconcile_disabled_hw(DisabledSync::RoleOnly).await
                && res.is_ok()
            {
                res = Err(e);
            }
        } else if self.state().needs_unattached_sync() {
            if let Err(e) = self.sync_unattached_detection(DetectOpts::ALERT_RETRY).await
                && res.is_ok()
            {
                res = Err(e);
            }
            vbus_present = None;
            vbus_present_failed = false;
        }

        let clear_discharge_timeouts = self.typec_state().is_unattached()
            && self.state().machine.has_pending_discharge_timeouts();
        let can_disarm = self.state().can_disarm_vsafe0v();
        if !clear_discharge_timeouts && !can_disarm {
            return res;
        }
        match self.driver.is_vbus_safe0v().await {
            Ok(true) => {
                if clear_discharge_timeouts {
                    self.state().machine.reset_discharge_timeouts();
                }
                if can_disarm {
                    self.state().runner.hw.vbus_seen_below_present = true;
                    self.arm_timer(TimerKind::Vsafe0v);
                }
            }
            Ok(false) => {
                if self.state().cancel_vsafe0v_timer() {
                    if can_disarm {
                        self.rearm_vbus_discharge_after_bounce().await;
                    }
                } else if can_disarm && !vbus_present_failed {
                    self.check_unattached_discharge_live_vbus(vbus_present).await;
                }
            }
            Err(e) => {
                if res.is_ok() {
                    res = Err(Error::Driver(e));
                }
            }
        }
        res
    }

    pub(crate) async fn handle_timer_expired(&mut self, kind: TimerKind) -> Option<TimerOutcome> {
        match kind {
            TimerKind::Debounce { allow_recovery } => {
                self.handle_debounce_expired(allow_recovery).await;
            }
            TimerKind::EnableHold => {
                return Some(TimerOutcome::EnableCompleted(self.finish_enable_port_hold().await));
            }
            TimerKind::ErrorRecovery => {
                let _ = self.finish_error_recovery().await;
            }
            TimerKind::Vsafe0v => self.handle_vsafe0v_expired().await,
            TimerKind::DischargeTimeout => self.handle_discharge_timeout().await,
        }
        None
    }

    async fn handle_debounce_expired(&mut self, allow_recovery: bool) {
        let timer_kind = self.state().machine.debounce_timer();
        if timer_kind == Some(DebounceTimer::BulkDischarge) {
            let _ = self.enter_error_recovery(false, ErrorRecoveryReason::DischargeTimeout).await;
            return;
        }
        let cc = match self.driver.read_cc_status().await {
            Ok(cc) => cc,
            Err(e)
                if matches!(
                    timer_kind,
                    Some(
                        DebounceTimer::CcAttach
                            | DebounceTimer::DrpTry
                            | DebounceTimer::TryCcDebounce { .. }
                            | DebounceTimer::TryWaitSrcDebounce
                    )
                ) =>
            {
                self.handle_attach_debounce_read_error(allow_recovery, "CC", Error::Driver(e))
                    .await;
                return;
            }
            Err(e) if timer_kind == Some(DebounceTimer::RpValueChange) => {
                log::warn!("Failed to read CC status after Sink Rp debounce: {e:?}");
                let step = self.state().settle_rp_debounce_read_error();
                // Settling a Sink `Rp` window only yields `Absorbed`, `Advanced(None)`, or
                // `NotifySinkRp`.
                let _ = self.execute_step(step, StepExec::RUNTIME).await;
                return;
            }
            Err(e) => {
                log::warn!(
                    "Failed to read CC status after disconnect debounce; treating as Open: {e:?}"
                );
                CcStatus::default()
            }
        };

        let (vbus_role, try_snk_vbus_wait) = {
            let check_now = fasync::BootInstant::now().into_zx();
            let state = self.state();
            let vbus_role = state.machine.attach_debounce_vbus_role(cc);
            let try_snk_vbus_wait = vbus_role.is_none()
                && state.runner.hw.role_control.is_some_and(|rc| {
                    rc == RoleControl::STATIC_RD
                        || state.machine.try_snk_single_pin_role() == Some(rc)
                })
                && state.machine.can_extend_try_snk_vbus_wait(cc, check_now);
            (vbus_role, try_snk_vbus_wait)
        };
        let vbus_ready = if try_snk_vbus_wait {
            match self.driver.is_vbus_present().await {
                Ok(present) => present,
                Err(e) => {
                    log::warn!(
                        "Failed to read VBUS presence during Try.SNK; proceeding to TryWait.SRC: {e:?}"
                    );
                    false
                }
            }
        } else {
            match self.is_vbus_ready(vbus_role).await {
                Ok(v) => v,
                Err(e) => {
                    self.handle_attach_debounce_read_error(allow_recovery, "VBUS", e).await;
                    return;
                }
            }
        };
        if vbus_role == Some(PowerRole::Source)
            && !vbus_ready
            && self.state().cancel_vsafe0v_timer()
        {
            self.rearm_vbus_discharge_after_bounce().await;
        }

        let now = fasync::BootInstant::now().into_zx();
        let step = self.state().transition(Event::DebounceExpired { cc, vbus_ready }, now);
        if vbus_role == Some(PowerRole::Source) && !vbus_ready {
            self.bound_late_source_wait_vbus().await;
        }
        // Background timer callbacks log and roll back errors inside `execute_step`.
        let _ = self.execute_step(step, StepExec::RUNTIME).await;
    }

    /// Recovers to `Unattached` after qualifying Source VBUS at discharge timeout failed.
    pub(crate) async fn recover_from_source_qualify_error(&mut self) {
        if self.is_disabled() {
            return;
        }
        debug_assert!(!self.state().runner.hw.is_any_source_enabled());
        self.state().machine.reset_discharge_timeouts();
        let outcome = self.apply_unattached_hw(Some(PowerRole::Source)).await;
        if outcome.role_err.is_some() {
            self.record_detection_failure(true);
            self.state().cancel_timer();
            return;
        }
        if self.is_role_control_synced() {
            self.notify_unattached().await;
        } else {
            self.state().runner.pending_unattached_notify = true;
        }
        let _ = self.finish_unattached_detection(DetectOpts::LIFECYCLE).await;
        self.maybe_start_vsafe0v_timer("after failed Source qualify").await;
    }

    /// Recovers from a transient I2C/SPMI read error at the end of `tCCDebounce` by returning to
    /// `Unattached` (`on_unattached`) and, when `allow_recovery` is `true`, performing at most one
    /// follow-up `read_cc_status()` check so a still-asserted static partner re-enters
    /// `AttachWait`.
    async fn handle_attach_debounce_read_error(
        &mut self,
        allow_recovery: bool,
        what: &str,
        err: Error,
    ) {
        log::error!("Failed to check {what} status after attach debounce: {err:?}");
        self.state().cancel_debounce();
        // Single-shot recovery without follow-up resample recovery when `!allow_recovery`.
        let outcome = self.present_unattached_role(DesiredHw::default()).await;
        if self.is_role_control_synced() {
            self.notify_unattached().await;
        } else {
            self.state().runner.pending_unattached_notify = true;
        }
        if outcome.role_err.is_some() {
            self.record_detection_failure(true);
            self.state().cancel_timer();
            return;
        }
        let opts =
            DetectOpts { resample: allow_recovery, count_failure: true, allow_recovery: false };
        let _ = self.finish_unattached_detection(opts).await;
    }

    pub(crate) fn record_detection_failure(&mut self, count_failure: bool) {
        if count_failure {
            self.state().machine.telemetry.enable_failure_count += 1;
        }
    }

    /// Starts `Unattached` connection detection (`Look4Connection` and optional pre-/post-toggle
    /// `CC_STATUS` re-sampling), returning `Ok(Some(step))` when a still-present partner enters
    /// `AttachWait`.
    async fn run_unattached_detection(
        &mut self,
        resample: bool,
        count_failure: bool,
    ) -> Result<Option<Step>> {
        // Re-sample before `Look4Connection` when `ROLE_CONTROL` has `DRP = 0`: static `DRP = 0`
        // writes present terminations directly (`Apply_Rd` / `Apply_Rp`; TCPCI Rev 2.0 Ver 1.3
        // §4.6 Figure 4-19), whereas `DRP = 1` does not start autonomous toggling until
        // `COMMAND.Look4Connection` (§4.4.5.2 p.52, Table 4-16 p.53, Table 4-27 p.68).
        if resample
            && !self.role_control().is_some_and(|rc| rc.drp)
            && let Some(next) = self.resample_cc_in_unattached().await
        {
            return Ok(Some(next));
        }
        if let Err(e) = self.start_look_for_connection().await {
            self.record_detection_failure(count_failure);
            return Err(e);
        }
        if resample
            && self.role_control().is_some_and(|rc| rc.drp)
            && let Some(next) = self.resample_cc_in_unattached().await
        {
            // Conforming TCPCI hardware reports `Looking4Connection = 1` here until
            // `Alert.CCStatus` (Figure 4-19), while fast-settling or non-TCPCI controllers can
            // surface an already-present partner immediately.
            return Ok(Some(next));
        }
        Ok(None)
    }

    /// Runs [`Self::run_unattached_detection`], advancing into `AttachWait` if a partner matched or
    /// clearing the debounce deadline slot otherwise.
    pub(crate) async fn finish_unattached_detection(&mut self, opts: DetectOpts) -> Result<()> {
        match self.run_unattached_detection(opts.resample, opts.count_failure).await {
            Ok(Some(next)) => {
                self.state().clear_vconn_recovery_hold();
                // Resampling from `Unattached` only enters `AttachWait`, so no partner callback
                // can fail.
                let _ = self
                    .execute_step(
                        next,
                        StepExec {
                            allow_recovery: opts.allow_recovery,
                            propagate_unattached_err: false,
                        },
                    )
                    .await;
                Ok(())
            }
            Ok(None) => {
                self.state().clear_vconn_recovery_hold();
                self.state().cancel_timer();
                Ok(())
            }
            Err(e) => {
                self.state().cancel_timer();
                Err(e)
            }
        }
    }

    /// Synchronizes `Unattached` `ROLE_CONTROL` when `!role_synced`, without issuing
    /// `Look4Connection`, returning `Ok(false)` when disabled, in a session, or already synced.
    async fn sync_unattached_role_control(&mut self, count_failure: bool) -> Result<bool> {
        if !self.state().needs_unattached_sync() {
            return Ok(false);
        }
        let prev_role = self.role_control();
        let target = self.state().machine.unattached_role_control();
        let outcome = self.present_unattached_role(DesiredHw::default()).await;
        if let Some(e) = outcome.role_err {
            self.record_detection_failure(count_failure);
            self.state().cancel_timer();
            return Err(e);
        }
        if std::mem::take(&mut self.state().runner.pending_unattached_notify)
            || prev_role != Some(target)
        {
            self.notify_unattached().await;
        }
        self.state().clear_vconn_recovery_hold();
        Ok(true)
    }

    /// Synchronizes pending `Unattached` `ROLE_CONTROL` and `Look4Connection` when `!role_synced`,
    /// returning `Ok(())` if disabled, in a session, or already synced.
    async fn sync_unattached_detection(&mut self, opts: DetectOpts) -> Result<()> {
        if !self.sync_unattached_role_control(opts.count_failure).await? {
            return Ok(());
        }
        self.finish_unattached_detection(opts).await
    }

    /// Prepares `Unattached` power paths (`sink`, `discharge`) and optional `ROLE_CONTROL`,
    /// preserving any active `vSafe0V` debounce on `Safe0V` and handling `Safe0V -> Gap` bounces.
    async fn reconcile_unattached_hw(
        &mut self,
        detached_from: Option<PowerRole>,
        role: Option<RoleTarget>,
    ) -> ReconcileOutcome {
        debug_assert!(!self.state().runner.hw.is_any_source_enabled());
        let vbus = self.classify_unattached_vbus(detached_from).await;
        let vsafe0v_active = self.state().runner.vsafe0v_timer.is_active();
        let keep_vsafe0v_debounce = vbus == VbusClass::Safe0v && vsafe0v_active;
        let bounce_from_vsafe0v = vsafe0v_active && vbus.arms_discharge();
        let outcome = self
            .reconcile_hw(DesiredHw {
                role,
                sink: vbus.closes_unattached_sink().then_some(false),
                discharge: (!keep_vsafe0v_debounce && !bounce_from_vsafe0v)
                    .then_some(vbus.arms_discharge()),
            })
            .await;
        if !keep_vsafe0v_debounce {
            if self.state().cancel_vsafe0v_timer() && vbus.arms_discharge() {
                self.rearm_vbus_discharge_after_bounce().await;
            }
            self.finish_unattached_power_tracking(detached_from, vbus);
        }
        outcome
    }

    /// Prepares `Unattached` hardware (`ROLE_CONTROL`, sink path, and discharge) after any forced
    /// or natural teardown, leaving `outcome.role_err` for the caller's detection-failure policy.
    pub(crate) async fn apply_unattached_hw(
        &mut self,
        detached_from: Option<PowerRole>,
    ) -> ReconcileOutcome {
        let target = self.state().machine.unattached_role_control();
        let outcome =
            self.reconcile_unattached_hw(detached_from, Some(RoleTarget::Unattached(target))).await;
        if outcome.role_err.is_none() {
            self.state().clear_vconn_recovery_hold();
        }
        outcome
    }

    /// Rewrites `ROLE_CONTROL::FORCE_OPEN` (and optionally closes an unclosed disabled sink path or
    /// clears pending attached controller state once sourcing is off) while disabled.
    async fn reconcile_disabled_hw(&mut self, sync: DisabledSync) -> Result<()> {
        debug_assert!(self.is_disabled());
        let full = matches!(sync, DisabledSync::Full);
        let (needs_role, needs_sink, needs_clear) = {
            let state = self.state();
            (
                !state.runner.hw.role_synced,
                full && state.has_unclosed_disabled_sink(),
                full && !state.runner.hw.is_any_source_enabled()
                    && state.runner.hw.needs_clear_attached,
            )
        };
        if !needs_role && !needs_sink && !needs_clear {
            return Ok(());
        }
        let clear_err = if needs_clear && !needs_role {
            self.ensure_attached_cleared().await.err()
        } else {
            None
        };
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: needs_role.then_some(RoleTarget::Disabled(RoleControl::FORCE_OPEN)),
                sink: needs_sink.then_some(false),
                discharge: None,
            })
            .await;
        if let Some(e) = outcome.role_err {
            log::error!("Failed to resynchronize disabled ROLE_CONTROL: {e:?}");
            if full {
                self.state().machine.telemetry.disable_failure_count += 1;
            }
            return Err(e);
        }
        if let Some(e) = outcome.sink_err {
            return Err(e);
        }
        if let Some(e) = clear_err {
            return Err(e);
        }
        Ok(())
    }

    /// Cuts any sourced VBUS/VCONN and, on success, runs [`Self::notify_detached`] when
    /// `was_attached` is `true`. On failure, self-disables via [`Self::disable_while_sourcing`]
    /// (entering `Disabled` and forcing CC open before `on_partner_detached` and
    /// `on_port_disabled`) and returns `false`.
    pub(crate) async fn cut_source_and_detach_or_disable(
        &mut self,
        was_attached: bool,
        context: &str,
    ) -> bool {
        if !self.cut_sourced_power(context).await {
            self.disable_while_sourcing(StuckSourceDetach::from_attached(was_attached)).await;
            return false;
        }
        if was_attached {
            self.notify_detached().await;
        }
        true
    }

    /// Applies a [`PortType`] change, tearing down a Source session through `ErrorRecovery` when
    /// leaving [`PortType::Drp`]. Fails if updating `ROLE_CONTROL` or `Look4Connection` fails, or
    /// disables the port if VBUS sourcing cannot be stopped.
    pub(crate) async fn handle_set_port_type(&mut self, port_type: PortType) -> Result<()> {
        enum PortTypeChange {
            DeferUntilUnattached,
            RepresentUnattached,
            TearDownSource { was_attached: bool },
        }

        let wake_lease = self.wake_lease;
        let change = {
            let state = self.state();
            let prev = state.machine.port_type;
            let same_role_kind = prev.is_drp() == port_type.is_drp();
            let unattached_synced = state.machine.is_disabled()
                || !state.machine.typec_state().is_unattached()
                || (state.runner.hw.role_synced
                    && state.runner.hw.role_control
                        == Some(state.machine.unattached_role_control()));
            state.with_machine(|m| {
                m.port_type = port_type;
                if prev != port_type {
                    m.clear_try_snk_cooldown();
                    // An `Unattached.SRC` toggle seed was chosen under the old port type; restart
                    // from `Unattached.SNK` when switching between `Sink` and `Drp`.
                    if !same_role_kind {
                        m.set_unattached_seed(PowerRole::Sink);
                    }
                }
            });
            if same_role_kind && unattached_synced {
                return Ok(());
            }
            if state.machine.is_disabled() {
                return Ok(());
            }
            if state.machine.typec_state() == TypecState::ErrorRecovery {
                state.runner.error_recovery_resample = true;
                let retained = state.runner.error_recovery_timer.retain_active(wake_lease);
                debug_assert!(retained, "ErrorRecovery timer must be active when retaining");
                return Ok(());
            }
            match state.machine.session_role() {
                None => PortTypeChange::RepresentUnattached,
                Some(PowerRole::Sink) => PortTypeChange::DeferUntilUnattached,
                Some(PowerRole::Source) => {
                    let was_attached = state.detach_and_reset_connection();
                    PortTypeChange::TearDownSource { was_attached }
                }
            }
        };
        match change {
            PortTypeChange::DeferUntilUnattached => Ok(()),
            PortTypeChange::RepresentUnattached => {
                debug_assert!(!self.state().runner.hw.is_any_source_enabled());
                let outcome = self.present_unattached_role(DesiredHw::default()).await;
                if let Some(e) = outcome.role_err {
                    self.record_detection_failure(true);
                    return Err(e);
                }
                self.notify_unattached().await;
                self.finish_unattached_detection(DetectOpts::LIFECYCLE).await
            }
            PortTypeChange::TearDownSource { was_attached } => {
                if !self.cut_source_and_detach_or_disable(was_attached, "on port type change").await
                {
                    return Err(Error::SourceStuck);
                }
                self.enter_error_recovery(true, ErrorRecoveryReason::PortTypeChange).await
            }
        }
    }

    /// Cuts active or boot-unknown VCONN (via `ensure_vconn_off`, matching `cut_sourced_power`)
    /// and active or boot-unknown Source VBUS (via `ensure_vbus_source_off`, matching
    /// `ensure_boot_sources_off`) before `FORCE_OPEN`.
    async fn stop_sources_for_disable(&mut self) -> DisableSourceCut {
        let was_sourcing_hw = self.is_vbus_source_enabled();
        let vconn_off = self.ensure_vconn_off().await.is_ok();
        let vbus_off = self.ensure_vbus_source_off().await.is_ok();
        DisableSourceCut {
            all_off: vconn_off && vbus_off,
            vbus_cut: was_sourcing_hw && !self.is_vbus_source_enabled(),
        }
    }

    async fn bleed_source_and_detach(&mut self, vbus_cut: bool, was_attached: bool, context: &str) {
        if vbus_cut {
            let _ = self.arm_residual_vbus_discharge(context).await;
        }
        if was_attached {
            self.notify_detached().await;
        }
    }

    async fn handle_failed_force_open(&mut self, err: Error, vbus_cut: bool) -> Error {
        log::error!("Failed to disable the port: {err:?}");
        let (was_attached, enter_unattached) = {
            let state = self.state();
            state.machine.telemetry.disable_failure_count += 1;
            if state.machine.typec_state().is_sourcing_vbus() {
                let disconnecting =
                    state.machine.debounce_timer() == Some(DebounceTimer::SrcDisconnect);
                let was_attached = state.begin_forced_detach();
                debug_assert!(was_attached);
                if disconnecting {
                    state.reset_connection();
                    state.runner.hw.role_synced = false;
                } else {
                    state.hold_detached_source();
                }
                (true, disconnecting)
            } else {
                (false, false)
            }
        };
        let context = if was_attached {
            "after failed Source port disable"
        } else {
            "after failed port disable"
        };
        self.bleed_source_and_detach(vbus_cut, was_attached, context).await;
        if enter_unattached {
            self.notify_unattached().await;
        }
        if !was_attached {
            debug_assert!(!self.is_vbus_source_enabled() && !self.is_vconn_enabled());
        }
        self.maybe_start_vsafe0v_timer(context).await;
        err
    }

    /// Disables the port: stops VCONN and VBUS sourcing first, clears attached controller state
    /// (best-effort if sourcing stayed stuck), forces `ROLE_CONTROL` open, bleeds any residual
    /// Source VBUS, detaches any partner, closes the sink path, and invokes
    /// [`Typec::on_port_disabled`]. If clearing attached state or `FORCE_OPEN` fails, non-Source
    /// sessions keep any cleared attach configuration for the rest of that session and otherwise
    /// stay unchanged unless stopping sourcing failed, while an active Source session bleeds
    /// residual VBUS, detaches to stop external Source VBUS, and holds a steady Sink in
    /// `AttachWait.SRC` (`Held`) or resets an already-disconnecting Source session to `Unattached`
    /// until CC changes or disable is retried.
    pub(crate) async fn disable_port(&mut self) -> Result<()> {
        if self.is_disabled() {
            let try_cut = {
                let state = self.state();
                if state.clear_enable_hold() {
                    state.runner.enable_outcome = Some(Err(Error::EnableCancelled));
                }
                state.runner.hw.is_any_source_enabled()
            };
            let res = if try_cut
                && !self.try_cut_stuck_sources_while_disabled("after disabling the port").await
            {
                self.state().machine.relabel_disabled(DisabledReasonLabel::SourceStuck);
                let _ = self.reconcile_disabled_hw(DisabledSync::Full).await;
                Err(Error::SourceStuck)
            } else {
                self.state().machine.relabel_disabled(DisabledReasonLabel::Requested);
                self.reconcile_disabled_hw(DisabledSync::Full).await
            };
            return res;
        }
        // Stop VCONN and Source VBUS before clearing attached state (`Figure 4-25` p.95); if
        // cutting fails, `disable_while_sourcing` attempts `clear_attached` best-effort before
        // `FORCE_OPEN` so a failed clear does not keep `Rp` presented.
        let cut = self.stop_sources_for_disable().await;
        if !cut.all_off {
            let was_attached = self.state().detach_and_reset_connection();
            if cut.vbus_cut {
                let _ = self.arm_residual_vbus_discharge("after disabling Source session").await;
            }
            self.disable_while_sourcing(StuckSourceDetach::from_attached(was_attached)).await;
            return Err(Error::SourceStuck);
        }
        let force_open_res = match self.ensure_attached_cleared().await {
            Ok(()) => self.commit_role_control(RoleControl::FORCE_OPEN).await,
            Err(e) => Err(e),
        };
        if let Err(e) = force_open_res {
            return Err(self.handle_failed_force_open(e, cut.vbus_cut).await);
        }
        // Evaluated before transitioning to `Disabled`, while `allows_vsafe0v_disarm()` and
        // `is_sourcing_vbus()` still describe the session just ended.
        let (was_attached, was_sourcing, disarm_failed_in_sink_session) = {
            let state = self.state();
            debug_assert!(!state.runner.hw.is_any_source_enabled());
            let was_sourcing = cut.vbus_cut || state.machine.typec_state().is_sourcing_vbus();
            let disarm_failed_in_sink_session =
                state.runner.hw.vbus_discharge.is_unconfirmed_enabled()
                    && !state.machine.allows_vsafe0v_disarm()
                    && !was_sourcing;
            let was_attached = state.begin_forced_detach();
            state.enter_disabled(DisabledReasonLabel::Requested);
            state.reset_connection();
            state.runner.disabled_at = Some(fasync::BootInstant::now());
            (was_attached, was_sourcing, disarm_failed_in_sink_session)
        };
        // Bleed any residual VBUS from a stopped Source session before partner detach callbacks
        // (R2.5 §4.5.2.2.9.2).
        self.bleed_source_and_detach(cut.vbus_cut, was_attached, "after disabling Source session")
            .await;
        // Close the sink path before updating discharge: CC is open (`> zOPEN`, R2.5 §4.5.2.2.1),
        // so `COMMAND.DisableSinkVbus` (`0x44`, TCPCI Table 4-27) safely cuts the sink path while
        // non-Source sessions only retry a stuck disarm fault without clamping live partner VBUS.
        let outcome = self
            .reconcile_hw(DesiredHw {
                sink: Some(false),
                discharge: (!was_sourcing && disarm_failed_in_sink_session).then_some(false),
                ..DesiredHw::default()
            })
            .await;
        self.maybe_start_vsafe0v_timer("after disabling the port").await;
        self.notify_port_disabled(DisableReason::Requested { detached_partner: was_attached })
            .await;
        outcome.sink_err.map_or(Ok(()), Err)
    }

    /// Stops any unknown boot or stuck VBUS/VCONN source during port enable, bleeding residual
    /// voltage if a known source was cut and recording `enable_failure_count` on error.
    async fn stop_stuck_sources_for_enable(&mut self) -> Result<()> {
        if let Err(err) = self.ensure_boot_sources_off().await {
            self.state().machine.telemetry.enable_failure_count += 1;
            return Err(err);
        }
        if !self.state().runner.hw.is_any_source_enabled() {
            return Ok(());
        }
        if !self.try_cut_stuck_sources_while_disabled("after stopping sources on port enable").await
        {
            let state = self.state();
            state.machine.telemetry.enable_failure_count += 1;
            state.machine.relabel_disabled(DisabledReasonLabel::SourceStuck);
            return Err(Error::SourceStuck);
        }
        Ok(())
    }

    /// Re-enables the port by restoring the [`PortType`]'s `ROLE_CONTROL`.
    ///
    /// Keeps CC open for any remaining `tErrorRecovery` (R2.5 §4.5.2.2.1) via a non-blocking
    /// [`TimerKind::EnableHold`] timer so `disable_port`, `recover_from_reset`, VBUS alerts, and
    /// discharge timeouts run without waiting behind the hold.
    pub(crate) async fn enable_port(&mut self) -> Result<EnableStatus> {
        if !self.is_disabled() {
            let res = if self.state().needs_unattached_sync() {
                let boot_res = self.ensure_boot_sources_off().await;
                let res = match boot_res {
                    Ok(()) => self.sync_unattached_detection(DetectOpts::LIFECYCLE).await,
                    Err(err) => {
                        self.state().machine.telemetry.enable_failure_count += 1;
                        Err(err)
                    }
                };
                self.maybe_start_vsafe0v_timer("after syncing port enable").await;
                res
            } else {
                Ok(())
            };
            return res.map(|()| EnableStatus::Complete);
        }

        // Stop any boot-unknown or stuck VBUS/VCONN source before entering `EnableHold`: a Disabled
        // port shall not drive VBUS (R2.5 §4.5.2.2.1.1, p.179) or VCONN, whereas `tErrorRecovery`
        // gates only re-presenting CC terminations.
        self.stop_stuck_sources_for_enable().await?;
        let wake_lease = self.wake_lease;
        let (was_holding, rescued) = {
            let config = &self.port.config;
            let state = &mut self.port.state;
            if let Some(timer) = state.runner.enable_hold_timer.deadline_info() {
                if timer.deadline > fasync::BootInstant::now() {
                    let _ = state.runner.enable_hold_timer.retain_active(wake_lease);
                    return Ok(EnableStatus::Holding);
                }
                (true, state.runner.enable_hold_timer.take_wake_lease_and_clear())
            } else if let Some(hold_until) =
                state.runner.disabled_at.map(|at| at + state.error_recovery_duration(config))
                && hold_until > fasync::BootInstant::now()
            {
                self.arm_timer(TimerKind::EnableHold);
                return Ok(EnableStatus::Holding);
            } else {
                (false, None)
            }
        };

        let mut turn = self.with_wake_lease(wake_lease.or(rescued.as_ref()));
        let res = if was_holding {
            turn.finish_enable_port_hold().await
        } else {
            turn.finish_enable_port().await
        };
        res.map(|()| EnableStatus::Complete)
    }

    async fn finish_enable_port_hold(&mut self) -> Result<()> {
        // `enable_hold_timer` was just cleared by `run_timer`, so `abort_turn` can no longer detect
        // the hold if this future is dropped mid-await; pre-seed `TurnAborted` for
        // `reconcile_enable_waiters`.
        self.state().runner.enable_outcome = Some(Err(Error::TurnAborted));
        let res = self.finish_enable_port().await;
        self.state().runner.enable_outcome =
            Some(res.as_ref().map(|&()| ()).map_err(Error::clone_error));
        res
    }

    async fn finish_enable_port(&mut self) -> Result<()> {
        if !self.is_disabled() {
            debug_assert!(
                (!self.is_vbus_source_enabled()
                    || self.state().machine.typec_state().is_sourcing_vbus())
                    && (!self.is_vconn_enabled() || self.state().machine.should_source_vconn())
            );
            return Ok(());
        }
        // `enable_port` cuts any stuck VBUS or VCONN source before entering `EnableHold`; keep
        // this fallback so a port never restores CC terminations while still sourcing power.
        self.stop_stuck_sources_for_enable().await?;
        self.notify_port_enabling().await;
        // Read `target` while `is_disabled()` stays `true` until hardware accepts the restored
        // terminations (`finish_unattached_detection` re-samples `CC_STATUS` afterwards).
        let target = self.state().machine.unattached_role_control();
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: Some(RoleTarget::Unattached(target)),
                ..DesiredHw::default()
            })
            .await;
        if let Some(e) = outcome.role_err {
            log::error!("Failed to enable the port: {e:?}");
            {
                let state = self.state();
                state.runner.hw.role_synced = false;
                state.machine.telemetry.enable_failure_count += 1;
                state.machine.relabel_disabled(DisabledReasonLabel::EnableFailed);
            }
            self.maybe_start_vsafe0v_timer("after failed port enable").await;
            self.notify_port_disabled(DisableReason::EnableFailed).await;
            return Err(e);
        }
        {
            let state = self.state();
            state.exit_disabled();
            state.runner.disabled_at = None;
            state.clear_vconn_recovery_hold();
        }
        // Keep an already-armed residual VBUS bleed active across `Unattached` / `AttachWait.SRC`
        // so a Sink partner re-attaches without waiting on passive decay (`AttachWait.SNK`
        // disarms if a Source partner is present); when not armed, bring an `Unknown` cache in
        // sync as `Disabled`.
        if !self.is_vbus_discharge_armed()
            && let Err(e) = self.disarm_vbus_discharge().await
        {
            log::warn!("Failed to confirm VBUS discharge disarmed on port re-enable: {e:?}");
        }
        self.notify_unattached().await;
        let look_res = self.finish_unattached_detection(DetectOpts::LIFECYCLE).await;
        self.maybe_start_vsafe0v_timer("after enabling the port").await;
        look_res
    }

    fn confirm_sources_off_after_reset(&mut self, snap: &ResetSnapshot) -> (bool, bool) {
        let mut vbus_off = self.state().runner.hw.is_source_confirmed_off();
        if !vbus_off && snap.source_confirmed_off_before_reset {
            log::warn!(
                "Failed to confirm VBUS sourcing off after register reset; \
                 keeping confirmed-off state"
            );
            self.state().runner.hw.vbus_source = SourceState::Off;
            vbus_off = true;
        }
        let mut vconn_off =
            !self.state().machine.vconn_source || self.state().runner.hw.is_vconn_confirmed_off();
        if snap.vconn_confirmed_off_before_reset {
            let state = self.state();
            if !vconn_off {
                log::warn!(
                    "Failed to confirm VCONN sourcing off after register reset; \
                     keeping confirmed-off state"
                );
                state.runner.hw.vconn = SourceState::Off;
                vconn_off = true;
            }
            state.runner.was_sourcing_vconn = snap.was_sourcing_vconn_before_reset;
        }
        (vbus_off, vconn_off)
    }

    fn record_reset_recovery(&mut self, res: &Result<()>, was_aborted: bool, what: &str) {
        match res {
            Err(e) => log::error!("Failed to {what} after a register reset: {e:?}"),
            Ok(()) if !was_aborted => self.state().machine.telemetry.reset_recovery_count += 1,
            Ok(()) => {}
        }
    }

    async fn restore_disabled_after_reset(
        &mut self,
        snap: &ResetSnapshot,
        discharge: bool,
        source_off: bool,
    ) -> Result<()> {
        debug_assert!(snap.was_aborted || !self.state().runner.hw.needs_clear_attached);
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: Some(RoleTarget::Disabled(RoleControl::FORCE_OPEN)),
                sink: Some(false),
                discharge: Some(discharge),
            })
            .await;
        if discharge {
            self.state().runner.pending_residual_bleed = false;
        }
        {
            let state = &mut self.port.state;
            // The reset briefly presented the controller's power-on default terminations (TCPCI
            // Table 4-17) even if rewriting `FORCE_OPEN` failed, so refresh the `tErrorRecovery`
            // hold unconditionally while disabled.
            state.runner.disabled_at = Some(fasync::BootInstant::now());
            // `enable_port` cuts any stuck source before entering `EnableHold`, so
            // `had_enable_hold` implies `source_off`.
            debug_assert!(source_off || !snap.had_enable_hold);
            if let Some(ref e) = outcome.role_err {
                log::error!(
                    "Failed to rewrite ROLE_CONTROL {:?} after a register reset: {e:?}",
                    RoleControl::FORCE_OPEN
                );
                state.machine.telemetry.disable_failure_count += 1;
            } else if source_off && !snap.was_aborted {
                state.machine.telemetry.reset_recovery_count += 1;
            }
        }
        if snap.had_enable_hold {
            self.state().runner.enable_outcome = None;
            let turn_lease = self.wake_lease;
            self.with_wake_lease(snap.enable_lease.as_ref().or(turn_lease))
                .arm_timer(TimerKind::EnableHold);
        }
        outcome.role_err.or(outcome.sink_err).map_or(Ok(()), Err)
    }

    async fn restore_via_error_recovery(
        &mut self,
        was_aborted: bool,
        discharge: bool,
    ) -> Result<()> {
        let _ = self
            .reconcile_hw(DesiredHw { discharge: Some(discharge), ..DesiredHw::default() })
            .await;
        if discharge {
            self.state().runner.pending_residual_bleed = false;
        }
        let reason = if was_aborted {
            ErrorRecoveryReason::AbortedTurn
        } else {
            ErrorRecoveryReason::RegisterReset
        };
        let recovery_res = self.enter_error_recovery(true, reason).await;
        self.record_reset_recovery(&recovery_res, was_aborted, "enter ErrorRecovery");
        recovery_res
    }

    async fn restore_unattached_after_reset(
        &mut self,
        was_aborted: bool,
        discharge: bool,
    ) -> Result<()> {
        let outcome = self
            .present_unattached_role(DesiredHw {
                discharge: Some(discharge),
                ..DesiredHw::default()
            })
            .await;
        if discharge {
            self.state().runner.pending_residual_bleed = false;
        }
        if let Some(e) = outcome.role_err {
            self.record_detection_failure(true);
            self.state().cancel_timer();
            log::error!("Failed to restore Unattached after a register reset: {e:?}");
            return Err(e);
        }
        self.notify_unattached().await;
        let recovery_res = self.finish_unattached_detection(DetectOpts::LIFECYCLE).await;
        self.record_reset_recovery(&recovery_res, was_aborted, "restore Unattached");
        recovery_res
    }

    /// Restores the port after a controller register reset returned its registers to defaults.
    pub(crate) async fn recover_from_reset(&mut self) -> Result<()> {
        let orig_lease = self.wake_lease;
        let snap = self.state().begin_reset_recovery();
        let mut turn = self.with_wake_lease(orig_lease.or(snap.rescued_lease.as_ref()));
        if snap.was_aborted {
            log::warn!("Recovering from an aborted TypecPort turn");
        } else {
            log::warn!("Recovering from a port controller register reset");
        }
        // Cut any VCONN/VBUS source before partner teardown or `on_port_reset` (typically
        // controlled by an external regulator unaffected by the controller reset), and retry after
        // `on_port_reset` if the cut depended on controller registers restored by the hook.
        let _ = turn.ensure_vconn_off().await;
        let _ = turn.ensure_vbus_source_off().await;
        if snap.was_attached {
            turn.notify_detached().await;
        }
        // Let the driver restore cleared controller configuration (such as fault clears or bus
        // enables) before writing power-path or `ROLE_CONTROL` registers.
        turn.notify_port_reset().await;
        // Retry for external VCONN switches unaffected by the TCPC register reset.
        let _ = turn.ensure_vconn_off().await;
        if !turn.state().runner.hw.is_source_confirmed_off() {
            let _ = turn.ensure_vbus_source_off().await;
        }
        let (vbus_off, vconn_off) = turn.confirm_sources_off_after_reset(&snap);
        let source_off = vbus_off && vconn_off;
        if !source_off && !turn.is_disabled() {
            if vbus_off && snap.needs_residual_bleed {
                let _ = turn.arm_residual_vbus_discharge("after a register reset").await;
            }
            turn.disable_while_sourcing(if snap.was_attached {
                StuckSourceDetach::AlreadyDetached
            } else {
                StuckSourceDetach::NoPartner
            })
            .await;
            return Err(Error::SourceStuck);
        }
        if !source_off && turn.is_disabled() {
            let state = turn.state();
            if !snap.was_sourcing_any {
                state.machine.telemetry.source_stuck_count += 1;
            }
            state.machine.relabel_disabled(DisabledReasonLabel::SourceStuck);
        }
        let rearm_discharge = vbus_off && snap.needs_residual_bleed;
        let bleed = rearm_discharge && !turn.sample_vbus_safe0v("after a register reset").await;
        if vbus_off && !bleed {
            turn.state().runner.pending_residual_bleed = false;
        }
        let res = if turn.is_disabled() {
            // Disabled forces `FORCE_OPEN` and closes the sink path before restoring/disarming
            // discharge; enabled updates discharge first and either pulses `ErrorRecovery` (when
            // `reset_error_recovery` is enabled) or writes `PortType`'s `ROLE_CONTROL` directly so
            // fixed-`Rd` and bus-powered ports can recover cleanly.
            turn.restore_disabled_after_reset(&snap, bleed, source_off).await
        } else if turn.port.config.reset_error_recovery {
            turn.restore_via_error_recovery(snap.was_aborted, bleed).await
        } else {
            turn.restore_unattached_after_reset(snap.was_aborted, bleed).await
        };
        turn.maybe_start_vsafe0v_timer("after a register reset").await;
        if res.is_ok() && !source_off {
            return Err(Error::SourceStuck);
        }
        res
    }

    async fn handle_vsafe0v_expired(&mut self) {
        match self.driver.is_vbus_safe0v().await {
            Ok(true) => {
                if self.state().can_disarm_vsafe0v()
                    && let Err(e) = self.complete_vsafe0v_discharge().await
                {
                    log::error!("Failed to disarm VBUS discharge at vSafe0V: {e:?}");
                }
            }
            Ok(false) => {
                log::debug!("Transient vSafe0V detected; VBUS rose above vSafe0V during debounce");
                self.rearm_vbus_discharge_after_bounce().await;
            }
            Err(e) => {
                log::error!("Failed to re-verify vSafe0V after debounce: {e:?}");
            }
        }
    }

    /// Ends a VBUS discharge that has not reached `vSafe0V` within `discharge_timeout`; in
    /// `AttachWait.SRC` or `TryWait.SRC`, exits through `ErrorRecovery` once and holds a Sink
    /// partner (`HoldReason::DischargeTimeout`) on a second consecutive timeout (or resets via
    /// `ErrorRecovery` if no attachable Sink remains; R2.5 §4.5.2.2.8.2).
    async fn handle_discharge_timeout(&mut self) {
        if !self.state().machine.allows_vsafe0v_disarm() {
            if self.state().runner.hw.vbus_discharge.is_enabled()
                && let Err(e) = self.disarm_vbus_discharge().await
            {
                log::error!("Failed to stop VBUS discharge after leaving discharge wait: {e:?}");
            }
            return;
        }
        match self.driver.is_vbus_safe0v().await {
            Ok(true) => {
                // VBUS reached `vSafe0V` without a completed `vSafe0V` debounce, so finish discharge
                // as the `vSafe0V` debounce would while forwarding any wake lease held across
                // discharge, and qualify any unheld `AttachWait.SRC` waiting on `vSafe0V`.
                let disarm_ok = if self.state().runner.hw.vbus_discharge.is_enabled() {
                    match self.complete_vsafe0v_discharge().await {
                        Ok(()) => true,
                        Err(e) => {
                            log::error!("Failed to disarm VBUS discharge at vSafe0V: {e:?}");
                            false
                        }
                    }
                } else {
                    true
                };
                if disarm_ok
                    && self.state().machine.vbus_action()
                        == VbusAction::QualifyAttach(PowerRole::Source)
                {
                    self.qualify_source_at_discharge_timeout().await;
                }
                return;
            }
            Ok(false) => {
                self.state().cancel_vsafe0v_timer();
            }
            Err(e) => {
                log::warn!(
                    "Failed to read vSafe0V on discharge timeout; stopping discharge: {e:?}"
                );
            }
        }
        let (is_armed, needs_bound) = {
            let state = self.state();
            (state.runner.hw.vbus_discharge.is_enabled(), state.machine.needs_vsafe0v_bound())
        };
        if !is_armed && !needs_bound {
            return;
        }
        if is_armed {
            log::warn!(
                "VBUS did not reach vSafe0V within the discharge timeout; stopping VBUS discharge"
            );
            if let Err(e) = self.disarm_vbus_discharge().await {
                log::error!("Failed to stop VBUS discharge after the discharge timeout: {e:?}");
                if !needs_bound {
                    return;
                }
            }
        } else {
            log::warn!("VBUS did not reach vSafe0V within the discharge timeout");
        }
        self.state().machine.telemetry.discharge_timeout_count += 1;
        if needs_bound {
            self.on_source_wait_vsafe0v_timeout().await;
        }
    }

    /// Re-samples `CC_STATUS` once after `Unattached` handling so a partner still presenting its
    /// termination re-enters `AttachWait`.
    async fn resample_cc_in_unattached(&mut self) -> Option<Step> {
        let settle_until = {
            let settle = self.port.config.role_control_settle;
            let state = &self.port.state;
            if state.machine.is_disabled() {
                return None;
            }
            let is_static_role = state.runner.hw.role_control.is_some_and(|rc| !rc.drp);
            if is_static_role && settle > zx::BootDuration::ZERO {
                state.runner.hw.last_role_write_at.map(|t| t + settle)
            } else {
                None
            }
        };
        if let Some(until) = settle_until
            && until > fasync::BootInstant::now()
        {
            fasync::Timer::new(until).await;
        }
        self.state().runner.hw.last_role_write_at = None;
        match self.driver.read_cc_status().await {
            Ok(cc) => {
                let now = fasync::BootInstant::now().into_zx();
                let step = self.state().transition(Event::CcChanged(cc), now);
                // `Unattached` handling already ran; only follow up when a partner entered
                // `AttachWait`.
                (!matches!(
                    step,
                    Step::Absorbed | Step::Advanced(Some(Effect::EnterUnattached { .. }))
                ))
                .then_some(step)
            }
            Err(e) => {
                log::warn!("Failed to re-sample CC status in Unattached: {e:?}");
                None
            }
        }
    }

    /// Applies the hardware side effects of entering `AttachWait.{SNK,SRC}` via
    /// [`Self::reconcile_hw`].
    async fn enter_attach_wait(&mut self, role: PowerRole) {
        debug_assert!(!self.state().runner.hw.is_any_source_enabled());
        let (sink, discharge, desired_role, bounce_from_vsafe0v) = if role == PowerRole::Source {
            // Apply a discharge load when entering `AttachWait.SRC` above `vSafe0V` so residual
            // VBUS reaches `vSafe0V` within `tVsafe0V` (USB Type-C R2.5 §4.5.2.2.8.1).
            let bleed = !self.sample_vbus_safe0v("on AttachWait.SRC").await;
            let bounce_from_vsafe0v = bleed && self.state().runner.vsafe0v_timer.is_active();
            let state = self.state();
            (
                Some(false),
                (bleed && !bounce_from_vsafe0v).then_some(true),
                state.runner.hw.attach_wait_role_fix(role),
                bounce_from_vsafe0v,
            )
        } else {
            // `AttachWait.SNK` skips `COMMAND.DisableSinkVbus` (`0x44`), which also discharges
            // VBUS to `vSafe0V` (TCPCI Rev 2.0 Ver 1.3 §4.4.8 Table 4-27), so re-detection never
            // discharges a still-present Source partner's VBUS, and disarms discharge so it never
            // clamps partner VBUS.
            let state = self.state();
            (None, Some(false), state.runner.hw.attach_wait_role_fix(role), false)
        };
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: desired_role.map(RoleTarget::BeforePower),
                sink,
                discharge,
            })
            .await;
        if bounce_from_vsafe0v && self.state().cancel_vsafe0v_timer() {
            self.rearm_vbus_discharge_after_bounce().await;
            // Keep the CC alert's wake lease across `AttachWait.SRC`'s `DischargeTimeout` bound
            // (matching non-bounce `reconcile_hw` entry).
            self.arm_vsafe0v_bound();
        }
        if let Some(e) = outcome.role_err {
            log::debug!("Deferring {role:?} ROLE_CONTROL fix from AttachWait to attach: {e:?}");
        }
    }

    /// Commits hardware VBUS routing and `ROLE_CONTROL`, and invokes [`Typec::on_partner_attached`],
    /// holding the partner (and cutting any VBUS this port began sourcing) if any required step
    /// fails.
    async fn attach_partner(&mut self, role: PowerRole) -> Result<()> {
        let desired_role = desired_attach_role(self.state(), role);
        let mut configured_attached = false;
        let res = async {
            debug_assert!(
                role != PowerRole::Sink || !self.state().runner.hw.is_any_source_enabled()
            );
            // A cold-boot attach or an `AttachWait` whose `ROLE_CONTROL` write failed may still
            // have `DRP = 1`: commit `DRP = 0` before touching `POWER_CONTROL` (TCPCI Figure 4-19)
            // or attaching (`Attached.SRC` must fail rather than source 5 V while toggling), close
            // or open the sink path and disarm any active discharge, then configure attached
            // controller state. Source configures before enabling VCONN and VBUS (TCPCI Figure
            // 4-24) and aborts on failure; Sink intentionally opens the sink path in `reconcile_hw`
            // before `configure_attached` (differing from Figure 4-24) so a dead-battery / live
            // charging path is prioritized and logs-and-continues on optional attach-config error.
            match role {
                PowerRole::Source => {
                    self.reconcile_hw_strict(DesiredHw {
                        role: desired_role.map(RoleTarget::BeforePower),
                        sink: Some(false),
                        discharge: Some(false),
                    })
                    .await?;
                    // Clear any cold-boot or previously failed `clear_attached` state even when
                    // `desired_role` is `None` (static `Rp/Rp`), before configuring attached state.
                    self.ensure_attached_cleared().await?;
                    let orientation = self.orientation().ok_or_else(|| {
                        Error::Driver(anyhow::anyhow!(
                            "Attached.SRC requires resolved CC orientation before configure_attached"
                        ))
                    })?;
                    configured_attached = true;
                    self.apply_configure_attached(PowerRole::Source, orientation).await?;
                    // Enable VCONN before VBUS (R2.5 Table 4-32 Note 1, TCPCI Figure 4-24).
                    let vconn_orientation = self.state().machine.vconn_orientation();
                    if let Some(orientation) = vconn_orientation {
                        self.enable_vconn(orientation).await?;
                    }
                    // Single attempt: `enable_vbus_source()` runs a recovery cut on error.
                    self.enable_vbus_source().await?;
                }
                PowerRole::Sink => {
                    let outcome = self
                        .reconcile_hw(DesiredHw {
                            role: desired_role.map(RoleTarget::BeforePower),
                            sink: Some(true),
                            discharge: Some(false),
                        })
                        .await;
                    if let Some(ref e) = outcome.role_err {
                        log::warn!("Failed to commit Sink ROLE_CONTROL: {e:?}");
                        self.state().machine.telemetry.sink_role_commit_failure_count += 1;
                    }
                    if let Some(e) = outcome.sink_err {
                        return Err(e);
                    }
                    configured_attached =
                        outcome.role_err.is_none() && self.try_configure_sink_attached().await;
                }
            }
            self.notify_partner_attached_cb(role).await
        }
        .await;
        if let Err(e) = res {
            log::error!("{role:?} attach failed: {e:?}");
            // Hold the partner in `AttachWait` until its CC terminations change (or, for a Source,
            // the driver calls `retry_source_attach`), so the port neither retries an attach that
            // cannot complete nor loses a partner still presenting its termination (R2.5
            // §4.5.2.2.4.2, §4.5.2.2.8.2).
            //
            // A failed Sink attach leaves the sink path as it is: closing it with
            // `COMMAND.DisableSinkVbus` (`0x44`) would also discharge VBUS to `vSafe0V` while the
            // Source still supplies it (TCPCI Rev 2.0 Ver 1.3 §4.4.8 Table 4-27). It closes once
            // VBUS drops or the partner detaches.
            self.state().hold_failed_attach(role);
            if role == PowerRole::Source {
                let had_vbus = self.is_vbus_source_enabled();
                let cut_ok = self.cut_sourced_power("after failed Source attach").await;
                // `cut_sourced_power` only bleeds when `vbus_source` was already `Enabled`
                // (`had_vbus`), whereas `enable_vbus_source()` failure rolls state back to `Off`
                // even if hardware briefly energized VBUS; bleed any residual voltage.
                if !had_vbus {
                    let _ = self.arm_residual_vbus_discharge("after failed Source attach").await;
                }
                if !cut_ok {
                    self.disable_while_sourcing(StuckSourceDetach::NoPartner).await;
                    return Err(e);
                }
            }
            // Best-effort: logs and leaves `needs_clear_attached` set so the next role write retries.
            debug_assert!(!self.state().runner.hw.is_any_source_enabled());
            if configured_attached {
                let _ = self.ensure_attached_cleared().await;
            }
            return Err(e);
        }
        self.state().finish_attach();
        Ok(())
    }

    async fn try_configure_sink_attached(&mut self) -> bool {
        let Some(orientation) = self.orientation() else {
            return false;
        };
        if self.ensure_attached_cleared().await.is_err() {
            log::warn!(
                "Skipping attached Sink controller configuration after clear_attached failure"
            );
            return false;
        }
        if let Err(e) = self.apply_configure_attached(PowerRole::Sink, orientation).await {
            log::warn!("Failed to configure attached Sink controller state: {e:?}");
        }
        true
    }

    /// Cuts sourced VBUS/VCONN, closes the sink path, and notifies `on_partner_detached`; returns
    /// `false` if cutting failed and forced the port disabled.
    async fn teardown_detached_partner(&mut self) -> bool {
        // The partner is gone: cut and discharge sourced VBUS before tearing down the session
        // (R2.5 §4.5.2.2.9.2).
        if !self.cut_sourced_power("on Source detach").await && !self.is_disabled() {
            // Neither `Unattached` nor a new `AttachWait` may follow while VBUS is still on;
            // `disable_while_sourcing` enters `Disabled`, forces CC open, and invokes
            // `on_partner_detached` then `on_port_disabled`.
            self.disable_while_sourcing(StuckSourceDetach::DetachNow).await;
            return false;
        }
        if let Err(e) = self.set_vbus_sink(false).await {
            log::error!("Failed to close VBUS sink path on detach: {e:?}");
        }
        self.notify_detached().await;
        true
    }

    async fn commit_try_role(&mut self, role: RoleControl, discharge: Option<bool>, what: &str) {
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: Some(RoleTarget::BeforePower(role)),
                discharge,
                ..DesiredHw::default()
            })
            .await;
        if let Some(e) = outcome.role_err {
            self.record_detection_failure(true);
            log::warn!("Failed to set {what}: {e:?}");
        }
    }

    /// Applies `step`: dispatches hardware callbacks and arms any debounce timer
    /// requested by [`crate::state::Machine::debounce_timer`].
    ///
    /// Background timer turns log and roll back callback errors internally, whereas caller turns
    /// return attach errors; initial sync (`exec.propagate_unattached_err`) also surfaces
    /// `Unattached` `ROLE_CONTROL` / `Look4Connection` failures while runtime detach transitions
    /// stay best-effort.
    async fn execute_step(&mut self, step: Step, exec: StepExec) -> Result<()> {
        let Step::Advanced(mut next_effect) = step else {
            return Ok(());
        };
        let mut attach_res = Ok(());

        loop {
            if let Some(effect) = next_effect {
                match effect {
                    Effect::EnterAttachWait(role) => self.enter_attach_wait(role).await,
                    Effect::EnterUnattached { detached_from, resample_cc } => {
                        if detached_from.is_some() && !self.teardown_detached_partner().await {
                            return attach_res;
                        }
                        if self.is_disabled() {
                            self.state().cancel_timer();
                            return attach_res;
                        }
                        // `Unattached` updates the sink path, VBUS discharge, and `ROLE_CONTROL`
                        // before `run_unattached_detection` re-samples static (`DRP = 0`) roles
                        // or starts connection detection (`Look4Connection`). Runtime transitions
                        // remain best-effort (`!role_synced` triggers retry on subsequent alerts);
                        // `sync_initial_state` propagates errors.
                        // Single-pin Sink attach (`Rd/Open` or `Open/Rd`) leaves the idle CC pin
                        // unmonitored until `reconcile_hw` restores dual-pin terminations, so
                        // re-sample after presenting the `Unattached` role on Sink detach.
                        let masked_other_cc = detached_from == Some(PowerRole::Sink)
                            && self
                                .state()
                                .runner
                                .hw
                                .role_control
                                .is_some_and(|rc| rc.cc1 != rc.cc2);
                        let outcome = self.apply_unattached_hw(detached_from).await;
                        if self.is_role_control_synced() {
                            self.notify_unattached().await;
                        } else {
                            self.state().runner.pending_unattached_notify = true;
                        }
                        if let Some(e) = outcome.role_err {
                            self.record_detection_failure(true);
                            if exec.propagate_unattached_err {
                                attach_res = Err(e);
                            }
                        } else {
                            match self
                                .run_unattached_detection(resample_cc || masked_other_cc, true)
                                .await
                            {
                                Ok(Some(Step::Advanced(effect))) => {
                                    next_effect = effect;
                                    continue;
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    if exec.propagate_unattached_err {
                                        attach_res = Err(e);
                                    }
                                }
                            }
                        }
                    }
                    Effect::EnterAttached(role) => {
                        if let Err(e) = self.attach_partner(role).await {
                            attach_res = Err(e);
                            if self.is_disabled() {
                                return attach_res;
                            }
                        }
                    }
                    Effect::NotifySinkRp(rp) => {
                        self.notify_sink_rp_changed(rp).await;
                    }
                    Effect::EnterTrySnk => {
                        // `Try.SNK` drives no VBUS, stops `AttachWait.SRC` discharge so it does not
                        // clash with a Source-switching partner, and presents `Rd` on both pins
                        // (R2.5 §4.5.2.2.12.1); a failed `ROLE_CONTROL` write counts in
                        // `enable_failure_count` and falls through after `tDRPTry` +
                        // `tTryCCDebounce`.
                        self.commit_try_role(
                            RoleControl::STATIC_RD,
                            Some(false),
                            "ROLE_CONTROL on Try.SNK",
                        )
                        .await;
                    }
                    Effect::ProbeTrySnkSinglePinRd(probe_role) => {
                        // Library extension deviating from R2.5 §4.5.2.2.12.1 (`Rd/Rd`): switch
                        // once to single-pin `Rd` during live-VBUS polling so a partner holding
                        // VBUS without exposing `Rp` under dual `Rd` can answer `SNK.Rp`.
                        self.commit_try_role(probe_role, None, "single-pin Rd on Try.SNK").await;
                    }
                    Effect::EnterTryWaitSrc => {
                        // `TryWait.SRC` presents `Rp` like `Unattached.SRC` (R2.5 §4.5.2.2.13.1),
                        // with toggling off, for `tDRPTry` unless `SRC.Rd` is present, and bleeds
                        // sub-`vVBUSPresent` residual VBUS toward `vSafe0V` bounded by
                        // `discharge_timeout`. Live 5 V partner VBUS skips hardware discharge so
                        // a Source-switching partner is not clamped, while keeping the unarmed
                        // `DischargeTimeout` bound active. Write `Rp/Rp` first; if the role write
                        // fails, skip arming residual discharge while still bounding `vSafe0V`.
                        let rp = self
                            .state()
                            .machine
                            .port_type
                            .role_control()
                            .resolved(PowerRole::Source, None);
                        self.commit_try_role(rp, None, "ROLE_CONTROL on TryWait.SRC").await;
                        self.reconcile_try_wait_src_vbus("on TryWait.SRC").await;
                    }
                }
            }
            self.arm_timer(TimerKind::Debounce { allow_recovery: exec.allow_recovery });
            return attach_res;
        }
    }
}

/// Async runner and debounce state paired with [`crate::state::Machine`] inside [`PortState`].
pub(crate) struct RunnerState {
    /// Debounce timer deadline.
    pub(crate) timer: DeadlineSlot,
    /// Non-blocking `tErrorRecovery` hold timer deadline for pending `set_enabled(true)` calls.
    pub(crate) enable_hold_timer: DeadlineSlot,
    /// Non-blocking `tErrorRecovery` hold timer deadline for `Phase::ErrorRecovery`.
    pub(crate) error_recovery_timer: DeadlineSlot,
    /// Whether `finish_error_recovery` should re-sample `CC_STATUS` on `ErrorRecovery ->
    /// Unattached`.
    pub(crate) error_recovery_resample: bool,
    /// `vSafe0V` debounce timer deadline.
    pub(crate) vsafe0v_timer: DeadlineSlot,
    /// Discharge timeout timer deadline, cleared when discharge stops.
    pub(crate) discharge_timer: DeadlineSlot,
    /// Cached hardware power-path and `ROLE_CONTROL` sync state.
    pub(crate) hw: HardwareState,
    /// Whether this port recently sourced VCONN (enforces 240 ms `tErrorRecovery` minimum until a
    /// non-VCONN `Unattached` or `ErrorRecovery` settle completes, R2.5 Table 4-34).
    pub(crate) was_sourcing_vconn: bool,
    /// When [`crate::TypecPort::set_enabled`]`(false)` forced CC open, for the
    /// `tErrorRecovery` hold.
    pub(crate) disabled_at: Option<fasync::BootInstant>,
    /// Latches a stopped VBUS source or active discharge across an aborted turn until the next
    /// `recover_from_reset` evaluates or arms residual bleed (cleared on normal turn completion).
    pub(crate) pending_residual_bleed: bool,
    /// Whether an `Unattached` transition skipped [`Typec::on_unattached`] because
    /// `ROLE_CONTROL` / `clear_attached` was unsynced and must deliver it on the next resync.
    pub(crate) pending_unattached_notify: bool,
    /// Outcome recorded when an active `EnableHold` finishes, is cancelled, or is aborted, for
    /// [`crate::actor::PortActor`] waiter fan-out.
    pub(crate) enable_outcome: Option<Result<()>>,
    /// Direction of an in-flight committed `on_partner_attached` or `on_partner_detached` callback.
    pub(crate) committed_callback: Option<DebounceDirection>,
    /// Whether an aborted mutating turn left a committed `on_partner_detached` undelivered for the
    /// next [`crate::TypecPort::recover_from_reset`].
    pub(crate) detach_pending_after_abort: bool,
    /// Whether a prior root [`PortTurn`] future was dropped before completing, requiring cleanup
    /// before the next turn executes.
    pub(crate) turn_aborted: bool,
    /// Whether a root turn is actively executing (`false` while waiting on timers or idle).
    pub(crate) turn_busy: bool,
}

impl RunnerState {
    pub(crate) const fn new() -> Self {
        Self {
            timer: DeadlineSlot::new(),
            enable_hold_timer: DeadlineSlot::new(),
            error_recovery_timer: DeadlineSlot::new(),
            error_recovery_resample: false,
            vsafe0v_timer: DeadlineSlot::new(),
            discharge_timer: DeadlineSlot::new(),
            hw: HardwareState::new(),
            was_sourcing_vconn: false,
            disabled_at: None,
            pending_residual_bleed: false,
            pending_unattached_notify: false,
            enable_outcome: None,
            committed_callback: None,
            detach_pending_after_abort: false,
            turn_aborted: false,
            turn_busy: false,
        }
    }

    /// Returns all timer slots in fixed tie-breaking order (`EnableHold`, `ErrorRecovery`,
    /// `Debounce`, `Vsafe0v`, `DischargeTimeout`) for equal deadlines.
    pub(crate) fn slots(&self) -> [&DeadlineSlot; 5] {
        [
            &self.enable_hold_timer,
            &self.error_recovery_timer,
            &self.timer,
            &self.vsafe0v_timer,
            &self.discharge_timer,
        ]
    }

    pub(crate) fn slots_mut(&mut self) -> [&mut DeadlineSlot; 5] {
        [
            &mut self.enable_hold_timer,
            &mut self.error_recovery_timer,
            &mut self.timer,
            &mut self.vsafe0v_timer,
            &mut self.discharge_timer,
        ]
    }

    fn clear_timers(&mut self) {
        for slot in self.slots_mut() {
            slot.clear();
        }
        self.error_recovery_resample = false;
    }
}

/// Internal state of a [`crate::TypecPort`]: [`Machine`] paired with its async [`RunnerState`].
pub(crate) struct PortState {
    pub(crate) machine: Machine,
    pub(crate) runner: RunnerState,
}

impl PortState {
    pub(crate) fn new(config: &TypecConfig) -> Self {
        if config.timing.error_recovery < T_ERROR_RECOVERY_MIN {
            log::warn!(
                "Configuring tErrorRecovery ({:?}) below USB Type-C R2.5 25ms minimum",
                config.timing.error_recovery
            );
        }
        Self { machine: Machine::from_config(config), runner: RunnerState::new() }
    }

    /// Returns the `tErrorRecovery` hold duration in effect: enforces the 240 ms minimum when the
    /// port was sourcing VCONN in the preceding state and `config.error_recovery > 0` (R2.5 Table
    /// 4-34).
    pub(crate) fn error_recovery_duration(&self, config: &PortConfig) -> zx::BootDuration {
        if config.error_recovery > zx::BootDuration::ZERO && self.runner.was_sourcing_vconn {
            config.error_recovery.max(T_ERROR_RECOVERY_VCONN_MIN)
        } else {
            config.error_recovery
        }
    }

    fn begin_reset_recovery(&mut self) -> ResetSnapshot {
        let was_aborted = self.runner.turn_aborted;
        self.runner.turn_aborted = false;
        let debounce_lease = self.runner.timer.take_wake_lease_and_clear();
        let vsafe0v_lease = self.take_vsafe0v_lease();
        let err_rec_lease = self.runner.error_recovery_timer.take_wake_lease_and_clear();
        let was_sourcing =
            self.machine.typec_state().is_sourcing_vbus() || self.runner.hw.is_source_enabled();
        let source_confirmed_off_before_reset = self.runner.hw.is_source_confirmed_off()
            && !self.machine.typec_state().is_sourcing_vbus();
        let vconn_confirmed_off_before_reset = !self.machine.vconn_source
            || (self.runner.hw.is_vconn_confirmed_off() && !self.machine.should_source_vconn());
        let was_sourcing_vconn_before_reset = self.runner.was_sourcing_vconn;
        let was_sourcing_any = was_sourcing || self.runner.hw.is_vconn_enabled();
        let was_discharging = self.can_disarm_vsafe0v();
        if was_sourcing || was_discharging {
            self.runner.pending_residual_bleed = true;
        }
        let needs_residual_bleed = self.runner.pending_residual_bleed;
        let had_pending_detach = std::mem::take(&mut self.runner.detach_pending_after_abort);
        let was_attached = self.detach_and_reset_connection() || had_pending_detach;
        if had_pending_detach {
            self.runner.committed_callback = Some(DebounceDirection::Disconnect);
        }
        // The reset restored hardware defaults that the recorded state no longer describes. Not
        // closed with `DisableSinkVbus` on an enabled port, because that would also discharge the
        // VBUS a partner may still supply (TCPCI Rev 2.0 Ver 1.3 Table 4-27); a new attach reopens
        // the path.
        self.runner.hw.invalidate_after_controller_reset();
        if was_aborted {
            // On an aborted-turn recovery the controller registers did not actually reset, so
            // attached state must still be cleared before writing `ROLE_CONTROL` /
            // `Look4Connection`.
            self.runner.hw.needs_clear_attached = true;
        }
        let discharge_lease = self.runner.discharge_timer.take_wake_lease_and_clear();
        let had_enable_hold = self.runner.enable_hold_timer.is_active();
        let enable_lease = self.runner.enable_hold_timer.take_wake_lease_and_clear();
        if had_enable_hold {
            self.runner.enable_outcome = Some(Err(Error::TurnAborted));
        }
        let rescued_lease = vsafe0v_lease.or(discharge_lease).or(err_rec_lease).or(debounce_lease);
        ResetSnapshot {
            was_aborted,
            was_attached,
            source_confirmed_off_before_reset,
            vconn_confirmed_off_before_reset,
            was_sourcing_vconn_before_reset,
            was_sourcing_any,
            needs_residual_bleed,
            had_enable_hold,
            rescued_lease,
            enable_lease,
        }
    }

    pub(crate) fn clear_vconn_recovery_hold(&mut self) {
        debug_assert!(!self.runner.hw.is_vconn_enabled());
        self.runner.was_sourcing_vconn = false;
    }

    /// Captures the committed partner metadata for [`crate::Typec::on_partner_attached`].
    pub(crate) fn attach_info(&self, role: PowerRole) -> AttachInfo {
        AttachInfo {
            role,
            orientation: self.machine.orientation(),
            accessory: self.machine.accessory(),
            sink_rp_level: self.machine.sink_rp_level(),
            vconn_enabled: self.runner.hw.is_vconn_enabled(),
        }
    }

    /// Captures an immutable [`TypecStatus`] of the current machine and hardware state.
    pub(crate) fn status(&self) -> TypecStatus {
        TypecStatus {
            state: self.machine.typec_state(),
            orientation: self.machine.orientation(),
            accessory: self.machine.accessory(),
            sink_rp_level: self.machine.sink_rp_level(),
            cc_status: self.machine.visible_cc_status(),
            role_control: self.runner.hw.role_control,
            port_type: self.machine.port_type,
            vbus_source_enabled: self.runner.hw.is_source_enabled(),
            vconn_enabled: self.runner.hw.is_vconn_enabled(),
            vbus_discharge_armed: self.runner.hw.vbus_discharge.is_enabled(),
            role_control_synced: self.runner.hw.role_synced,
            active_debounce_direction: self.active_direction(),
            busy: self.is_busy(),
            turn_aborted: self.runner.turn_aborted,
        }
    }

    /// Captures an internal [`PortSnapshot`] combining [`TypecStatus`] and Inspect telemetry.
    pub(crate) fn snapshot(&self) -> PortSnapshot {
        PortSnapshot {
            status: self.status(),
            vbus_sink_enabled: self.runner.hw.vbus_sink.is_enabled(),
            needs_clear_attached: self.runner.hw.needs_clear_attached,
            disabled_reason: self.machine.disabled_reason(),
            pending_timer: self.pending_timer(),
            hold_reason: self.machine.hold_reason(),
            telemetry: self.machine.telemetry,
        }
    }

    /// Mutates [`Self::machine`] and stamps `telemetry.last_updated_time` from the executor's boot
    /// clock whenever [`crate::TypecState`] changes.
    pub(crate) fn with_machine<R>(&mut self, f: impl FnOnce(&mut Machine) -> R) -> R {
        let prev = self.machine.typec_state();
        let out = f(&mut self.machine);
        if self.machine.typec_state() != prev {
            self.machine.telemetry.last_updated_time = fasync::BootInstant::now().into_zx();
        }
        out
    }

    /// Returns whether a debounce timer or async operation is currently in flight.
    pub(crate) fn is_busy(&self) -> bool {
        self.runner.timer.is_active()
            || self.runner.enable_hold_timer.is_active()
            || self.runner.error_recovery_timer.is_active()
            || self.runner.vsafe0v_timer.is_active()
            || self.runner.turn_busy
    }

    /// Names the sleeping timer, for Inspect: `tErrorRecovery` hold, an attach, `AttachWait.SNK`
    /// exit, disconnect, Sink `Rp` change, or `Try.SNK` / `TryWait.SRC` debounce, a `vSafe0V`
    /// debounce, or the discharge timeout.
    pub(crate) fn pending_timer(&self) -> &'static str {
        if self.runner.error_recovery_timer.is_active() || self.runner.enable_hold_timer.is_active()
        {
            "error_recovery"
        } else if self.runner.timer.is_active() {
            self.machine.debounce_timer().map_or("none", DebounceTimer::as_str)
        } else if self.runner.vsafe0v_timer.is_active() {
            "vsafe0v"
        } else if self.runner.discharge_timer.is_active() {
            "discharge_timeout"
        } else {
            "none"
        }
    }

    /// Returns the [`DebounceDirection`] of an attach or disconnect debounce in flight: a sleeping
    /// timer, pending uncommitted work, or a committed callback (`None` during a Sink
    /// `tRpValueChange` window).
    pub(crate) fn active_direction(&self) -> Option<DebounceDirection> {
        if !self.is_busy() {
            return None;
        }
        self.runner.committed_callback.or_else(|| self.machine.uncommitted_debounce_direction())
    }

    /// Cancels any uncommitted attach, disconnect, or Sink `Rp` change debounce.
    pub(crate) fn cancel_debounce(&mut self) {
        self.with_machine(Machine::cancel_debounce);
        self.cancel_timer();
        self.clear_unarmed_discharge_timer();
    }

    /// Enters `Disabled` with `reason`, cancelling any uncommitted connection debounce timer
    /// (preserving any active `vSafe0V` discharge debounce and its wake lease).
    pub(crate) fn enter_disabled(&mut self, reason: DisabledReasonLabel) {
        if self.with_machine(|m| m.enter_disabled(reason)) {
            self.runner.error_recovery_timer.clear();
            self.runner.error_recovery_resample = false;
            self.runner.pending_unattached_notify = false;
            self.cancel_timer();
        }
    }

    /// Re-enables the port and cancels any sleeping debounce timer.
    pub(crate) fn exit_disabled(&mut self) {
        if self.with_machine(Machine::exit_disabled) {
            self.cancel_timer();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_disabled(&mut self, disabled: bool) {
        if disabled {
            self.enter_disabled(DisabledReasonLabel::Requested);
        } else {
            self.exit_disabled();
        }
    }

    /// Resets connection phase to `Unattached` (`disabled` flag, power-path state, and any active
    /// `vSafe0V` timer preserved) and cancels any pending connection debounce timer.
    pub(crate) fn reset_connection(&mut self) {
        self.with_machine(Machine::reset_to_disconnected);
        self.runner.error_recovery_timer.clear();
        self.runner.error_recovery_resample = false;
        self.runner.pending_unattached_notify = false;
        self.cancel_timer();
    }

    pub(crate) fn clear_enable_hold(&mut self) -> bool {
        self.runner.enable_hold_timer.clear()
    }

    /// Drops a `discharge_timer` that was running only to bound `AttachWait.SRC` or `TryWait.SRC`
    /// without hardware discharge armed, once the port leaves that wait.
    pub(crate) fn clear_unarmed_discharge_timer(&mut self) {
        if !self.runner.hw.vbus_discharge.is_enabled() && !self.machine.needs_vsafe0v_bound() {
            self.runner.discharge_timer.clear();
        }
    }

    /// Cancels any pending debounce, `vSafe0V`, or unarmed `AttachWait.SRC` / `TryWait.SRC`
    /// discharge timeout timer.
    pub(crate) fn cancel_pending_timers(&mut self) {
        self.cancel_timer();
        let _ = self.cancel_vsafe0v_timer();
        self.clear_unarmed_discharge_timer();
    }

    pub(crate) fn can_disarm_vsafe0v(&self) -> bool {
        self.runner.hw.vbus_discharge.is_enabled() && self.machine.allows_vsafe0v_disarm()
    }

    pub(crate) fn can_disarm_unattached_discharge(&self) -> bool {
        self.can_disarm_vsafe0v() && self.machine.allows_on_vsafe0v()
    }

    /// Whether an enabled `Unattached` port has pending connection detection or `ROLE_CONTROL`
    /// sync work.
    pub(crate) fn needs_unattached_sync(&self) -> bool {
        !self.machine.is_disabled()
            && self.machine.typec_state().is_unattached()
            && !self.runner.hw.role_synced
    }

    fn has_unclosed_disabled_sink(&self) -> bool {
        !self.runner.hw.vbus_sink.matches_confirmed(false) && self.machine.is_disabled()
    }

    fn has_deferred_open_sink(&self) -> bool {
        !self.runner.hw.vbus_sink.matches_confirmed(false)
            && (self.machine.typec_state().is_unattached() || self.machine.is_held_sink())
    }

    /// Cancels and drops any sleeping connection debounce timer.
    pub(crate) fn cancel_timer(&mut self) {
        self.runner.timer.clear();
    }

    /// Cancels and drops any sleeping `vSafe0V` debounce timer, returning whether one was active.
    pub(crate) fn cancel_vsafe0v_timer(&mut self) -> bool {
        self.runner.vsafe0v_timer.clear()
    }

    /// Cancels any sleeping `vSafe0V` debounce timer, returning any wake lease it held.
    pub(crate) fn take_vsafe0v_lease(&mut self) -> Option<zx::EventPair> {
        self.runner.vsafe0v_timer.take_wake_lease_and_clear()
    }

    /// Clears an active timer slot whose `can_fire` predicate is no longer satisfied.
    pub(crate) fn prune_stale_timer(&mut self, kind: TimerKind) {
        kind.slot_mut(&mut self.runner).clear();
    }

    /// Evaluates active deadline timers, pruning any whose `can_fire` predicate is no longer met,
    /// and returns `(earliest, pruned)` where `pruned` is `true` if any stale slot was cleared.
    pub(crate) fn next_valid_deadline_matching(
        &mut self,
        mut filter: impl FnMut(PendingTimer) -> bool,
    ) -> (Option<PendingTimer>, bool) {
        let candidates = self.runner.slots().map(DeadlineSlot::deadline_info);
        let mut best: Option<PendingTimer> = None;
        let mut pruned = false;
        for timer in candidates.into_iter().flatten() {
            if !timer.kind.can_fire(self) {
                self.prune_stale_timer(timer.kind);
                pruned = true;
                continue;
            }
            if !filter(timer) {
                continue;
            }
            if best.is_none_or(|b| timer.deadline < b.deadline) {
                best = Some(timer);
            }
        }
        (best, pruned)
    }

    /// Rolls back an unfinished root [`crate::engine::PortTurn`] on drop: if `mutating`, poisons
    /// the port until `recover_from_reset`, clears all armed timers (releasing their wake leases)
    /// and any pending enable hold, resets any uncommitted attach state, and latches any interrupted
    /// attach or detach callback (`detach_pending_after_abort`) for
    /// [`crate::TypecPort::recover_from_reset`].
    pub(crate) fn abort_turn(&mut self, mutating: bool) {
        if mutating {
            if !self.runner.turn_aborted {
                log::warn!(
                    "Aborting TypecPort turn in state {:?} (committed_callback={:?})",
                    self.machine.typec_state(),
                    self.runner.committed_callback,
                );
            }
            self.runner.turn_aborted = true;
            if self.clear_enable_hold() {
                self.runner.enable_outcome = Some(Err(Error::TurnAborted));
            }
            self.runner.clear_timers();
            match self.runner.committed_callback {
                Some(DebounceDirection::Attach) => {
                    self.with_machine(Machine::reset_to_disconnected);
                    self.runner.detach_pending_after_abort = true;
                }
                Some(DebounceDirection::Disconnect) => {
                    self.runner.detach_pending_after_abort = true;
                }
                None => {}
            }
        }
        self.runner.committed_callback = None;
        self.runner.turn_busy = false;
    }

    /// Clears armed timers (releasing wake leases) and transient busy flags when the engine stops.
    pub(crate) fn reset_on_drop(&mut self) {
        debug_assert!(self.runner.committed_callback.is_none());
        self.runner.turn_busy = false;
        self.runner.clear_timers();
        self.runner.pending_residual_bleed = false;
        self.runner.enable_outcome = None;
        self.runner.detach_pending_after_abort = false;
    }

    /// Applies the timer cancellation and committed-callback state changes for `step`.
    fn apply_step(&mut self, step: Step) -> Step {
        if step == Step::Absorbed {
            return Step::Absorbed;
        }
        if !self.machine.typec_state().is_unattached() {
            self.runner.pending_unattached_notify = false;
        }
        self.cancel_timer();
        if !self.machine.allows_vsafe0v_disarm() {
            self.cancel_vsafe0v_timer();
        }
        self.clear_unarmed_discharge_timer();
        match step {
            Step::Advanced(Some(Effect::EnterAttached(_))) => {
                self.runner.committed_callback = Some(DebounceDirection::Attach);
            }
            Step::Advanced(Some(Effect::EnterUnattached { detached_from: Some(_), .. })) => {
                self.runner.committed_callback = Some(DebounceDirection::Disconnect);
            }
            Step::Absorbed
            | Step::Advanced(
                None
                | Some(
                    Effect::EnterAttachWait(_)
                    | Effect::NotifySinkRp(_)
                    | Effect::EnterTrySnk
                    | Effect::ProbeTrySnkSinglePinRd(_)
                    | Effect::EnterTryWaitSrc
                    | Effect::EnterUnattached { detached_from: None, .. },
                ),
            ) => {}
        }
        step
    }

    /// Transitions [`Self::machine`] on `event` and atomically prepares [`Self::runner`].
    fn transition(&mut self, event: Event, now: zx::BootInstant) -> Step {
        let outcome = self.with_machine(|m| m.transition(event, now));
        self.apply_step(outcome)
    }

    /// Runs [`crate::state::Machine::transition_initial`] and atomically prepares [`Self::runner`].
    fn transition_initial(
        &mut self,
        cc: CcStatus,
        vbus_ready: bool,
        allow_immediate_sink_attach: bool,
        now: zx::BootInstant,
    ) -> Step {
        let outcome = self.with_machine(|m| {
            m.transition_initial(cc, vbus_ready, allow_immediate_sink_attach, now)
        });
        self.apply_step(outcome)
    }

    /// Settles a persistent `tRpValueChange` expiry read error in [`Self::machine`] and atomically
    /// updates [`Self::runner`].
    fn settle_rp_debounce_read_error(&mut self) -> Step {
        let outcome = self.with_machine(Machine::settle_rp_debounce_read_error);
        self.apply_step(outcome)
    }

    /// Moves a Source session into `AttachWait.SRC` (`Held`) for `reason` without callbacks, so
    /// the partner is ignored until its CC terminations change.
    pub(crate) fn hold_source_partner(&mut self, reason: HoldReason) -> HeldSourceSession {
        let was_attached = self.begin_forced_detach();
        let was_disconnecting = self.with_machine(|m| m.hold_source_partner(reason));
        self.cancel_pending_timers();
        HeldSourceSession { was_attached, was_disconnecting }
    }

    /// Finishes a successful `on_partner_attached` callback.
    fn finish_attach(&mut self) {
        self.with_machine(Machine::record_attached);
        self.runner.committed_callback = None;
    }

    /// Holds a partner whose attach callbacks failed in `AttachWait` until its CC terminations
    /// change.
    fn hold_failed_attach(&mut self, role: PowerRole) {
        self.runner.committed_callback = None;
        if self.with_machine(|m| m.hold_failed_attach(role)) {
            self.cancel_timer();
            self.clear_unarmed_discharge_timer();
        }
    }

    /// Holds a detached Source partner in `AttachWait.SRC` (`Held`) after a failed `FORCE_OPEN`
    /// disable stopped Source VBUS while `Rp` remained on CC.
    fn hold_detached_source(&mut self) {
        self.with_machine(Machine::hold_detached_source);
        self.cancel_timer();
    }

    /// Counts a driver-requested teardown of an attached partner as a disconnect and reports the
    /// in-flight `on_partner_detached` through [`Self::active_direction`].
    fn begin_forced_detach(&mut self) -> bool {
        let was_attached = self.machine.is_attached_phase();
        if was_attached {
            self.machine.telemetry.disconnect_count += 1;
            self.runner.committed_callback = Some(DebounceDirection::Disconnect);
        }
        was_attached
    }

    /// Counts a forced disconnect and resets connection phase to `Unattached`.
    pub(crate) fn detach_and_reset_connection(&mut self) -> bool {
        let was_attached = self.begin_forced_detach();
        self.reset_connection();
        was_attached
    }
}
