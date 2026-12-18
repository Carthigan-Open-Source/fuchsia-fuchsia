// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Async transition runner and port state synchronization for [`crate::state::Machine`].

use crate::actor::{
    CcSampleMode, Command, CommandReplies, DetectionRetrySlot, DischargeTimeoutKind, PortActor,
    TimerKind, TimerSlot,
};
use crate::cc::{CcStatus, CcTermination, PowerRole, RoleControl};
use crate::port::{
    AttachInfo, DebounceDirection, PortConfig, PortSnapshot, PortType, TypecConfig, TypecStatus,
};
use crate::power::{
    DesiredHw, HardwareState, RoleSync, RoleTarget, SourceState, Target, desired_attach_role,
};
use crate::source::{ErrorRecoveryReason, HeldSourceSession, StuckSourceDetach};
use crate::state::{
    DebounceTimer, DisabledReasonLabel, Effect, Event, HoldReason, Machine, Step, VbusAction,
};
use crate::typec::{DisableReason, Typec, TypecExt};
use anyhow::Result;
use fuchsia_async as fasync;
use futures::channel::oneshot;
use std::collections::VecDeque;

/// Step execution policy for [`PortActor::execute_step`].
#[derive(Clone, Copy)]
struct StepExec {
    /// Whether a bus read error after `tCCDebounce` triggers a recovery `CC_STATUS` resample.
    allow_recovery: bool,
    /// Whether an `Unattached` `ROLE_CONTROL` or `Look4Connection` error is returned to the
    /// caller (`sync_initial_state`) rather than left to background `detection_pending` retries.
    propagate_unattached_err: bool,
}

impl StepExec {
    const RUNTIME: Self = Self { allow_recovery: true, propagate_unattached_err: false };
    const INITIAL_SYNC: Self = Self { allow_recovery: true, propagate_unattached_err: true };
}

/// Scope and telemetry policy for [`PortActor::reconcile_disabled_hw`].
#[derive(Clone, Copy)]
enum DisabledSync {
    /// Resynchronize `ROLE_CONTROL::FORCE_OPEN` without counting `disable_failure_count` or
    /// touching the sink path (used on unrelated alerts).
    RoleOnly,
    /// Resynchronize `FORCE_OPEN` and close any unclosed sink path, counting
    /// `disable_failure_count` on `ROLE_CONTROL` failure (used on `set_enabled(false)`).
    Full,
}

/// Outcome of [`PortActor::sync_unattached_role_control`].
#[derive(Clone, Copy)]
struct RoleSyncOutcome {
    was_unsynced: bool,
    role_written: bool,
}

impl RoleSyncOutcome {
    const fn needs_resample(self) -> bool {
        self.was_unsynced || self.role_written
    }
}

/// Pre-alert hardware fault flags captured before an alert turn runs so
/// [`PortActor::reconcile_settled_faults`] only retries faults that already existed before the
/// alert when the turn settles without transitioning.
#[derive(Clone, Copy)]
struct PreAlertFaults {
    uncommitted_sink_role: bool,
    disarm_failed: bool,
}

impl PreAlertFaults {
    fn capture(state: &PortState) -> Self {
        Self {
            uncommitted_sink_role: state.has_uncommitted_sink_role(),
            disarm_failed: state.runner.hw.vbus_discharge.is_unconfirmed_enabled(),
        }
    }
}

/// Options controlling [`PortActor::finish_unattached_detection`] and
/// [`PortActor::retry_pending_detection`].
#[derive(Clone, Copy)]
pub(crate) struct DetectOpts {
    /// Re-sample `CC_STATUS` around `Look4Connection` to detect an already-present partner.
    resample: bool,
    /// Increment `enable_failure_count` if `ROLE_CONTROL` or `Look4Connection` fails.
    count_failure: bool,
    /// Arm `TimerKind::Debounce { allow_recovery }` if the port stays in `Unattached`.
    allow_recovery: bool,
}

impl DetectOpts {
    pub(crate) const LIFECYCLE: Self =
        Self { resample: true, count_failure: true, allow_recovery: true };
    pub(crate) const BACKGROUND_RETRY: Self =
        Self { resample: true, count_failure: false, allow_recovery: true };
    pub(crate) const AFTER_ERROR_RECOVERY: Self =
        Self { resample: false, count_failure: true, allow_recovery: false };
}

/// Error message returned when VBUS or VCONN sourcing could not be stopped and the port is left
/// `Disabled`.
pub(crate) const STUCK_VBUS_DISABLED_ERR: &str =
    "VBUS or VCONN sourcing could not be stopped; the port is disabled";

struct DisableSourceCut {
    all_off: bool,
    vbus_cut: bool,
}

impl<T: Typec> PortActor<'_, T> {
    /// Cuts any startup-unknown VCONN or VBUS source, recording `SourceStuck` if stopping
    /// fails while `Disabled` (or self-disabling if enabled).
    async fn ensure_boot_sources_off(self) -> Result<()> {
        let (need_vconn, need_vbus) = {
            let state = self.state();
            (
                state.runner.hw.vconn == SourceState::Unknown && state.machine.vconn_source,
                state.runner.hw.vbus_source == SourceState::Unknown,
            )
        };
        if !need_vconn && !need_vbus {
            return Ok(());
        }
        let vconn_res = if need_vconn { self.ensure_vconn_off().await } else { Ok(()) };
        let vbus_res = if need_vbus { self.ensure_vbus_source_off().await } else { Ok(()) };
        let res = vconn_res.and(vbus_res);
        if res.is_err() && self.state().runner.hw.is_any_source_enabled() {
            if self.is_disabled() {
                let mut state = self.state();
                debug_assert!(state.runner.pending_enable_until.is_none());
                state.machine.telemetry.source_stuck_count += 1;
                state.machine.disabled_reason = Some(DisabledReasonLabel::SourceStuck);
            } else {
                self.disable_while_sourcing(StuckSourceDetach::NoPartner).await;
            }
        }
        res
    }

    pub(crate) async fn handle_cc_status(self, mode: CcSampleMode) -> Result<()> {
        let initial_sync = mode == CcSampleMode::InitialSync;
        // Sampled first: `ensure_boot_sources_off` may self-disable the port.
        let was_disabled = self.is_disabled();
        let boot_source_res = self.ensure_boot_sources_off().await;
        if was_disabled {
            if boot_source_res.is_ok() {
                self.retry_stuck_sources("on disabled CC alert").await;
            }
            if !self.state().runner.hw.role_sync.is_role_synced() {
                self.reconcile_disabled_hw(DisabledSync::RoleOnly).await?;
            }
            return boot_source_res;
        }
        boot_source_res?;
        let pre_faults = PreAlertFaults::capture(&self.state());
        debug_assert!(
            (!self.is_vbus_source_enabled()
                || self.state().machine.typec_state().is_sourcing_vbus())
                && (!self.is_vconn_enabled() || self.state().machine.should_source_vconn())
        );
        if initial_sync {
            self.state().runner.detection_retry.clear();
        }
        let retried_pending = match self.state().runner.hw.role_sync {
            RoleSync::ResetUnsynced => true,
            RoleSync::DetectionPending => !initial_sync,
            RoleSync::Synced => false,
        };
        // Synchronize `ROLE_CONTROL` before `read_cc_status()` so hardware stops decoding against
        // reset/stale terminations, while deferring `Look4Connection` until after `read_cc_status()`
        // so toggling does not wipe an already-resolved partner sample (TCPCI Figure 4-19).
        let (sync_outcome, retry_res) = if retried_pending {
            match self.sync_unattached_role_control(initial_sync).await {
                Ok(outcome) => (outcome, Ok(())),
                Err(e) => {
                    if !self.state().runner.hw.role_sync.is_role_synced() {
                        return Err(e);
                    }
                    (None, Err(e))
                }
            }
        } else {
            (None, Ok(()))
        };

        if initial_sync && self.state().runner.hw.role_control.is_none() {
            self.handle_refresh_role_control().await?;
        }
        let cc = if initial_sync {
            self.read_cc_status().await?
        } else {
            retry_once("read CC status", || self.read_cc_status()).await?
        };
        let (vbus_ready, vbus_err) = if initial_sync {
            let role = {
                let state = self.state();
                if state.machine.is_disabled() {
                    return Ok(());
                }
                state.machine.initial_vbus_role(cc)
            };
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
        } else {
            (false, None)
        };

        let now = fasync::BootInstant::now().into_zx();
        let (was_unattached, step) = {
            let mut state = self.state();
            if state.machine.is_disabled() {
                return Ok(());
            }
            let was_unattached = state.machine.typec_state().is_unattached();
            let allow_immediate_sink_attach = match state.runner.hw.role_control {
                // Only a port already autonomously toggling DRP (`DRP_RP` / `DRP_RD`), presenting
                // static `Rd`, or lacking `read_role_control` could have started debouncing a
                // Source partner's `Rp` before driver startup; static `FORCE_OPEN` or `Rp` must
                // run full `tCCDebounce` (R2.5 §4.5.2.2.4.2).
                Some(rc) => rc.drp || rc.cc1 == CcTermination::Rd || rc.cc2 == CcTermination::Rd,
                None => true,
            };
            let step = if initial_sync {
                state.transition_initial(cc, vbus_ready, allow_immediate_sink_attach, now)
            } else {
                state.transition(Event::CcChanged(cc), now)
            };
            (was_unattached, step)
        };
        let role_changed = sync_outcome.is_some_and(|s| s.needs_resample());
        let res = if retry_res.is_err()
            && was_unattached
            && matches!(
                step,
                Step::Absorbed
                    | Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, .. }))
            ) {
            Ok(())
        } else if retried_pending
            && was_unattached
            && matches!(
                step,
                Step::Absorbed
                    | Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, .. }))
            )
        {
            if initial_sync && sync_outcome.is_some_and(|s| s.was_unsynced) && !self.is_disabled() {
                let (vbus, plan) = self.plan_unattached_power(None).await;
                let _ = self
                    .reconcile_hw(DesiredHw {
                        role: None,
                        sink: plan.close_sink.then_some(Target::once(false)),
                        discharge: Some(Target::once(plan.arm_discharge)),
                    })
                    .await;
                self.finish_unattached_power_tracking(None, vbus, plan);
            }
            let step_resample = matches!(
                step,
                Step::Advanced(Some(Effect::EnterUnattached { resample_cc: true, .. }))
            );
            let opts = DetectOpts {
                resample: step_resample || role_changed,
                count_failure: initial_sync,
                allow_recovery: true,
            };
            self.finish_unattached_detection(opts).await
        } else {
            let step = if role_changed
                && let Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, .. })) =
                    step
            {
                Step::Advanced(Some(Effect::EnterUnattached {
                    detached_from: None,
                    resample_cc: true,
                }))
            } else {
                step
            };
            let exec = if initial_sync { StepExec::INITIAL_SYNC } else { StepExec::RUNTIME };
            self.execute_step(step, exec).await
        };
        if step.is_settled_non_transition() {
            self.reconcile_settled_faults(pre_faults).await;
        }
        match vbus_err {
            Some(e) => Err(e),
            None => res.and(retry_res),
        }
    }

    pub(crate) async fn handle_vbus_change(self) -> Result<()> {
        // Sampled first: `ensure_boot_sources_off` may self-disable the port.
        let was_disabled = self.is_disabled();
        let boot_source_res = self.ensure_boot_sources_off().await;
        if !was_disabled && boot_source_res.is_err() {
            return boot_source_res;
        }
        let (pre_faults, action) = {
            let state = self.state();
            (PreAlertFaults::capture(&state), state.machine.vbus_action())
        };
        let (settled, res) = match action {
            VbusAction::QualifyAttach(role) => self.qualify_vbus_attach(role).await,
            VbusAction::CheckSinkDisconnect => self.check_sink_vbus_loss().await,
            VbusAction::NoTransition => {
                (true, self.poll_unattached_vbus(boot_source_res.is_ok()).await)
            }
        };
        if settled {
            self.reconcile_settled_faults(pre_faults).await;
        }
        boot_source_res.and(res)
    }

    /// Reconciles pre-alert Sink `DRP = 0` or unconfirmed-enabled discharge disarm faults when an
    /// alert settles without entering a transition.
    async fn reconcile_settled_faults(self, pre_faults: PreAlertFaults) {
        let desired = {
            let state = self.state();
            let role = (pre_faults.uncommitted_sink_role && state.has_uncommitted_sink_role())
                .then(|| desired_attach_role(&state, PowerRole::Sink))
                .flatten()
                .map(|r| RoleTarget::BeforePower(Target::once(r)));
            let discharge = (pre_faults.disarm_failed
                && state.runner.hw.vbus_discharge.is_unconfirmed_enabled()
                && state.machine.should_retry_failed_disarm())
            .then_some(Target::once(false));
            if role.is_none() && discharge.is_none() {
                return;
            }
            DesiredHw { role, discharge, ..DesiredHw::default() }
        };
        let had_role_target = desired.role.is_some();
        let outcome = self.reconcile_hw(desired).await;
        if let Some(e) = outcome.role_err {
            log::warn!("Failed to retry Sink ROLE_CONTROL commit: {e:?}");
        } else if had_role_target
            && let Some(orientation) = self.orientation()
            && let Err(e) = self
                .apply_configure_attached(
                    "configure attached Sink controller state after deferred commit",
                    PowerRole::Sink,
                    orientation,
                )
                .await
        {
            log::warn!(
                "Failed to configure attached state after deferred Sink ROLE_CONTROL commit: {e:?}"
            );
        }
    }

    /// Qualifies a pending `AttachWait.{SNK,SRC}` (`WaitingForVbus`) once its VBUS predicate holds,
    /// returning whether downstream settled-fault retries should still run.
    async fn qualify_vbus_attach(self, role: PowerRole) -> (bool, Result<()>) {
        let vbus_res = self.is_vbus_ready(Some(role)).await;
        if self.state().machine.vbus_action() != VbusAction::QualifyAttach(role) {
            return (true, Ok(()));
        }
        match vbus_res {
            Ok(false) => {
                if role == PowerRole::Source && self.state().cancel_vsafe0v_timer() {
                    self.rearm_vbus_discharge_after_bounce().await;
                }
                return (true, Ok(()));
            }
            Err(e) => return (true, Err(e)),
            Ok(true) => {}
        }

        let cc = match self.read_cc_status().await {
            Ok(cc) => cc,
            Err(e) => return (true, Err(e)),
        };
        let now = fasync::BootInstant::now().into_zx();
        let (step, arm_vsafe0v) = {
            let mut state = self.state();
            if state.machine.vbus_action() != VbusAction::QualifyAttach(role) {
                return (true, Ok(()));
            }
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
        (step.is_settled_non_transition(), res)
    }

    /// Detaches an `Attached.SNK` or `DebugAccessory.SNK` session when VBUS falls below
    /// `vSinkDisconnect` (USB Type-C R2.5 §4.5.2.2.5.2, §4.5.2.2.19.2), returning whether
    /// settled-fault retries should still run.
    async fn check_sink_vbus_loss(self) -> (bool, Result<()>) {
        let present_res = self.is_vbus_present().await;
        if self.state().machine.vbus_action() != VbusAction::CheckSinkDisconnect {
            return (true, Ok(()));
        }
        match present_res {
            Ok(true) => return (true, Ok(())),
            Err(e) => return (true, Err(e)),
            Ok(false) => {}
        }

        let (cc, cc_err) = match self.read_cc_status().await {
            Ok(cc) => (cc, None),
            // VBUS loss detaches a Sink whatever CC reads (R2.5 §4.5.2.2.5.2), so an unreadable CC
            // must not keep it attached.
            Err(e) => {
                log::warn!("Failed to read CC status on Sink VBUS loss; detaching: {e:?}");
                (CcStatus::default(), Some(e))
            }
        };
        let now = fasync::BootInstant::now().into_zx();
        let step = {
            let mut state = self.state();
            if state.machine.vbus_action() != VbusAction::CheckSinkDisconnect {
                return (true, Ok(()));
            }
            state.transition(Event::VbusChanged { cc, vbus_ready: false }, now)
        };
        let res = self.execute_step(step, StepExec::RUNTIME).await;
        let out = match cc_err {
            Some(e) => Err(e),
            None => res,
        };
        (step.is_settled_non_transition(), out)
    }

    /// Re-synchronizes `ROLE_CONTROL` if a prior register reset failed to rewrite it, closes an
    /// open or unknown sink path in `Unattached` or held `AttachWait.SNK` once live partner VBUS
    /// drops (or retries closing an unconfirmed `Disabled` sink path), retries pending `Unattached`
    /// connection detection, and debounces `vSafe0V` while residual VBUS discharge is armed in
    /// `Unattached`, `Disabled`, or `AttachWait.SRC`.
    async fn poll_unattached_vbus(self, retry_stuck_source: bool) -> Result<()> {
        let mut res = Ok(());
        let mut vbus_present = None;
        let mut vbus_present_failed = false;
        if retry_stuck_source {
            self.retry_stuck_sources("on VBUS alert").await;
        }
        if self.state().has_unclosed_disabled_sink() {
            if let Err(e) = self.set_vbus_sink(false).await {
                log::error!("Failed to close VBUS sink path while disabled: {e:?}");
                res = Err(e);
            }
        } else if self.state().has_deferred_open_sink() {
            match self.is_vbus_present().await {
                Ok(false) => {
                    vbus_present = Some(false);
                    if self.state().has_deferred_open_sink()
                        && let Err(e) = self.set_vbus_sink(false).await
                    {
                        log::error!("Failed to close VBUS sink path after VBUS loss: {e:?}");
                    }
                }
                Ok(true) => {
                    vbus_present = Some(true);
                }
                Err(e) => {
                    vbus_present_failed = true;
                    log::warn!("Failed to read VBUS presence for deferred sink close: {e:?}");
                    res = Err(e);
                }
            }
        }

        if self.is_disabled() {
            if !self.state().runner.hw.role_sync.is_role_synced()
                && let Err(e) = self.reconcile_disabled_hw(DisabledSync::RoleOnly).await
                && res.is_ok()
            {
                res = Err(e);
            }
        } else if self.state().runner.hw.role_sync != RoleSync::Synced {
            if let Err(e) = self.retry_pending_detection(DetectOpts::BACKGROUND_RETRY).await
                && res.is_ok()
            {
                res = Err(e);
            }
            vbus_present = None;
            vbus_present_failed = false;
        }

        let (clear_discharge_timeouts, can_disarm) = self.state().vsafe0v_poll_flags();
        if !clear_discharge_timeouts && !can_disarm {
            return res;
        }
        let safe0v_res = self.is_vbus_safe0v().await;
        let (clear_now, can_disarm) = self.state().vsafe0v_poll_flags();
        if !clear_now && !can_disarm {
            return res;
        }
        match safe0v_res {
            Ok(true) => {
                if clear_now {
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
                    res = Err(e);
                }
            }
        }
        res
    }

    pub(crate) async fn handle_timer_expired(
        self,
        kind: TimerKind,
        debounce_timer: Option<DebounceTimer>,
    ) -> CommandReplies {
        match kind {
            TimerKind::Debounce { allow_recovery } => {
                self.handle_debounce_expired(debounce_timer, allow_recovery).await;
                Vec::new()
            }
            TimerKind::EnableHold => self.finish_enable_port_hold().await,
            TimerKind::ErrorRecovery => {
                let _ = self.finish_error_recovery().await;
                Vec::new()
            }
            TimerKind::Vsafe0v => {
                self.handle_vsafe0v_expired().await;
                Vec::new()
            }
            TimerKind::DischargeTimeout(kind) => {
                self.handle_discharge_timeout(kind).await;
                Vec::new()
            }
            TimerKind::DetectionRetry { attempt } => {
                self.handle_detection_retry(attempt).await;
                Vec::new()
            }
        }
    }

    async fn handle_debounce_expired(
        self,
        timer_kind: Option<DebounceTimer>,
        allow_recovery: bool,
    ) {
        if timer_kind == Some(DebounceTimer::BulkDischarge) {
            if self.state().machine.debounce_timer() == Some(DebounceTimer::BulkDischarge)
                && !self.is_disabled()
            {
                let _ =
                    self.enter_error_recovery(false, ErrorRecoveryReason::DischargeTimeout).await;
            }
            return;
        }
        let cc_res = if timer_kind == Some(DebounceTimer::RpValueChange) {
            retry_once("read CC status after Sink Rp debounce", || self.read_cc_status()).await
        } else {
            self.read_cc_status().await
        };
        let cc = match cc_res {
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
                self.handle_attach_debounce_read_error(allow_recovery, "CC", e).await;
                return;
            }
            Err(e) if timer_kind == Some(DebounceTimer::RpValueChange) => {
                log::warn!("Failed to read CC status after Sink Rp debounce retry: {e:?}");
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
            if state.machine.is_disabled() {
                return;
            }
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
            match self.is_vbus_present().await {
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
        let step = {
            let mut state = self.state();
            if state.machine.is_disabled() {
                return;
            }
            state.transition(Event::DebounceExpired { cc, vbus_ready }, now)
        };
        if vbus_role == Some(PowerRole::Source) && !vbus_ready {
            self.bound_late_source_wait_vbus().await;
        }
        // Background timer callbacks log and roll back errors inside `execute_step`.
        let _ = self.execute_step(step, StepExec::RUNTIME).await;
    }

    /// Recovers to `Unattached` after qualifying Source VBUS at discharge timeout failed.
    pub(crate) async fn recover_from_source_qualify_error(self) {
        if self.is_disabled() {
            return;
        }
        debug_assert!(!self.state().runner.hw.is_any_source_enabled());
        self.state().machine.reset_discharge_timeouts();
        let outcome = self.apply_unattached_hw(Some(PowerRole::Source)).await;
        if outcome.role_err.is_some() {
            self.record_detection_failure(true);
            self.arm_timer(TimerKind::Debounce { allow_recovery: true });
            return;
        }
        if self.state().runner.hw.role_sync.is_role_synced() {
            self.on_unattached().await;
        }
        let _ = self.finish_unattached_detection(DetectOpts::LIFECYCLE).await;
        self.maybe_start_vsafe0v_timer("after failed Source qualify").await;
    }

    /// Recovers from a transient I2C/SPMI read error at the end of `tCCDebounce` by returning to
    /// `Unattached` (`on_unattached`) and, when `allow_recovery` is `true`, performing at most one
    /// follow-up `read_cc_status()` check so a still-asserted static partner re-enters
    /// `AttachWait`.
    async fn handle_attach_debounce_read_error(
        self,
        allow_recovery: bool,
        what: &str,
        err: anyhow::Error,
    ) {
        {
            let mut state = self.state();
            if state.machine.is_disabled() {
                return;
            }
            log::error!("Failed to check {what} status after attach debounce: {err:?}");
            state.cancel_debounce();
        }
        // Single-shot recovery without follow-up resample recovery when `!allow_recovery`.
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
        if outcome.role_err.is_some() {
            self.record_detection_failure(true);
            self.arm_timer(TimerKind::Debounce { allow_recovery: false });
            return;
        }
        let opts =
            DetectOpts { resample: allow_recovery, count_failure: true, allow_recovery: false };
        let _ = self.finish_unattached_detection(opts).await;
    }

    pub(crate) fn record_detection_failure(self, count_failure: bool) {
        if count_failure {
            self.state().machine.telemetry.enable_failure_count += 1;
        }
    }

    /// Starts `Unattached` connection detection (`Look4Connection` and optional pre-/post-toggle
    /// `CC_STATUS` re-sampling), returning `Ok(Some(step))` when a still-present partner enters
    /// `AttachWait`.
    async fn run_unattached_detection(
        self,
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
    /// arming `TimerKind::Debounce` otherwise.
    pub(crate) async fn finish_unattached_detection(self, opts: DetectOpts) -> Result<()> {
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
                self.arm_timer(TimerKind::Debounce { allow_recovery: opts.allow_recovery });
                Ok(())
            }
            Err(e) => {
                self.arm_timer(TimerKind::Debounce { allow_recovery: opts.allow_recovery });
                Err(e)
            }
        }
    }

    /// Synchronizes `Unattached` `ROLE_CONTROL` when `role_sync` is not [`RoleSync::Synced`],
    /// without issuing `Look4Connection`, returning `Ok(None)` when disabled, in a session, or
    /// already synced.
    async fn sync_unattached_role_control(
        self,
        count_failure: bool,
    ) -> Result<Option<RoleSyncOutcome>> {
        let (was_unsynced, needs_write, target) = {
            let state = self.state();
            if state.machine.is_disabled()
                || state.machine.session_role().is_some()
                || state.machine.typec_state() == crate::port::TypecState::ErrorRecovery
            {
                debug_assert!(
                    state.machine.is_disabled()
                        || state.machine.typec_state() == crate::port::TypecState::ErrorRecovery
                        || state.runner.hw.role_sync.is_role_synced()
                );
                return Ok(None);
            }
            if state.runner.hw.role_sync == RoleSync::Synced {
                return Ok(None);
            }
            let target = state.machine.unattached_role_control();
            let was_unsynced = !state.runner.hw.role_sync.is_role_synced();
            let needs_write = was_unsynced || state.runner.hw.role_control != Some(target);
            (was_unsynced, needs_write, target)
        };
        let role_target = if was_unsynced { Target::retry(target) } else { Target::once(target) };
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: Some(RoleTarget::Unattached(role_target)),
                ..DesiredHw::default()
            })
            .await;
        if let Some(e) = outcome.role_err {
            self.record_detection_failure(count_failure);
            self.arm_timer(TimerKind::Debounce { allow_recovery: true });
            return Err(e);
        }
        if was_unsynced {
            self.on_unattached().await;
        }
        self.state().clear_vconn_recovery_hold();
        Ok(Some(RoleSyncOutcome { was_unsynced, role_written: needs_write }))
    }

    /// Retries presenting `Unattached` `ROLE_CONTROL` and `Look4Connection` when `role_sync` is
    /// not [`RoleSync::Synced`], returning `Ok(())` if disabled, in a session, or already synced.
    async fn retry_pending_detection(self, opts: DetectOpts) -> Result<()> {
        if self.sync_unattached_role_control(opts.count_failure).await?.is_none() {
            return Ok(());
        }
        self.finish_unattached_detection(opts).await
    }

    /// Arms the next bounded `DetectionRetry` timer when eligible and attempts remain, or clears
    /// stale backoff state otherwise.
    pub(crate) fn maybe_arm_detection_retry(self) {
        let attempt = {
            let mut state = self.state();
            if !state.can_retry_detection() {
                state.runner.detection_retry.clear();
                return;
            }
            state.runner.detection_retry.next_attempt(self.port().config.detection_retry)
        };
        if let Some(attempt) = attempt {
            self.without_wake_lease().arm_timer(TimerKind::DetectionRetry { attempt });
        }
    }

    pub(crate) fn is_detection_retry_exhausted(self) -> bool {
        self.state().runner.detection_retry.is_exhausted(self.port().config.detection_retry)
    }

    /// Retries pending `Unattached` `ROLE_CONTROL` / `Look4Connection` on backoff expiry without
    /// inflating `enable_failure_count`, logging once if the final attempt still fails.
    async fn handle_detection_retry(self, attempt: u8) {
        debug_assert!(self.state().can_retry_detection());
        let _ = self.retry_pending_detection(DetectOpts::BACKGROUND_RETRY).await;
        if self.state().can_retry_detection() && self.is_detection_retry_exhausted() {
            log::error!(
                "Detection retry exhausted after {attempt} attempt(s); leaving detection_pending set"
            );
        }
    }

    /// Prepares `Unattached` hardware (`ROLE_CONTROL`, sink path, and discharge) after any forced
    /// or natural teardown, leaving `outcome.role_err` for the caller's detection-failure policy.
    pub(crate) async fn apply_unattached_hw(
        self,
        detached_from: Option<PowerRole>,
    ) -> crate::power::ReconcileOutcome {
        debug_assert!(!self.state().runner.hw.is_any_source_enabled());
        let (vbus, plan) = self.plan_unattached_power(detached_from).await;
        let target = self.state().machine.unattached_role_control();
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: Some(RoleTarget::Unattached(Target::retry(target))),
                sink: plan.close_sink.then_some(Target::once(false)),
                discharge: Some(Target::once(plan.arm_discharge)),
                ..DesiredHw::default()
            })
            .await;
        self.finish_unattached_power_tracking(detached_from, vbus, plan);
        if outcome.role_err.is_none() {
            self.state().clear_vconn_recovery_hold();
        }
        outcome
    }

    /// Rewrites `ROLE_CONTROL::FORCE_OPEN` (and optionally closes an unclosed disabled sink path or
    /// clears pending attached controller state once sourcing is off) while disabled.
    async fn reconcile_disabled_hw(self, sync: DisabledSync) -> Result<()> {
        debug_assert!(self.is_disabled());
        let full = matches!(sync, DisabledSync::Full);
        let (needs_role, needs_sink, needs_clear) = {
            let state = self.state();
            (
                !state.runner.hw.role_sync.is_role_synced(),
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
        if !needs_role && !needs_sink {
            return clear_err.map_or(Ok(()), Err);
        }
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: needs_role
                    .then_some(RoleTarget::Disabled(Target::retry(RoleControl::FORCE_OPEN))),
                sink: needs_sink.then_some(Target::retry(false)),
                ..DesiredHw::default()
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

    /// Invokes [`Typec::on_partner_detached`] and clears `committed_callback`.
    pub(crate) async fn notify_detached(self) {
        self.on_partner_detached(self.wake_lease).await;
        self.state().runner.committed_callback = None;
    }

    /// Cuts any sourced VBUS/VCONN and arms residual discharge; if stopping sourcing fails,
    /// enters `Disabled` and forces `ROLE_CONTROL` open before running [`Self::notify_detached`]
    /// when `was_attached` is `true` (so external Source VBUS is disabled promptly before
    /// detaching). Returns `false` if sourcing stayed stuck.
    pub(crate) async fn cut_source_and_detach_or_disable(
        self,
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
    pub(crate) async fn handle_set_port_type(self, port_type: PortType) -> Result<()> {
        enum PortTypeChange {
            DeferUntilUnattached,
            RepresentUnattached,
            TearDownSource { was_attached: bool },
        }

        let change = {
            let mut state = self.state();
            let prev = state.machine.port_type;
            let same_role_kind = prev.is_drp() == port_type.is_drp();
            let unattached_synced = state.machine.is_disabled()
                || !state.machine.typec_state().is_unattached()
                || (state.runner.hw.role_sync == RoleSync::Synced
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
            if state.machine.typec_state() == crate::port::TypecState::ErrorRecovery {
                state.runner.error_recovery_resample = true;
                let retained = state.runner.error_recovery_timer.retain_active(self.wake_lease);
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
                self.state().runner.detection_retry.clear();
                let target = self.state().machine.unattached_role_control();
                let outcome = self
                    .reconcile_hw(DesiredHw {
                        role: Some(RoleTarget::Unattached(Target::retry(target))),
                        ..DesiredHw::default()
                    })
                    .await;
                if let Some(e) = outcome.role_err {
                    self.record_detection_failure(true);
                    return Err(e);
                }
                self.on_unattached().await;
                self.finish_unattached_detection(DetectOpts::LIFECYCLE).await
            }
            PortTypeChange::TearDownSource { was_attached } => {
                if !self.cut_source_and_detach_or_disable(was_attached, "on port type change").await
                {
                    return Err(anyhow::anyhow!(STUCK_VBUS_DISABLED_ERR));
                }
                self.enter_error_recovery(true, ErrorRecoveryReason::PortTypeChange).await
            }
        }
    }

    /// Cuts active or boot-unknown VCONN (via `ensure_vconn_off`, matching `cut_sourced_power`)
    /// and active or boot-unknown Source VBUS (via `ensure_vbus_source_off`, matching
    /// `ensure_boot_sources_off`) before `FORCE_OPEN`.
    async fn stop_sources_for_disable(self) -> DisableSourceCut {
        let (was_sourcing_session, was_sourcing_hw, vconn_unknown, vbus_unknown) = {
            let state = self.state();
            (
                state.machine.typec_state().is_sourcing_vbus()
                    || state.runner.hw.is_any_source_enabled(),
                state.runner.hw.is_source_enabled(),
                state.runner.hw.vconn == SourceState::Unknown && state.machine.vconn_source,
                state.runner.hw.vbus_source == SourceState::Unknown,
            )
        };
        if !was_sourcing_session && !vconn_unknown && !vbus_unknown {
            return DisableSourceCut { all_off: true, vbus_cut: false };
        }
        let vconn_off = self.ensure_vconn_off().await.is_ok();
        let vbus_off = self.ensure_vbus_source_off().await.is_ok();
        DisableSourceCut { all_off: vconn_off && vbus_off, vbus_cut: was_sourcing_hw && vbus_off }
    }

    async fn bleed_source_and_detach(self, vbus_cut: bool, was_attached: bool, context: &str) {
        if vbus_cut {
            let _ = self.arm_residual_vbus_discharge(context).await;
        }
        if was_attached {
            self.notify_detached().await;
        }
    }

    async fn handle_failed_force_open(self, err: anyhow::Error, vbus_cut: bool) -> anyhow::Error {
        enum FailedSourceDisable {
            HoldPartner,
            EnterUnattached,
        }

        log::error!("Failed to disable the port: {err:?}");
        let tear_down_source = {
            let mut state = self.state();
            state.machine.telemetry.disable_failure_count += 1;
            if state.machine.typec_state().is_sourcing_vbus() {
                let disconnecting =
                    state.machine.debounce_timer() == Some(DebounceTimer::SrcDisconnect);
                let was_attached = state.begin_forced_detach();
                debug_assert!(was_attached);
                Some(if disconnecting {
                    state.reset_connection();
                    state.runner.hw.role_sync.mark_detection_pending();
                    FailedSourceDisable::EnterUnattached
                } else {
                    state.hold_detached_source();
                    FailedSourceDisable::HoldPartner
                })
            } else {
                None
            }
        };
        let was_attached = tear_down_source.is_some();
        let context = if was_attached {
            "after failed Source port disable"
        } else {
            "after failed port disable"
        };
        self.bleed_source_and_detach(vbus_cut, was_attached, context).await;
        if let Some(teardown) = tear_down_source {
            if matches!(teardown, FailedSourceDisable::EnterUnattached) {
                self.on_unattached().await;
            }
        } else {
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
    /// stay unchanged (unless stopping sourcing failed), while an active Source session bleeds
    /// residual VBUS, detaches to stop external Source VBUS, and holds a steady Sink in
    /// `AttachWait.SRC` (`Held`) (or resets an already-disconnecting Source session to `Unattached`)
    /// until CC changes or disable is retried.
    pub(crate) async fn disable_port(self, reply: oneshot::Sender<Result<()>>) -> CommandReplies {
        if self.state().machine.is_disabled() {
            let (mut replies, try_cut) = {
                let mut state = self.state();
                let replies =
                    state.cancel_enable_hold("port disabled before tErrorRecovery elapsed");
                (replies, state.runner.hw.is_any_source_enabled())
            };
            let res = if try_cut
                && !self.try_cut_stuck_sources_while_disabled("after disabling the port").await
            {
                self.state().machine.disabled_reason = Some(DisabledReasonLabel::SourceStuck);
                let _ = self.reconcile_disabled_hw(DisabledSync::Full).await;
                Err(anyhow::anyhow!(STUCK_VBUS_DISABLED_ERR))
            } else {
                self.state().machine.disabled_reason = Some(DisabledReasonLabel::Requested);
                self.reconcile_disabled_hw(DisabledSync::Full).await
            };
            replies.push((reply, res));
            return replies;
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
            return vec![(reply, Err(anyhow::anyhow!(STUCK_VBUS_DISABLED_ERR)))];
        }
        let force_open_res = match self.ensure_attached_cleared().await {
            Ok(()) => self.commit_role_control(RoleControl::FORCE_OPEN).await,
            Err(e) => Err(e),
        };
        if let Err(e) = force_open_res {
            return vec![(reply, Err(self.handle_failed_force_open(e, cut.vbus_cut).await))];
        }
        // Evaluated before transitioning to `Disabled`, while `allows_vsafe0v_disarm()` and
        // `is_sourcing_vbus()` still describe the session just ended.
        let (was_attached, was_sourcing, disarm_failed_in_sink_session) = {
            let mut state = self.state();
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
                sink: Some(Target::retry(false)),
                discharge: (!was_sourcing && disarm_failed_in_sink_session)
                    .then_some(Target::once(false)),
                ..DesiredHw::default()
            })
            .await;
        self.maybe_start_vsafe0v_timer("after disabling the port").await;
        self.on_port_disabled(
            DisableReason::Requested { detached_partner: was_attached },
            self.wake_lease,
        )
        .await;
        vec![(reply, outcome.sink_err.map_or(Ok(()), Err))]
    }

    /// Stops any unknown boot or stuck VBUS/VCONN source during port enable, bleeding residual
    /// voltage if a known source was cut and recording `enable_failure_count` on error.
    async fn stop_stuck_sources_for_enable(self) -> Result<()> {
        if let Err(err) = self.ensure_boot_sources_off().await {
            self.state().machine.telemetry.enable_failure_count += 1;
            return Err(err);
        }
        if !self.state().runner.hw.is_any_source_enabled() {
            return Ok(());
        }
        if !self.try_cut_stuck_sources_while_disabled("after stopping sources on port enable").await
        {
            let mut state = self.state();
            state.machine.telemetry.enable_failure_count += 1;
            state.machine.disabled_reason = Some(DisabledReasonLabel::SourceStuck);
            return Err(anyhow::anyhow!(STUCK_VBUS_DISABLED_ERR));
        }
        Ok(())
    }

    /// Re-enables the port by restoring the [`PortType`]'s `ROLE_CONTROL`.
    ///
    /// Keeps CC open for any remaining `tErrorRecovery` (R2.5 §4.5.2.2.1) via a non-blocking
    /// [`TimerKind::EnableHold`] timer so [`Self::disable_port`], [`Self::recover_from_reset`],
    /// VBUS alerts, and discharge timeouts run without waiting behind the hold.
    pub(crate) async fn enable_port(self, reply: oneshot::Sender<Result<()>>) -> CommandReplies {
        if !self.state().machine.is_disabled() {
            let res = if self.state().runner.hw.role_sync != RoleSync::Synced {
                self.state().runner.detection_retry.clear();
                let boot_res = self.ensure_boot_sources_off().await;
                let res = match boot_res {
                    Ok(()) => self.retry_pending_detection(DetectOpts::LIFECYCLE).await,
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
            return vec![(reply, res)];
        }

        // Stop any boot-unknown or stuck VBUS/VCONN source before entering `EnableHold`: a Disabled
        // port shall not drive VBUS (R2.5 §4.5.2.2.1.1, p.179) or VCONN, whereas `tErrorRecovery`
        // gates only re-presenting CC terminations.
        if let Err(err) = self.stop_stuck_sources_for_enable().await {
            return vec![(reply, Err(err))];
        }

        enum EnableAction {
            ArmHold,
            FinishNow(Option<zx::EventPair>),
        }

        let action = {
            let mut state = self.state();
            if let Some(until) = state.runner.pending_enable_until {
                if until > fasync::BootInstant::now() {
                    let _ = state.runner.enable_hold_timer.retain_active(self.wake_lease);
                    state.runner.pending_enable_waiters.push(reply);
                    return Vec::new();
                }
                let rescued = state.runner.enable_hold_timer.take_wake_lease_and_clear();
                state.runner.pending_enable_until = None;
                state.runner.pending_enable_waiters.push(reply);
                EnableAction::FinishNow(rescued)
            } else if let Some(hold_until) = state
                .runner
                .disabled_at
                .map(|at| at + state.error_recovery_duration(&self.port().config))
                && hold_until > fasync::BootInstant::now()
            {
                state.runner.pending_enable_until = Some(hold_until);
                state.runner.pending_enable_waiters.push(reply);
                EnableAction::ArmHold
            } else {
                state.runner.pending_enable_waiters.push(reply);
                EnableAction::FinishNow(None)
            }
        };

        match action {
            EnableAction::ArmHold => {
                self.arm_timer(TimerKind::EnableHold);
                Vec::new()
            }
            EnableAction::FinishNow(rescued) => {
                let turn = self.with_wake_lease(self.wake_lease.or(rescued.as_ref()));
                turn.finish_enable_port_hold().await
            }
        }
    }

    async fn finish_enable_port_hold(self) -> CommandReplies {
        self.state().runner.pending_enable_until = None;
        let res = self.finish_enable_port().await;
        self.state().take_enable_waiters(res)
    }

    async fn finish_enable_port(self) -> Result<()> {
        if !self.state().machine.is_disabled() {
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
        self.on_port_enabling(self.wake_lease).await;
        // Read `target` while `is_disabled()` stays `true` until hardware accepts the restored
        // terminations (`finish_unattached_detection` re-samples `CC_STATUS` afterwards).
        let target = self.state().machine.unattached_role_control();
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: Some(RoleTarget::Unattached(Target::once(target))),
                ..DesiredHw::default()
            })
            .await;
        if let Some(e) = outcome.role_err {
            log::error!("Failed to enable the port: {e:?}");
            {
                let mut state = self.state();
                state.runner.hw.role_sync = RoleSync::ResetUnsynced;
                state.machine.telemetry.enable_failure_count += 1;
                state.machine.disabled_reason = Some(DisabledReasonLabel::EnableFailed);
            }
            self.maybe_start_vsafe0v_timer("after failed port enable").await;
            self.on_port_disabled(DisableReason::EnableFailed, self.wake_lease).await;
            return Err(e);
        }
        {
            let mut state = self.state();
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
        self.on_unattached().await;
        let look_res = self.finish_unattached_detection(DetectOpts::LIFECYCLE).await;
        self.maybe_start_vsafe0v_timer("after enabling the port").await;
        look_res
    }

    /// Restores the port after a controller register reset returned its registers to defaults.
    pub(crate) async fn recover_from_reset(self) -> Result<()> {
        struct ResetSnapshot {
            was_attached: bool,
            was_sourcing: bool,
            source_confirmed_off_before_reset: bool,
            vconn_confirmed_off_before_reset: bool,
            was_sourcing_vconn_before_reset: bool,
            was_sourcing_any: bool,
            was_discharging: bool,
            rescued_lease: Option<zx::EventPair>,
            enable_lease: Option<zx::EventPair>,
        }

        let ResetSnapshot {
            was_attached,
            was_sourcing,
            source_confirmed_off_before_reset,
            vconn_confirmed_off_before_reset,
            was_sourcing_vconn_before_reset,
            was_sourcing_any,
            was_discharging,
            rescued_lease,
            enable_lease,
        } = {
            let mut state = self.state();
            let debounce_lease = state.runner.timer.take_wake_lease_and_clear();
            let vsafe0v_lease = state.take_vsafe0v_lease();
            let err_rec_lease = state.runner.error_recovery_timer.take_wake_lease_and_clear();
            let was_sourcing = state.machine.typec_state().is_sourcing_vbus()
                || state.runner.hw.is_source_enabled();
            let source_confirmed_off_before_reset = state.runner.hw.is_source_confirmed_off()
                && !state.machine.typec_state().is_sourcing_vbus();
            let vconn_confirmed_off_before_reset = !state.machine.vconn_source
                || (state.runner.hw.is_vconn_confirmed_off()
                    && !state.machine.should_source_vconn());
            let was_sourcing_vconn_before_reset = state.runner.was_sourcing_vconn;
            let was_sourcing_any = was_sourcing || state.runner.hw.is_vconn_enabled();
            let was_discharging = state.can_disarm_vsafe0v();
            let was_attached = state.detach_and_reset_connection();
            // The reset restored hardware defaults that the recorded state no longer describes.
            // Not closed with `DisableSinkVbus` on an enabled port, because that would also
            // discharge the VBUS a partner may still supply (TCPCI Rev 2.0 Ver 1.3 Table 4-27); a
            // new attach reopens the path.
            state.runner.hw.invalidate_after_controller_reset();
            let discharge_lease = state.runner.discharge_timer.take_wake_lease_and_clear();
            let enable_lease = state.runner.enable_hold_timer.take_wake_lease_and_clear();
            let rescued_lease =
                debounce_lease.or(vsafe0v_lease).or(discharge_lease).or(err_rec_lease);
            ResetSnapshot {
                was_attached,
                was_sourcing,
                source_confirmed_off_before_reset,
                vconn_confirmed_off_before_reset,
                was_sourcing_vconn_before_reset,
                was_sourcing_any,
                was_discharging,
                rescued_lease,
                enable_lease,
            }
        };
        let actor = self.with_wake_lease(self.wake_lease.or(rescued_lease.as_ref()));
        log::warn!("Recovering from a port controller register reset");
        // Cut any VCONN/VBUS source before partner teardown or `on_port_reset` (typically
        // controlled by an external regulator unaffected by the controller reset), and retry after
        // `on_port_reset` if the cut depended on controller registers restored by the hook.
        let _ = actor.ensure_vconn_off().await;
        let _ = actor.ensure_vbus_source_off().await;
        if was_attached {
            actor.notify_detached().await;
        }
        // Let the driver restore cleared controller configuration (such as fault clears or bus
        // enables) before writing power-path or `ROLE_CONTROL` registers.
        let is_disabled = actor.state().machine.is_disabled();
        actor.on_port_reset(is_disabled, actor.wake_lease).await;
        // Retry for external VCONN switches unaffected by the TCPC register reset.
        let _ = actor.ensure_vconn_off().await;
        if !actor.state().runner.hw.is_source_confirmed_off() {
            let _ = actor.ensure_vbus_source_off().await;
        }
        let mut vbus_off = actor.state().runner.hw.is_source_confirmed_off();
        if !vbus_off && source_confirmed_off_before_reset {
            log::warn!(
                "Failed to confirm VBUS sourcing off after register reset; \
                 keeping confirmed-off state"
            );
            actor.state().runner.hw.vbus_source = SourceState::Off;
            vbus_off = true;
        }
        let mut vconn_off =
            !actor.state().machine.vconn_source || actor.state().runner.hw.is_vconn_confirmed_off();
        if vconn_confirmed_off_before_reset {
            let mut state = actor.state();
            if !vconn_off {
                log::warn!(
                    "Failed to confirm VCONN sourcing off after register reset; \
                     keeping confirmed-off state"
                );
                state.runner.hw.vconn = SourceState::Off;
                vconn_off = true;
            }
            state.runner.was_sourcing_vconn = was_sourcing_vconn_before_reset;
        }
        let source_off = vbus_off && vconn_off;
        if !source_off && !actor.is_disabled() {
            if vbus_off && was_sourcing {
                let _ = actor.arm_residual_vbus_discharge("after a register reset").await;
            }
            actor
                .disable_while_sourcing(if was_attached {
                    StuckSourceDetach::AlreadyDetached
                } else {
                    StuckSourceDetach::NoPartner
                })
                .await;
            return Err(anyhow::anyhow!(STUCK_VBUS_DISABLED_ERR));
        }
        if !source_off && actor.is_disabled() {
            let mut state = actor.state();
            if !was_sourcing_any {
                state.machine.telemetry.source_stuck_count += 1;
            }
            state.machine.disabled_reason = Some(DisabledReasonLabel::SourceStuck);
        }
        let rearm_discharge = vbus_off && (was_sourcing || was_discharging);
        let bleed =
            rearm_discharge && actor.should_bleed_residual_vbus("after a register reset").await;
        let discharge = if bleed { Target::once(true) } else { Target::retry(false) };
        let res = if actor.is_disabled() {
            // Disabled forces `FORCE_OPEN` and closes the sink path before restoring/disarming
            // discharge; enabled updates discharge first and either pulses `ErrorRecovery` (when
            // `reset_error_recovery` is enabled) or writes `PortType`'s `ROLE_CONTROL` directly so
            // fixed-`Rd` and bus-powered ports can recover cleanly.
            debug_assert!(!actor.state().runner.hw.needs_clear_attached);
            let outcome = actor
                .reconcile_hw(DesiredHw {
                    role: Some(RoleTarget::Disabled(Target::retry(RoleControl::FORCE_OPEN))),
                    sink: Some(Target::retry(false)),
                    discharge: Some(discharge),
                    ..DesiredHw::default()
                })
                .await;
            let rearm_enable_hold = {
                let mut state = actor.state();
                let now = fasync::BootInstant::now();
                // The reset briefly presented the controller's power-on default terminations (TCPCI
                // Table 4-17) even if rewriting `FORCE_OPEN` failed, so refresh the `tErrorRecovery`
                // hold unconditionally while disabled.
                state.runner.disabled_at = Some(now);
                // `enable_port` cuts any stuck source before entering `EnableHold`, so
                // `pending_enable_until.is_some()` implies `source_off`.
                debug_assert!(source_off || state.runner.pending_enable_until.is_none());
                if state.runner.pending_enable_until.is_some() {
                    state.runner.pending_enable_until =
                        Some(now + state.error_recovery_duration(&actor.port().config));
                }
                if let Some(ref e) = outcome.role_err {
                    log::error!(
                        "Failed to rewrite ROLE_CONTROL {:?} after a register reset: {e:?}",
                        RoleControl::FORCE_OPEN
                    );
                    state.machine.telemetry.disable_failure_count += 1;
                } else if source_off {
                    state.machine.telemetry.reset_recovery_count += 1;
                }
                state.runner.pending_enable_until.is_some()
            };
            if rearm_enable_hold {
                actor
                    .with_wake_lease(enable_lease.as_ref().or(actor.wake_lease))
                    .arm_timer(TimerKind::EnableHold);
            }
            outcome.role_err.or(outcome.sink_err).map_or(Ok(()), Err)
        } else if actor.port().config.reset_error_recovery {
            let _ = actor
                .reconcile_hw(DesiredHw { discharge: Some(discharge), ..DesiredHw::default() })
                .await;
            let recovery_res =
                actor.enter_error_recovery(true, ErrorRecoveryReason::RegisterReset).await;
            match &recovery_res {
                Err(e) => {
                    log::error!("Failed to enter ErrorRecovery after a register reset: {e:?}");
                }
                Ok(()) => {
                    actor.state().machine.telemetry.reset_recovery_count += 1;
                }
            }
            recovery_res
        } else {
            let target = actor.state().machine.unattached_role_control();
            let outcome = actor
                .reconcile_hw(DesiredHw {
                    role: Some(RoleTarget::Unattached(Target::retry(target))),
                    discharge: Some(discharge),
                    ..DesiredHw::default()
                })
                .await;
            if let Some(e) = outcome.role_err {
                actor.record_detection_failure(true);
                actor.arm_timer(TimerKind::Debounce { allow_recovery: true });
                log::error!("Failed to restore Unattached after a register reset: {e:?}");
                Err(e)
            } else {
                actor.on_unattached().await;
                let recovery_res = actor.finish_unattached_detection(DetectOpts::LIFECYCLE).await;
                match &recovery_res {
                    Err(e) => {
                        log::error!("Failed to restore Unattached after a register reset: {e:?}");
                    }
                    Ok(()) => {
                        actor.state().machine.telemetry.reset_recovery_count += 1;
                    }
                }
                recovery_res
            }
        };
        actor.maybe_start_vsafe0v_timer("after a register reset").await;
        if res.is_ok() && !source_off {
            return Err(anyhow::anyhow!(STUCK_VBUS_DISABLED_ERR));
        }
        res
    }

    async fn handle_vsafe0v_expired(self) {
        match self.is_vbus_safe0v().await {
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

    /// Logs a failed timeout disarm and, on the first window (`allow_retry`), re-arms
    /// `discharge_timer` once (without holding a wake lease across the retry window, and without
    /// looping indefinitely on a dead bus).
    fn handle_discharge_timeout_disarm_error(
        self,
        allow_retry: bool,
        already_counted: bool,
        what: &str,
        err: anyhow::Error,
    ) {
        if allow_retry {
            log::warn!("Failed to {what}; re-arming discharge timeout once: {err:?}");
            self.without_wake_lease().arm_timer(TimerKind::DischargeTimeout(
                DischargeTimeoutKind::DisarmRetry { already_counted },
            ));
        } else {
            log::error!("Failed to {what} after retry: {err:?}");
        }
    }

    /// Ends a VBUS discharge that has not reached `vSafe0V` within `discharge_timeout`; in
    /// `AttachWait.SRC` or `TryWait.SRC`, exits through `ErrorRecovery` once and holds a Sink
    /// partner (`HoldReason::DischargeTimeout`) on a second consecutive timeout (or resets via
    /// `ErrorRecovery` if no attachable Sink remains; R2.5 §4.5.2.2.8.2).
    async fn handle_discharge_timeout(self, kind: DischargeTimeoutKind) {
        let (allow_retry, already_counted) = match kind {
            DischargeTimeoutKind::Initial => (true, false),
            DischargeTimeoutKind::DisarmRetry { already_counted } => (false, already_counted),
        };
        if !self.state().machine.allows_vsafe0v_disarm() {
            if self.state().runner.hw.vbus_discharge.is_enabled()
                && let Err(e) = self.disarm_vbus_discharge().await
            {
                self.handle_discharge_timeout_disarm_error(
                    allow_retry,
                    already_counted,
                    "retry disarming VBUS discharge",
                    e,
                );
            }
            return;
        }
        match self.is_vbus_safe0v().await {
            Ok(true) => {
                // VBUS reached `vSafe0V` without a completed `vSafe0V` debounce, so finish discharge
                // as the `vSafe0V` debounce would while forwarding any wake lease held across
                // discharge, and qualify any unheld `AttachWait.SRC` waiting on `vSafe0V`.
                let disarm_ok = if self.state().runner.hw.vbus_discharge.is_enabled() {
                    match self.complete_vsafe0v_discharge().await {
                        Ok(()) => true,
                        Err(e) => {
                            self.handle_discharge_timeout_disarm_error(
                                allow_retry,
                                already_counted,
                                "disarm VBUS discharge at vSafe0V",
                                e,
                            );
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
                self.handle_discharge_timeout_disarm_error(
                    allow_retry,
                    already_counted || needs_bound,
                    "stop VBUS discharge after the discharge timeout",
                    e,
                );
                if !needs_bound {
                    return;
                }
            }
        } else {
            log::warn!("VBUS did not reach vSafe0V within the discharge timeout");
        }
        if !already_counted {
            self.state().machine.telemetry.discharge_timeout_count += 1;
        }
        if needs_bound {
            self.on_source_wait_vsafe0v_timeout().await;
        }
    }

    /// Re-samples `CC_STATUS` once after `Unattached` handling so a partner still presenting its
    /// termination re-enters `AttachWait`.
    async fn resample_cc_in_unattached(self) -> Option<Step> {
        let settle_until = {
            let state = self.state();
            if state.machine.is_disabled() {
                return None;
            }
            let is_static_role = state.runner.hw.role_control.is_some_and(|rc| !rc.drp);
            let settle = self.port().config.role_control_settle;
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
        if self.is_disabled() {
            return None;
        }
        self.state().runner.hw.last_role_write_at = None;
        match self.read_cc_status().await {
            Ok(cc) => {
                let now = fasync::BootInstant::now().into_zx();
                let step = {
                    let mut state = self.state();
                    if state.machine.is_disabled() {
                        return None;
                    }
                    state.transition(Event::CcChanged(cc), now)
                };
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
    async fn enter_attach_wait(self, role: PowerRole) {
        debug_assert!(!self.state().runner.hw.is_any_source_enabled());
        let (sink, discharge, desired_role) = if role == PowerRole::Source {
            self.state()
                .runner
                .discharge_timer
                .clear_if(|k| matches!(k, DischargeTimeoutKind::DisarmRetry { .. }));
            // Apply a discharge load when entering `AttachWait.SRC` above `vSafe0V` so residual
            // VBUS reaches `vSafe0V` within `tVsafe0V` (USB Type-C R2.5 §4.5.2.2.8.1).
            let bleed = self.should_bleed_residual_vbus("on AttachWait.SRC").await;
            let state = self.state();
            (
                Some(Target::once(false)),
                bleed.then_some(Target::once(true)),
                state.runner.hw.attach_wait_role_fix(role),
            )
        } else {
            // `AttachWait.SNK` skips `COMMAND.DisableSinkVbus` (`0x44`), which also discharges
            // VBUS to `vSafe0V` (TCPCI Rev 2.0 Ver 1.3 §4.4.8 Table 4-27), so re-detection never
            // discharges a still-present Source partner's VBUS, and disarms discharge so it never
            // clamps partner VBUS.
            let state = self.state();
            (None, Some(Target::once(false)), state.runner.hw.attach_wait_role_fix(role))
        };
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: desired_role.map(|r| RoleTarget::BeforePower(Target::once(r))),
                sink,
                discharge,
                ..DesiredHw::default()
            })
            .await;
        if let Some(e) = outcome.role_err {
            log::debug!("Deferring {role:?} ROLE_CONTROL fix from AttachWait to attach: {e:?}");
        }
    }

    /// Commits hardware VBUS routing and `ROLE_CONTROL`, and invokes [`Typec::on_partner_attached`],
    /// holding the partner (and cutting any VBUS this port began sourcing) if any required step
    /// fails.
    async fn attach_partner(self, role: PowerRole) -> Result<()> {
        let desired_role = desired_attach_role(&self.state(), role);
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
                        role: desired_role.map(|r| RoleTarget::BeforePower(Target::retry(r))),
                        sink: Some(Target::retry(false)),
                        discharge: Some(Target::retry(false)),
                    })
                    .await?;
                    // Clear any cold-boot or previously failed `clear_attached` state even when
                    // `desired_role` is `None` (static `Rp/Rp`), before configuring attached state.
                    self.ensure_attached_cleared().await?;
                    let orientation = self.orientation().ok_or_else(|| {
                        anyhow::anyhow!(
                            "Attached.SRC requires resolved CC orientation before configure_attached"
                        )
                    })?;
                    configured_attached = true;
                    self.apply_configure_attached(
                        "configure attached Source controller state",
                        PowerRole::Source,
                        orientation,
                    )
                    .await?;
                    // Enable VCONN before VBUS (R2.5 Table 4-32 Note 1, TCPCI Figure 4-24).
                    let vconn_orientation = self.state().machine.vconn_orientation();
                    if let Some(orientation) = vconn_orientation {
                        self.enable_vconn(orientation).await?;
                    }
                    // Single attempt: `set_vbus_source(true)` runs a recovery cut on error.
                    self.set_vbus_source(true).await?;
                }
                PowerRole::Sink => {
                    let outcome = self
                        .reconcile_hw(DesiredHw {
                            role: desired_role.map(|r| RoleTarget::BeforePower(Target::retry(r))),
                            sink: Some(Target::retry(true)),
                            discharge: Some(Target::retry(false)),
                        })
                        .await;
                    if let Some(ref e) = outcome.role_err {
                        log::warn!("Failed to commit Sink ROLE_CONTROL: {e:?}");
                        self.state().machine.telemetry.sink_role_commit_failure_count += 1;
                    }
                    if let Some(e) = outcome.sink_err {
                        return Err(e);
                    }
                    if outcome.role_err.is_none()
                        && let Some(orientation) = self.orientation()
                    {
                        if self.ensure_attached_cleared().await.is_ok() {
                            configured_attached = true;
                            if let Err(e) = self
                                .apply_configure_attached(
                                    "configure attached Sink controller state",
                                    PowerRole::Sink,
                                    orientation,
                                )
                                .await
                            {
                                log::warn!(
                                    "Failed to configure attached Sink controller state: {e:?}"
                                );
                            }
                        } else {
                            log::warn!(
                                "Skipping attached Sink controller configuration after clear_attached failure"
                            );
                        }
                    }
                }
            }
            let partner = self.state().attach_info(role);
            self.on_partner_attached(partner, self.wake_lease).await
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
                // (`had_vbus`), whereas `set_vbus_source(true)` failure rolls state back to `Off`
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

    /// Applies `step` on the actor: dispatches hardware callbacks and arms any debounce timer
    /// requested by [`crate::state::Machine::debounce_timer`].
    ///
    /// On the background timer path, callback errors are logged and rolled back internally; caller
    /// paths receive attach errors through [`Result`], and initial sync
    /// (`exec.propagate_unattached_err`) also surfaces `Unattached` `ROLE_CONTROL` /
    /// `Look4Connection` failures while runtime detach transitions stay best-effort.
    async fn execute_step(self, step: Step, exec: StepExec) -> Result<()> {
        let Step::Advanced(mut next_effect) = step else {
            return Ok(());
        };
        let mut attach_res = Ok(());

        loop {
            if let Some(effect) = next_effect {
                match effect {
                    Effect::EnterAttachWait(role) => self.enter_attach_wait(role).await,
                    Effect::EnterUnattached { detached_from, resample_cc } => {
                        if detached_from.is_some() {
                            // The partner is gone: cut and discharge sourced VBUS before tearing
                            // down the session (R2.5 §4.5.2.2.9.2).
                            let cut_ok = self.cut_sourced_power("on Source detach").await;
                            if !cut_ok && !self.is_disabled() {
                                // Neither `Unattached` nor a new `AttachWait` may follow while VBUS
                                // is still on; `disable_while_sourcing` enters `Disabled`, forces
                                // CC open, and invokes `on_partner_detached` then
                                // `on_port_disabled`.
                                self.disable_while_sourcing(StuckSourceDetach::DetachNow).await;
                                return attach_res;
                            }
                            if let Err(e) = self.set_vbus_sink(false).await {
                                log::error!("Failed to close VBUS sink path on detach: {e:?}");
                            }
                            self.notify_detached().await;
                        }
                        if self.is_disabled() {
                            self.arm_timer(TimerKind::Debounce {
                                allow_recovery: exec.allow_recovery,
                            });
                            return attach_res;
                        }
                        // `Unattached` updates the sink path, VBUS discharge, and `ROLE_CONTROL`
                        // before `run_unattached_detection` re-samples static (`DRP = 0`) roles
                        // or starts connection detection (`Look4Connection`). Runtime transitions
                        // remain best-effort (`detection_pending` triggers retry);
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
                        if self.state().runner.hw.role_sync.is_role_synced() {
                            self.on_unattached().await;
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
                        self.on_sink_rp_changed(rp, self.wake_lease).await;
                    }
                    Effect::EnterTrySnk => {
                        // `Try.SNK` drives no VBUS, stops `AttachWait.SRC` discharge so it does not
                        // fight a Source-switching partner, and presents `Rd` on both pins (R2.5
                        // §4.5.2.2.12.1); a failed `ROLE_CONTROL` write counts in
                        // `enable_failure_count` and still falls through after `tDRPTry` +
                        // `tTryCCDebounce`.
                        let outcome = self
                            .reconcile_hw(DesiredHw {
                                role: Some(RoleTarget::BeforePower(Target::retry(
                                    RoleControl::STATIC_RD,
                                ))),
                                discharge: Some(Target::retry(false)),
                                ..DesiredHw::default()
                            })
                            .await;
                        if let Some(e) = outcome.role_err {
                            self.record_detection_failure(true);
                            log::warn!("Failed to set ROLE_CONTROL on Try.SNK: {e:?}");
                        }
                    }
                    Effect::ProbeTrySnkSinglePinRd(probe_role) => {
                        // Library extension deviating from R2.5 §4.5.2.2.12.1 (`Rd/Rd`): switch
                        // once to single-pin `Rd` during live-VBUS polling so a partner holding
                        // VBUS without exposing `Rp` under dual `Rd` can answer `SNK.Rp`.
                        let outcome = self
                            .reconcile_hw(DesiredHw {
                                role: Some(RoleTarget::BeforePower(Target::retry(probe_role))),
                                ..DesiredHw::default()
                            })
                            .await;
                        if let Some(e) = outcome.role_err {
                            self.record_detection_failure(true);
                            log::warn!("Failed to set single-pin Rd on Try.SNK: {e:?}");
                        }
                    }
                    Effect::EnterTryWaitSrc => {
                        // `TryWait.SRC` presents `Rp` like `Unattached.SRC` (R2.5 §4.5.2.2.13.1),
                        // with toggling off, for `tDRPTry` unless `SRC.Rd` is present, and bleeds
                        // sub-`vVBUSPresent` residual VBUS toward `vSafe0V` bounded by
                        // `discharge_timeout`. Live 5 V partner VBUS skips hardware discharge so
                        // a Source-switching partner is not clamped, while keeping the unarmed
                        // `DischargeTimeout` bound active. Write `Rp/Rp` first; if the role write
                        // fails, skip arming residual discharge while still bounding `vSafe0V`.
                        let rp = self.port_type().role_control().resolved(PowerRole::Source, None);
                        let role_outcome = self
                            .reconcile_hw(DesiredHw {
                                role: Some(RoleTarget::BeforePower(Target::retry(rp))),
                                ..DesiredHw::default()
                            })
                            .await;
                        if let Some(ref e) = role_outcome.role_err {
                            self.record_detection_failure(true);
                            log::warn!("Failed to set ROLE_CONTROL on TryWait.SRC: {e:?}");
                        }
                        self.reconcile_try_wait_src_vbus("on TryWait.SRC").await;
                    }
                }
            }
            self.arm_timer(TimerKind::Debounce { allow_recovery: exec.allow_recovery });
            return attach_res;
        }
    }
}

/// Runs `op`, logging at `warn!` and retrying once if the first attempt fails.
pub(crate) async fn retry_once<T, Fut>(action: &str, mut op: impl FnMut() -> Fut) -> Result<T>
where
    Fut: std::future::Future<Output = Result<T>> + Send,
{
    match op().await {
        Ok(val) => Ok(val),
        Err(err) => {
            log::warn!("Failed to {action}; retrying once: {err:?}");
            op().await
        }
    }
}

/// Async runner and debounce state paired with [`crate::state::Machine`] inside [`PortState`].
pub(crate) struct RunnerState {
    /// Sleeping debounce timer on `port.scope`.
    pub(crate) timer: TimerSlot,
    /// Sleeping non-blocking `tErrorRecovery` hold timer for pending `set_enabled(true)` calls.
    pub(crate) enable_hold_timer: TimerSlot,
    /// Sleeping non-blocking `tErrorRecovery` hold timer for `Phase::ErrorRecovery`.
    pub(crate) error_recovery_timer: TimerSlot,
    /// Whether `finish_error_recovery` should re-sample `CC_STATUS` on `ErrorRecovery ->
    /// Unattached`.
    pub(crate) error_recovery_resample: bool,
    /// Sleeping `vSafe0V` debounce timer on `port.scope`.
    pub(crate) vsafe0v_timer: TimerSlot,
    /// Sleeping discharge timeout timer on `port.scope`, cleared when discharge stops.
    pub(crate) discharge_timer: TimerSlot<DischargeTimeoutKind>,
    /// Sleeping bounded exponential-backoff timer and attempt counter for failed `Unattached`
    /// detection retries.
    pub(crate) detection_retry: DetectionRetrySlot,
    /// Cached hardware power-path and `ROLE_CONTROL` sync state.
    pub(crate) hw: HardwareState,
    /// Whether this port recently sourced VCONN (enforces 240 ms `tErrorRecovery` minimum until a
    /// non-VCONN `Unattached` or `ErrorRecovery` settle completes, R2.5 Table 4-34).
    pub(crate) was_sourcing_vconn: bool,
    /// When [`TypecExt::set_enabled`]`(false)` forced CC open, for the `tErrorRecovery` hold.
    pub(crate) disabled_at: Option<fasync::BootInstant>,
    /// Deadline until which an active non-blocking `EnableHold` keeps CC open.
    pub(crate) pending_enable_until: Option<fasync::BootInstant>,
    /// Callers awaiting [`TypecExt::set_enabled`]`(true)` while [`Self::enable_hold_timer`] waits.
    pub(crate) pending_enable_waiters: Vec<oneshot::Sender<Result<()>>>,
    /// Direction of an in-flight committed `on_partner_attached` or `on_partner_detached` callback.
    pub(crate) committed_callback: Option<DebounceDirection>,
    /// Whether the sequential actor task is currently running on `port.scope`.
    pub(crate) actor_running: bool,
    /// Pending actor commands executed in FIFO order on `port.scope`.
    pub(crate) queue: VecDeque<Command>,
    /// Test-only [`crate::testing::TypecTestExt::wait_for_debounce`] waiters woken once
    /// [`PortState::is_busy`] becomes `false`; kept un-gated so downstream driver unit tests can
    /// link the standard crate target.
    idle_waiters: Vec<oneshot::Sender<()>>,
}

impl RunnerState {
    pub(crate) const fn new() -> Self {
        Self {
            timer: TimerSlot::new(),
            enable_hold_timer: TimerSlot::new(),
            error_recovery_timer: TimerSlot::new(),
            error_recovery_resample: false,
            vsafe0v_timer: TimerSlot::new(),
            discharge_timer: TimerSlot::new(),
            detection_retry: DetectionRetrySlot::new(),
            hw: HardwareState::new(),
            was_sourcing_vconn: false,
            disabled_at: None,
            pending_enable_until: None,
            pending_enable_waiters: Vec::new(),
            committed_callback: None,
            actor_running: false,
            queue: VecDeque::new(),
            idle_waiters: Vec::new(),
        }
    }

    fn clear_timers(&mut self) {
        self.timer.clear();
        self.enable_hold_timer.clear();
        self.error_recovery_timer.clear();
        self.error_recovery_resample = false;
        self.vsafe0v_timer.clear();
        self.discharge_timer.clear();
        self.detection_retry.clear();
    }
}

/// Synchronized state of a [`crate::TypecPort`]: [`Machine`] paired with its async [`RunnerState`].
pub(crate) struct PortState {
    pub(crate) machine: Machine,
    pub(crate) runner: RunnerState,
}

impl PortState {
    pub(crate) const fn new(config: &TypecConfig) -> Self {
        Self { machine: Machine::from_config(config), runner: RunnerState::new() }
    }

    /// Returns the `tErrorRecovery` hold duration in effect: enforces the 240 ms minimum when the
    /// port was sourcing VCONN in the preceding state and `config.error_recovery > 0` (R2.5 Table
    /// 4-34).
    pub(crate) fn error_recovery_duration(&self, config: &PortConfig) -> zx::BootDuration {
        if config.error_recovery > zx::BootDuration::ZERO && self.runner.was_sourcing_vconn {
            config.error_recovery.max(crate::port::T_ERROR_RECOVERY_VCONN_MIN)
        } else {
            config.error_recovery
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
            role_control_synced: self.runner.hw.role_sync.is_role_synced(),
            detection_pending: self.is_detection_pending(),
            active_debounce_direction: self.active_direction(),
            busy: self.is_busy(),
        }
    }

    /// Captures an internal [`PortSnapshot`] combining [`TypecStatus`] and Inspect telemetry.
    pub(crate) fn snapshot(&self) -> PortSnapshot {
        PortSnapshot {
            status: self.status(),
            vbus_sink_enabled: self.runner.hw.vbus_sink.is_enabled(),
            needs_clear_attached: self.runner.hw.needs_clear_attached,
            disabled_reason: self.machine.disabled_reason,
            pending_timer: self.pending_timer(),
            partner_held: self.machine.is_partner_held(),
            partner_held_reason: self.machine.partner_held_reason(),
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
            || self.runner.pending_enable_until.is_some()
            || self.runner.vsafe0v_timer.is_active()
            || self.runner.actor_running
    }

    /// Names the sleeping timer, for Inspect: `tErrorRecovery` hold, an attach, `AttachWait.SNK`
    /// exit, disconnect, Sink `Rp` change, or `Try.SNK` / `TryWait.SRC` debounce, a `vSafe0V`
    /// debounce, the discharge timeout, or detection retry backoff.
    pub(crate) fn pending_timer(&self) -> &'static str {
        if self.runner.error_recovery_timer.is_active()
            || self.runner.enable_hold_timer.is_active()
            || self.runner.pending_enable_until.is_some()
        {
            "error_recovery"
        } else if self.runner.timer.is_active() {
            self.machine.debounce_timer().map_or("none", DebounceTimer::as_str)
        } else if self.runner.vsafe0v_timer.is_active() {
            "vsafe0v"
        } else if self.runner.discharge_timer.is_active() {
            "discharge_timeout"
        } else if self.runner.detection_retry.timer.is_active() {
            "detection_retry"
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
        self.clear_detection_pending();
        if self.with_machine(|m| m.enter_disabled(reason)) {
            self.runner.error_recovery_timer.clear();
            self.runner.error_recovery_resample = false;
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
        self.clear_detection_pending();
        self.with_machine(Machine::reset_to_disconnected);
        self.runner.error_recovery_timer.clear();
        self.runner.error_recovery_resample = false;
        self.cancel_timer();
    }

    /// Resets the port to disconnected (`disabled` flag preserved), clears tracked power-path and
    /// `ROLE_CONTROL` sync state, and cancels any pending timers.
    #[cfg(test)]
    pub(crate) fn reset_to_disconnected(&mut self) {
        self.reset_connection();
        self.cancel_vsafe0v_timer();
        self.runner.hw = HardwareState::new();
        self.runner.hw.needs_clear_attached = false;
        self.runner.was_sourcing_vconn = false;
        self.runner.discharge_timer.clear();
        self.runner.detection_retry.clear();
        if self.machine.is_disabled() {
            self.machine.disabled_reason = Some(DisabledReasonLabel::Requested);
        } else {
            self.runner.disabled_at = None;
        }
        let _ = self.cancel_enable_hold("port reset to disconnected");
    }

    pub(crate) fn cancel_enable_hold(&mut self, err_msg: &'static str) -> CommandReplies {
        self.runner.enable_hold_timer.clear();
        self.runner.pending_enable_until = None;
        let replies = self
            .runner
            .pending_enable_waiters
            .drain(..)
            .map(|tx| (tx, Err(anyhow::anyhow!("{err_msg}"))))
            .collect();
        self.wake_if_idle();
        replies
    }

    /// Clears `EnableHold` state on async scope abort.
    pub(crate) fn cancel_enable_hold_on_abort(&mut self) {
        self.runner.pending_enable_until = None;
        self.runner.pending_enable_waiters.clear();
    }

    fn take_enable_waiters(&mut self, res: Result<()>) -> CommandReplies {
        let mut waiters = std::mem::take(&mut self.runner.pending_enable_waiters);
        let Some(last) = waiters.pop() else {
            return Vec::new();
        };
        let mut replies = CommandReplies::with_capacity(waiters.len() + 1);
        match res {
            Ok(()) => {
                for tx in waiters {
                    replies.push((tx, Ok(())));
                }
                replies.push((last, Ok(())));
            }
            Err(err) => {
                for tx in waiters {
                    replies.push((tx, Err(anyhow::anyhow!("{err:#}"))));
                }
                replies.push((last, Err(err)));
            }
        }
        replies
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

    /// Snapshots `(clear_discharge_timeouts, can_disarm)` while polling VBUS in `Unattached`,
    /// `Disabled`, `AttachWait.SRC`, `ErrorRecovery`, or `TryWait.SRC`.
    pub(crate) fn vsafe0v_poll_flags(&self) -> (bool, bool) {
        (
            self.machine.typec_state().is_unattached()
                && self.machine.has_pending_discharge_timeouts(),
            self.can_disarm_vsafe0v(),
        )
    }

    pub(crate) fn can_disarm_vsafe0v(&self) -> bool {
        self.runner.hw.vbus_discharge.is_enabled() && self.machine.allows_vsafe0v_disarm()
    }

    pub(crate) fn can_disarm_unattached_discharge(&self) -> bool {
        self.can_disarm_vsafe0v() && self.machine.allows_on_vsafe0v()
    }

    pub(crate) fn is_detection_pending(&self) -> bool {
        !self.machine.is_disabled()
            && self.machine.typec_state() != crate::port::TypecState::ErrorRecovery
            && self.runner.hw.role_sync != RoleSync::Synced
    }

    /// Whether an enabled `Unattached` port has pending connection detection eligible for
    /// timer-driven retry.
    pub(crate) fn can_retry_detection(&self) -> bool {
        self.is_detection_pending() && self.machine.typec_state().is_unattached()
    }

    /// Clears `RoleSync::DetectionPending` and any active or exhausted detection retry state.
    pub(crate) fn clear_detection_pending(&mut self) {
        self.runner.hw.role_sync.clear_detection_pending();
        self.runner.detection_retry.clear();
    }

    pub(crate) fn has_uncommitted_sink_role(&self) -> bool {
        !self.machine.is_disabled()
            && self.machine.typec_state().power_role() == Some(PowerRole::Sink)
            && self.runner.hw.needs_role_commit(
                self.machine.port_type,
                PowerRole::Sink,
                self.machine.standard_sink_orientation(),
            )
    }

    fn has_unclosed_disabled_sink(&self) -> bool {
        !self.runner.hw.vbus_sink.matches_confirmed(false) && self.machine.is_disabled()
    }

    fn has_deferred_open_sink(&self) -> bool {
        !self.runner.hw.vbus_sink.matches_confirmed(false)
            && (self.machine.typec_state().is_unattached() || self.machine.is_held_sink())
    }

    /// Registers a waiter woken once [`Self::is_busy`] becomes `false`.
    pub(crate) fn register_idle_waiter(&mut self) -> Option<oneshot::Receiver<()>> {
        if self.is_busy() {
            self.runner.idle_waiters.retain(|tx| !tx.is_canceled());
            let (tx, rx) = oneshot::channel();
            self.runner.idle_waiters.push(tx);
            Some(rx)
        } else {
            None
        }
    }

    pub(crate) fn wake_if_idle(&mut self) {
        if !self.is_busy() {
            for waiter in self.runner.idle_waiters.drain(..) {
                let _ = waiter.send(());
            }
        }
    }

    /// Cancels and drops any sleeping connection debounce timer.
    pub(crate) fn cancel_timer(&mut self) {
        self.runner.timer.clear();
        self.wake_if_idle();
    }

    /// Cancels and drops any sleeping `vSafe0V` debounce timer, returning whether one was active.
    pub(crate) fn cancel_vsafe0v_timer(&mut self) -> bool {
        let was_active = self.runner.vsafe0v_timer.is_active();
        self.runner.vsafe0v_timer.clear();
        self.wake_if_idle();
        was_active
    }

    /// Cancels any sleeping `vSafe0V` debounce timer, returning any wake lease it held.
    pub(crate) fn take_vsafe0v_lease(&mut self) -> Option<zx::EventPair> {
        let lease = self.runner.vsafe0v_timer.take_wake_lease_and_clear();
        self.wake_if_idle();
        lease
    }

    /// Pops the next pending [`Command`], or retires `actor_running` and wakes idle waiters when
    /// the queue has drained.
    pub(crate) fn pop_or_retire_actor(&mut self) -> Option<Command> {
        let next = self.runner.queue.pop_front();
        if next.is_none() {
            self.runner.actor_running = false;
            self.runner.committed_callback = None;
            self.wake_if_idle();
        }
        next
    }

    /// Resets runner state (rolling back any uncommitted attach callback) and wakes idle waiters
    /// when `port.scope` drops the actor task.
    pub(crate) fn reset_on_scope_drop(&mut self) {
        if self.runner.committed_callback == Some(DebounceDirection::Attach) {
            self.machine.reset_to_disconnected();
        }
        self.runner.actor_running = false;
        self.runner.queue.clear();
        self.runner.clear_timers();
        self.cancel_enable_hold_on_abort();
        self.clear_detection_pending();
        self.runner.committed_callback = None;
        self.wake_if_idle();
    }

    /// Applies the timer cancellation and committed-callback state changes for `step` under the
    /// same lock acquisition as the state machine transition.
    fn apply_step(&mut self, step: Step) -> Step {
        if step == Step::Absorbed {
            return Step::Absorbed;
        }
        self.cancel_timer();
        if !self.machine.allows_vsafe0v_disarm() {
            self.cancel_vsafe0v_timer();
        }
        self.clear_unarmed_discharge_timer();
        if !self.machine.typec_state().is_unattached() {
            self.clear_detection_pending();
        }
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
