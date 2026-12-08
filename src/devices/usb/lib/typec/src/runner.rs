// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Async transition runner and port state synchronization for [`crate::state::Machine`].

use crate::actor::{CcSampleMode, Command, CommandReplies, PortActor, TimerKind, TimerSlot};
use crate::cc::{CcStatus, CcTermination, PowerRole, RoleControl};
use crate::port::DebounceDirection;
use crate::power::{DesiredHw, HardwareState, RoleSync, RoleTarget, Target, desired_attach_role};
use crate::state::{DebounceTimer, Effect, Event, Machine, Step, VbusAction};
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
struct DetectOpts {
    /// Re-sample `CC_STATUS` around `Look4Connection` to detect an already-present partner.
    resample: bool,
    /// Increment `enable_failure_count` if `ROLE_CONTROL` or `Look4Connection` fails.
    count_failure: bool,
    /// Arm `TimerKind::Debounce { allow_recovery }` if the port stays in `Unattached`.
    allow_recovery: bool,
}

impl DetectOpts {
    const LIFECYCLE: Self = Self { resample: true, count_failure: true, allow_recovery: true };
    const BACKGROUND_RETRY: Self =
        Self { resample: true, count_failure: false, allow_recovery: true };
}

impl<T: Typec> PortActor<'_, T> {
    pub(crate) async fn handle_cc_status(self, mode: CcSampleMode) -> Result<()> {
        let (disabled_unsynced, pre_faults) = {
            let state = self.state();
            (
                state.machine.is_disabled().then(|| !state.runner.hw.role_sync.is_role_synced()),
                PreAlertFaults::capture(&state),
            )
        };
        if let Some(unsynced) = disabled_unsynced {
            if unsynced {
                self.reconcile_disabled_hw(DisabledSync::RoleOnly).await?;
            }
            return Ok(());
        }
        let initial_sync = mode == CcSampleMode::InitialSync;
        if initial_sync {
            self.state().runner.clear_detection_retry();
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
        let cc = self.read_cc_status().await?;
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
                state.transition_initial(cc, vbus_ready, allow_immediate_sink_attach)
            } else {
                state.transition(Event::CcChanged(cc))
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
        let (pre_faults, action) = {
            let state = self.state();
            (PreAlertFaults::capture(&state), state.machine.vbus_action())
        };
        let (settled, res) = match action {
            VbusAction::QualifyAttach(role) => self.qualify_vbus_attach(role).await,
            VbusAction::CheckSinkDisconnect => self.check_sink_vbus_loss().await,
            VbusAction::NoTransition => (true, self.poll_unattached_vbus().await),
        };
        if settled {
            self.reconcile_settled_faults(pre_faults).await;
        }
        res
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
        let outcome = self.reconcile_hw(desired).await;
        if let Some(e) = outcome.role_err {
            log::warn!("Failed to retry Sink ROLE_CONTROL commit: {e:?}");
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
        let (step, arm_vsafe0v) = {
            let mut state = self.state();
            if state.machine.vbus_action() != VbusAction::QualifyAttach(role) {
                return (true, Ok(()));
            }
            let step = state.transition(Event::VbusChanged { cc, vbus_ready: true });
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
        let step = {
            let mut state = self.state();
            if state.machine.vbus_action() != VbusAction::CheckSinkDisconnect {
                return (true, Ok(()));
            }
            state.transition(Event::VbusChanged { cc, vbus_ready: false })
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
    async fn poll_unattached_vbus(self) -> Result<()> {
        let mut res = Ok(());
        let mut vbus_present = None;
        let mut vbus_present_failed = false;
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

        if !self.state().can_disarm_vsafe0v() {
            return res;
        }
        let safe0v_res = self.is_vbus_safe0v().await;
        if !self.state().can_disarm_vsafe0v() {
            return res;
        }
        match safe0v_res {
            Ok(true) => {
                self.state().runner.hw.vbus_seen_below_present = true;
                self.arm_timer(TimerKind::Vsafe0v);
            }
            Ok(false) => {
                if self.state().cancel_vsafe0v_timer() {
                    self.rearm_vbus_discharge_after_bounce().await;
                } else if !vbus_present_failed {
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
            TimerKind::Vsafe0v => {
                self.handle_vsafe0v_expired().await;
                Vec::new()
            }
            TimerKind::DischargeTimeout { allow_retry } => {
                self.handle_discharge_timeout(allow_retry).await;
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
        let cc_res = if timer_kind == Some(DebounceTimer::RpValueChange) {
            retry_once("read CC status after Sink Rp debounce", || self.read_cc_status()).await
        } else {
            self.read_cc_status().await
        };
        let cc = match cc_res {
            Ok(cc) => cc,
            Err(e) if timer_kind == Some(DebounceTimer::CcAttach) => {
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

        let vbus_role = {
            let state = self.state();
            if state.machine.is_disabled() {
                return;
            }
            state.machine.attach_debounce_vbus_role(cc)
        };
        let vbus_ready = match self.is_vbus_ready(vbus_role).await {
            Ok(v) => v,
            Err(e) => {
                self.handle_attach_debounce_read_error(allow_recovery, "VBUS", e).await;
                return;
            }
        };
        if vbus_role == Some(PowerRole::Source)
            && !vbus_ready
            && self.state().cancel_vsafe0v_timer()
        {
            self.rearm_vbus_discharge_after_bounce().await;
        }

        let step = {
            let mut state = self.state();
            if state.machine.is_disabled() {
                return;
            }
            state.transition(Event::DebounceExpired { cc, vbus_ready })
        };
        // Background timer callbacks log and roll back errors inside `execute_step`.
        let _ = self.execute_step(step, StepExec::RUNTIME).await;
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

    fn record_detection_failure(self, count_failure: bool) {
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
    async fn finish_unattached_detection(self, opts: DetectOpts) -> Result<()> {
        match self.run_unattached_detection(opts.resample, opts.count_failure).await {
            Ok(Some(next)) => {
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
            res => {
                self.arm_timer(TimerKind::Debounce { allow_recovery: opts.allow_recovery });
                res.map(|_| ())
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
            if state.machine.is_disabled() || state.machine.session_role().is_some() {
                debug_assert!(
                    state.machine.is_disabled() || state.runner.hw.role_sync == RoleSync::Synced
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

    /// Arms the next bounded `DetectionRetry` backoff timer when an enabled `Unattached` port has
    /// pending connection detection, no retry timer is already running, and attempts remain.
    pub(crate) fn maybe_arm_detection_retry(self) {
        let attempt = {
            let mut state = self.state();
            if !state.can_retry_detection() {
                state.runner.clear_detection_retry();
                return;
            }
            if state.runner.detection_retry_timer.is_active() {
                return;
            }
            let cfg = self.port().config.detection_retry;
            if !cfg.is_enabled() || state.runner.detection_retry_attempts >= cfg.max_attempts {
                return;
            }
            state.runner.detection_retry_attempts += 1;
            state.runner.detection_retry_attempts
        };
        self.without_wake_lease().arm_timer(TimerKind::DetectionRetry { attempt });
    }

    /// Retries pending `Unattached` `ROLE_CONTROL` / `Look4Connection` on backoff expiry without
    /// inflating `enable_failure_count`, logging once if the final attempt still fails.
    async fn handle_detection_retry(self, attempt: u8) {
        debug_assert!(self.state().can_retry_detection());
        let _ = self.retry_pending_detection(DetectOpts::BACKGROUND_RETRY).await;
        if self.state().can_retry_detection()
            && self.state().runner.detection_retry_attempts
                >= self.port().config.detection_retry.max_attempts
        {
            log::error!(
                "Detection retry exhausted after {attempt} attempt(s); leaving detection_pending set"
            );
        }
    }

    /// Prepares `Unattached` hardware (`ROLE_CONTROL`, sink path, and discharge) after any forced
    /// or natural teardown, leaving `outcome.role_err` for the caller's detection-failure policy.
    async fn apply_unattached_hw(
        self,
        detached_from: Option<PowerRole>,
    ) -> crate::power::ReconcileOutcome {
        let (vbus, plan) = self.plan_unattached_power(detached_from).await;
        let target = self.state().machine.unattached_role_control();
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: Some(RoleTarget::Unattached(Target::retry(target))),
                sink: plan.close_sink.then_some(Target::once(false)),
                discharge: Some(Target::once(plan.arm_discharge)),
            })
            .await;
        self.finish_unattached_power_tracking(detached_from, vbus, plan);
        outcome
    }

    /// Rewrites `ROLE_CONTROL::FORCE_OPEN` (and optionally closes an unclosed disabled sink path)
    /// while disabled.
    async fn reconcile_disabled_hw(self, sync: DisabledSync) -> Result<()> {
        debug_assert!(self.is_disabled());
        let full = matches!(sync, DisabledSync::Full);
        let (needs_role, needs_sink) = {
            let state = self.state();
            (
                !state.runner.hw.role_sync.is_role_synced(),
                full && state.has_unclosed_disabled_sink(),
            )
        };
        if !needs_role && !needs_sink {
            return Ok(());
        }
        let outcome = self
            .reconcile_hw(DesiredHw {
                role: needs_role
                    .then_some(RoleTarget::Disabled(Target::retry(RoleControl::FORCE_OPEN))),
                sink: needs_sink.then_some(Target::retry(false)),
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
        Ok(())
    }

    /// Invokes [`Typec::on_partner_detached`] and clears `committed_callback`.
    async fn notify_detached(self) {
        self.on_partner_detached(self.wake_lease).await;
        self.state().runner.committed_callback = None;
    }

    /// Disables the port: forces `ROLE_CONTROL` open first, then detaches any partner, closes the
    /// sink path, bleeds any residual Source VBUS, and invokes [`Typec::on_port_disabled`]. If
    /// `FORCE_OPEN` fails, non-Source states stay unchanged, while an active Source session
    /// detaches to stop external Source VBUS and holds a steady Sink in `AttachWait.SRC` (`Held`)
    /// (or resets an already-disconnecting Source session to `Unattached`) until CC changes or
    /// disable is retried.
    pub(crate) async fn disable_port(self, reply: oneshot::Sender<Result<()>>) -> CommandReplies {
        enum FailedSourceDisable {
            HoldPartner,
            EnterUnattached,
        }

        if self.state().machine.is_disabled() {
            let mut replies =
                self.state().cancel_enable_hold("port disabled before tErrorRecovery elapsed");
            let res = self.reconcile_disabled_hw(DisabledSync::Full).await;
            replies.push((reply, res));
            return replies;
        }
        if let Err(e) = self.set_role_control(RoleControl::FORCE_OPEN).await {
            log::error!("Failed to disable the port: {e:?}");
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
            if let Some(teardown) = tear_down_source {
                // Stop external Source VBUS via `on_partner_detached`; keep a steady Sink held in
                // `AttachWait.SRC` so `Rp` still on CC cannot re-source VBUS until CC changes or
                // disable succeeds (skipping the hold and restoring `Unattached` handling when
                // `tSRCDisconnect` was already running so a same-orientation replug is not
                // absorbed), and bleed residual VBUS toward `vSafe0V`.
                self.notify_detached().await;
                let _ = self.arm_residual_vbus_discharge("after failed Source port disable").await;
                if matches!(teardown, FailedSourceDisable::EnterUnattached) {
                    self.on_unattached().await;
                }
                self.maybe_start_vsafe0v_timer("after failed Source port disable").await;
                return vec![(reply, Err(e))];
            }
            self.maybe_start_vsafe0v_timer("after failed port disable").await;
            return vec![(reply, Err(e))];
        }
        // Evaluated before transitioning to `Disabled`, while `allows_vsafe0v_disarm()` and
        // `is_sourcing_vbus()` still describe the session just ended.
        let (was_attached, was_sourcing, disarm_failed_in_sink_session) = {
            let mut state = self.state();
            let was_sourcing = state.machine.typec_state().is_sourcing_vbus();
            let disarm_failed_in_sink_session =
                state.runner.hw.vbus_discharge.is_unconfirmed_enabled()
                    && !state.machine.allows_vsafe0v_disarm()
                    && !was_sourcing;
            let was_attached = state.begin_forced_detach();
            state.set_disabled(true);
            state.reset_connection();
            state.runner.disabled_at = Some(fasync::BootInstant::now());
            (was_attached, was_sourcing, disarm_failed_in_sink_session)
        };
        if was_attached {
            self.notify_detached().await;
        }
        // Close the sink path before updating discharge: CC is open (`> zOPEN`, R2.5 §4.5.2.2.1),
        // so `COMMAND.DisableSinkVbus` (`0x44`, TCPCI Table 4-27) safely cuts the sink path, and
        // tearing down the Source rail uses bleed discharge (R2.5 §4.5.2.2.9.2) while non-Source
        // sessions only retry a stuck disarm fault without clamping live partner VBUS.
        let discharge = if was_sourcing
            && self.should_bleed_residual_vbus("after disabling Source session").await
        {
            Some(Target::once(true))
        } else if !was_sourcing && disarm_failed_in_sink_session {
            Some(Target::once(false))
        } else {
            None
        };
        let outcome = self
            .reconcile_hw(DesiredHw { role: None, sink: Some(Target::retry(false)), discharge })
            .await;
        self.maybe_start_vsafe0v_timer("after disabling the port").await;
        self.on_port_disabled(
            DisableReason::Requested { detached_partner: was_attached },
            self.wake_lease,
        )
        .await;
        vec![(
            reply,
            match outcome.sink_err {
                Some(e) => Err(e),
                None => Ok(()),
            },
        )]
    }

    /// Re-enables the port by restoring the [`PortType`]'s `ROLE_CONTROL`.
    ///
    /// Keeps CC open for any remaining `tErrorRecovery` (R2.5 §4.5.2.2.1) via a non-blocking
    /// [`TimerKind::EnableHold`] timer so [`Self::disable_port`], [`Self::recover_from_reset`],
    /// VBUS alerts, and discharge timeouts run without waiting behind the hold.
    pub(crate) async fn enable_port(self, reply: oneshot::Sender<Result<()>>) -> CommandReplies {
        enum EnableAction {
            AlreadyEnabled(oneshot::Sender<Result<()>>),
            ArmHold,
            FinishNow(Option<zx::EventPair>),
        }

        let action = {
            let mut state = self.state();
            if !state.machine.is_disabled() {
                EnableAction::AlreadyEnabled(reply)
            } else if let Some(until) = state.runner.pending_enable_until {
                if until > fasync::BootInstant::now() {
                    let _ = state.runner.enable_hold_timer.retain_active(self.wake_lease);
                    state.runner.pending_enable_waiters.push(reply);
                    return Vec::new();
                }
                let rescued = state.runner.enable_hold_timer.take_wake_lease_and_clear();
                state.runner.pending_enable_until = None;
                state.runner.pending_enable_waiters.push(reply);
                EnableAction::FinishNow(rescued)
            } else if let Some(hold_until) =
                state.runner.disabled_at.map(|at| at + self.port().config.error_recovery)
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
            EnableAction::AlreadyEnabled(reply) => {
                let res = if self.state().runner.hw.role_sync != RoleSync::Synced {
                    self.state().runner.clear_detection_retry();
                    let res = self.retry_pending_detection(DetectOpts::LIFECYCLE).await;
                    self.maybe_start_vsafe0v_timer("after syncing port enable").await;
                    res
                } else {
                    Ok(())
                };
                vec![(reply, res)]
            }
            EnableAction::ArmHold => {
                self.arm_timer(TimerKind::EnableHold);
                Vec::new()
            }
            EnableAction::FinishNow(rescued) => {
                self.with_wake_lease(self.wake_lease.or(rescued.as_ref()))
                    .finish_enable_port_hold()
                    .await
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
            return Ok(());
        }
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
            }
            self.maybe_start_vsafe0v_timer("after failed port enable").await;
            self.on_port_disabled(DisableReason::EnableFailed, self.wake_lease).await;
            return Err(e);
        }
        {
            let mut state = self.state();
            state.set_disabled(false);
            state.runner.disabled_at = None;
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
        let (was_attached, rearm_discharge, rescued_lease, enable_lease) = {
            let mut state = self.state();
            let vsafe0v_lease = state.take_vsafe0v_lease();
            let was_sourcing = state.machine.typec_state().is_sourcing_vbus();
            let rearm_discharge = was_sourcing || state.can_disarm_vsafe0v();
            let was_attached = state.begin_forced_detach();
            state.reset_connection();
            // The reset restored hardware defaults that the recorded state no longer describes.
            // Not closed with `DisableSinkVbus` on an enabled port, because that would also
            // discharge the VBUS a partner may still supply (TCPCI Rev 2.0 Ver 1.3 Table 4-27); a
            // new attach reopens the path.
            state.runner.hw.invalidate_after_controller_reset();
            let discharge_lease = state.runner.discharge_timer.take_wake_lease_and_clear();
            let enable_lease = state.runner.enable_hold_timer.take_wake_lease_and_clear();
            (was_attached, rearm_discharge, vsafe0v_lease.or(discharge_lease), enable_lease)
        };
        let actor = self.with_wake_lease(self.wake_lease.or(rescued_lease.as_ref()));
        log::warn!("Recovering from a port controller register reset");
        if was_attached {
            actor.notify_detached().await;
        }
        // Let the driver restore cleared controller configuration (such as fault clears or bus
        // enables) before writing power-path or `ROLE_CONTROL` registers.
        actor.on_port_reset(actor.wake_lease).await;
        let bleed =
            rearm_discharge && actor.should_bleed_residual_vbus("after a register reset").await;
        let discharge = if bleed { Target::once(true) } else { Target::retry(false) };
        let res = if actor.is_disabled() {
            // Disabled forces `FORCE_OPEN` and closes the sink path before restoring/disarming
            // discharge; enabled updates discharge first and writes `PortType`'s `ROLE_CONTROL`
            // directly (rather than forcing `FORCE_OPEN` + `tErrorRecovery`) so fixed-`Rd`
            // controllers can recover (callers wanting `tErrorRecovery` can toggle `set_enabled`).
            let outcome = actor
                .reconcile_hw(DesiredHw {
                    role: Some(RoleTarget::Disabled(Target::retry(RoleControl::FORCE_OPEN))),
                    sink: Some(Target::retry(false)),
                    discharge: Some(discharge),
                })
                .await;
            let rearm_enable_hold = {
                let mut state = actor.state();
                let now = fasync::BootInstant::now();
                // The reset briefly presented the controller's power-on default terminations (TCPCI
                // Table 4-17) even if rewriting `FORCE_OPEN` failed, so refresh the `tErrorRecovery`
                // hold unconditionally while disabled.
                state.runner.disabled_at = Some(now);
                if state.runner.pending_enable_until.is_some() {
                    state.runner.pending_enable_until =
                        Some(now + actor.port().config.error_recovery);
                }
                if let Some(ref e) = outcome.role_err {
                    log::error!(
                        "Failed to rewrite ROLE_CONTROL {:?} after a register reset: {e:?}",
                        RoleControl::FORCE_OPEN
                    );
                    state.machine.telemetry.disable_failure_count += 1;
                } else {
                    state.machine.telemetry.reset_recovery_count += 1;
                }
                state.runner.pending_enable_until.is_some()
            };
            if rearm_enable_hold {
                actor
                    .with_wake_lease(enable_lease.as_ref().or(actor.wake_lease))
                    .arm_timer(TimerKind::EnableHold);
            }
            match outcome.role_err.or(outcome.sink_err) {
                Some(e) => Err(e),
                None => Ok(()),
            }
        } else {
            let target = actor.state().machine.unattached_role_control();
            let outcome = actor
                .reconcile_hw(DesiredHw {
                    role: Some(RoleTarget::Unattached(Target::retry(target))),
                    sink: None,
                    discharge: Some(discharge),
                })
                .await;
            if let Some(e) = outcome.role_err {
                actor.record_detection_failure(true);
                actor.arm_timer(TimerKind::Debounce { allow_recovery: true });
                log::error!("Failed to restore Unattached after a register reset: {e:?}");
                Err(e)
            } else {
                actor.on_unattached().await;
                let res = actor.finish_unattached_detection(DetectOpts::LIFECYCLE).await;
                match &res {
                    Err(e) => {
                        log::error!("Failed to restore Unattached after a register reset: {e:?}");
                    }
                    Ok(()) => {
                        actor.state().machine.telemetry.reset_recovery_count += 1;
                    }
                }
                res
            }
        };
        actor.maybe_start_vsafe0v_timer("after a register reset").await;
        res
    }

    async fn handle_vsafe0v_expired(self) {
        match self.is_vbus_safe0v().await {
            Ok(true) if self.state().can_disarm_vsafe0v() => {
                if let Err(e) = self.complete_vsafe0v_discharge().await {
                    log::error!("Failed to disarm VBUS discharge at vSafe0V: {e:?}");
                }
            }
            Ok(true) => {}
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
        what: &str,
        err: anyhow::Error,
    ) {
        if allow_retry {
            log::warn!("Failed to {what}; re-arming discharge timeout once: {err:?}");
            self.without_wake_lease().arm_timer(TimerKind::DischargeTimeout { allow_retry: false });
        } else {
            log::error!("Failed to {what} after retry: {err:?}");
        }
    }

    /// Ends a VBUS discharge that has not reached `vSafe0V` within `discharge_timeout`.
    async fn handle_discharge_timeout(self, allow_retry: bool) {
        if !self.state().machine.allows_vsafe0v_disarm() {
            if self.state().runner.hw.vbus_discharge.is_enabled()
                && let Err(e) = self.disarm_vbus_discharge().await
            {
                self.handle_discharge_timeout_disarm_error(
                    allow_retry,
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
                // discharge.
                if self.state().runner.hw.vbus_discharge.is_enabled()
                    && let Err(e) = self.complete_vsafe0v_discharge().await
                {
                    self.handle_discharge_timeout_disarm_error(
                        allow_retry,
                        "disarm VBUS discharge at vSafe0V",
                        e,
                    );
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
        if !self.state().runner.hw.vbus_discharge.is_enabled() {
            return;
        }
        log::warn!(
            "VBUS did not reach vSafe0V within the discharge timeout; stopping VBUS discharge"
        );
        match self.disarm_vbus_discharge().await {
            Ok(_) => self.state().machine.telemetry.discharge_timeout_count += 1,
            Err(e) => self.handle_discharge_timeout_disarm_error(
                allow_retry,
                "stop VBUS discharge after the discharge timeout",
                e,
            ),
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
                let step = {
                    let mut state = self.state();
                    if state.machine.is_disabled() {
                        return None;
                    }
                    state.transition(Event::CcChanged(cc))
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
        let (sink, discharge, desired_role) = if role == PowerRole::Source {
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
            })
            .await;
        if let Some(e) = outcome.role_err {
            log::debug!("Deferring {role:?} ROLE_CONTROL fix from AttachWait to attach: {e:?}");
        }
    }

    /// Commits hardware VBUS routing and `ROLE_CONTROL`, and invokes [`Typec::on_partner_attached`],
    /// holding the partner if any required step fails.
    async fn attach_partner(self, role: PowerRole) -> Result<()> {
        let desired_role = desired_attach_role(&self.state(), role);
        let res = async {
            // A cold-boot attach or an `AttachWait` whose `ROLE_CONTROL` write failed may still
            // have `DRP = 1`: commit `DRP = 0` before touching `POWER_CONTROL` (TCPCI Figure 4-19)
            // or attaching (`Attached.SRC` must fail rather than source 5 V while toggling), then
            // close/open the sink path and disarm any active discharge. Disarm strictly before
            // sourcing `vSafe5V`; warn and continue on Sink attach so a sticky disarm fault does
            // not block charging against live partner VBUS.
            match role {
                PowerRole::Source => {
                    self.reconcile_hw_strict(DesiredHw {
                        role: desired_role.map(|r| RoleTarget::BeforePower(Target::retry(r))),
                        sink: Some(Target::retry(false)),
                        discharge: Some(Target::retry(false)),
                    })
                    .await?;
                }
                PowerRole::Sink => {
                    let outcome = self
                        .reconcile_hw(DesiredHw {
                            role: desired_role.map(|r| RoleTarget::BeforePower(Target::retry(r))),
                            sink: Some(Target::retry(true)),
                            discharge: Some(Target::retry(false)),
                        })
                        .await;
                    if let Some(e) = outcome.role_err {
                        log::warn!("Failed to commit Sink ROLE_CONTROL: {e:?}");
                        self.state().machine.telemetry.sink_role_commit_failure_count += 1;
                    }
                    if let Some(e) = outcome.sink_err {
                        return Err(e);
                    }
                }
            }
            self.on_partner_attached(role, self.wake_lease).await
        }
        .await;
        if let Err(e) = res {
            log::error!("{role:?} attach failed: {e:?}");
            // Hold the partner in `AttachWait` until its CC terminations change, so the port
            // neither retries an attach that cannot complete nor loses a partner still presenting
            // its termination (R2.5 §4.5.2.2.4.2, §4.5.2.2.8.2).
            //
            // A failed Sink attach leaves the sink path as it is: closing it with
            // `COMMAND.DisableSinkVbus` (`0x44`) would also discharge VBUS to `vSafe0V` while the
            // Source still supplies it (TCPCI Rev 2.0 Ver 1.3 §4.4.8 Table 4-27). It closes once
            // VBUS drops or the partner detaches.
            self.state().hold_failed_attach(role);
            return Err(e);
        }
        let mut state = self.state();
        state.with_machine(Machine::record_attached);
        state.runner.committed_callback = None;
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
                        }
                    }
                    Effect::NotifySinkRp(rp) => {
                        self.on_sink_rp_changed(rp, self.wake_lease).await;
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
    /// Sleeping `vSafe0V` debounce timer on `port.scope`.
    pub(crate) vsafe0v_timer: TimerSlot,
    /// Sleeping discharge timeout timer on `port.scope`, cleared when discharge stops.
    pub(crate) discharge_timer: TimerSlot,
    /// Sleeping bounded exponential-backoff timer retrying failed `Unattached` detection.
    pub(crate) detection_retry_timer: TimerSlot,
    /// Number of detection retry timers armed during the current `DetectionPending` episode.
    pub(crate) detection_retry_attempts: u8,
    /// Cached hardware power-path and `ROLE_CONTROL` sync state.
    pub(crate) hw: HardwareState,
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
    /// Test-only [`TypecExt::wait_for_debounce`] waiters woken once [`PortState::is_busy`] becomes
    /// `false`; kept un-gated so downstream driver unit tests can link the standard crate target.
    idle_waiters: Vec<oneshot::Sender<()>>,
}

impl RunnerState {
    pub(crate) const fn new() -> Self {
        Self {
            timer: TimerSlot::new(),
            enable_hold_timer: TimerSlot::new(),
            vsafe0v_timer: TimerSlot::new(),
            discharge_timer: TimerSlot::new(),
            detection_retry_timer: TimerSlot::new(),
            detection_retry_attempts: 0,
            hw: HardwareState::new(),
            disabled_at: None,
            pending_enable_until: None,
            pending_enable_waiters: Vec::new(),
            committed_callback: None,
            actor_running: false,
            queue: VecDeque::new(),
            idle_waiters: Vec::new(),
        }
    }

    pub(crate) fn clear_detection_retry(&mut self) {
        self.detection_retry_timer.clear();
        self.detection_retry_attempts = 0;
    }

    fn clear_timers(&mut self) {
        self.timer.clear();
        self.enable_hold_timer.clear();
        self.vsafe0v_timer.clear();
        self.discharge_timer.clear();
        self.clear_detection_retry();
    }
}

/// Synchronized state of a [`crate::TypecPort`]: [`Machine`] paired with its async [`RunnerState`].
pub(crate) struct PortState {
    pub(crate) machine: Machine,
    pub(crate) runner: RunnerState,
}

impl PortState {
    pub(crate) const fn new() -> Self {
        Self { machine: Machine::new(), runner: RunnerState::new() }
    }

    /// Mutates [`Self::machine`] and stamps `telemetry.last_updated_time` from the executor's boot
    /// clock whenever [`crate::TypecState`] changes.
    fn with_machine<R>(&mut self, f: impl FnOnce(&mut Machine) -> R) -> R {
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
            || self.runner.pending_enable_until.is_some()
            || self.runner.vsafe0v_timer.is_active()
            || self.runner.actor_running
    }

    /// Names the sleeping timer, for Inspect: `tErrorRecovery` hold, an attach, `AttachWait.SNK`
    /// exit, or disconnect debounce, a Sink `Rp` change debounce, a `vSafe0V` debounce, the
    /// discharge timeout, or detection retry backoff.
    pub(crate) fn pending_timer(&self) -> &'static str {
        if self.runner.enable_hold_timer.is_active() || self.runner.pending_enable_until.is_some() {
            "error_recovery"
        } else if self.runner.timer.is_active() {
            self.machine.debounce_timer().map_or("none", DebounceTimer::as_str)
        } else if self.runner.vsafe0v_timer.is_active() {
            "vsafe0v"
        } else if self.runner.discharge_timer.is_active() {
            "discharge_timeout"
        } else if self.runner.detection_retry_timer.is_active() {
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
    fn cancel_debounce(&mut self) {
        self.with_machine(Machine::cancel_debounce);
        self.cancel_timer();
    }

    /// Enables or disables the port and cancels any uncommitted connection debounce timer
    /// (preserving any active `vSafe0V` discharge debounce and its wake lease).
    pub(crate) fn set_disabled(&mut self, disabled: bool) {
        if disabled {
            self.clear_detection_pending();
        }
        if self.with_machine(|m| m.set_disabled(disabled)) {
            self.cancel_timer();
        }
    }

    /// Resets connection phase to `Unattached` (`disabled` flag, power-path state, and any active
    /// `vSafe0V` timer preserved) and cancels any pending connection debounce timer.
    pub(crate) fn reset_connection(&mut self) {
        self.clear_detection_pending();
        self.with_machine(Machine::reset_to_disconnected);
        self.cancel_timer();
    }

    /// Resets the port to disconnected (`disabled` flag preserved), clears tracked power-path and
    /// `ROLE_CONTROL` sync state, and cancels any pending timers.
    #[cfg(test)]
    pub(crate) fn reset_to_disconnected(&mut self) {
        self.reset_connection();
        self.cancel_vsafe0v_timer();
        self.runner.hw = HardwareState::new();
        self.runner.discharge_timer.clear();
        if !self.machine.is_disabled() {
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

    pub(crate) fn can_disarm_vsafe0v(&self) -> bool {
        self.runner.hw.vbus_discharge.is_enabled() && self.machine.allows_vsafe0v_disarm()
    }

    pub(crate) fn can_disarm_unattached_discharge(&self) -> bool {
        self.can_disarm_vsafe0v() && self.machine.allows_on_vsafe0v()
    }

    pub(crate) fn is_detection_pending(&self) -> bool {
        !self.machine.is_disabled() && self.runner.hw.role_sync != RoleSync::Synced
    }

    /// Whether an enabled `Unattached` port has pending connection detection eligible for
    /// timer-driven retry.
    pub(crate) fn can_retry_detection(&self) -> bool {
        self.is_detection_pending() && self.machine.typec_state().is_unattached()
    }

    /// Clears `RoleSync::DetectionPending` and any active or exhausted detection retry state.
    pub(crate) fn clear_detection_pending(&mut self) {
        self.runner.hw.role_sync.clear_detection_pending();
        self.runner.clear_detection_retry();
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

    /// Cancels and drops any sleeping debounce timer.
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
                    | Effect::EnterUnattached { detached_from: None, .. },
                ),
            ) => {}
        }
        step
    }

    /// Transitions [`Self::machine`] on `event` and atomically prepares [`Self::runner`].
    fn transition(&mut self, event: Event) -> Step {
        let outcome = self.with_machine(|m| m.transition(event));
        self.apply_step(outcome)
    }

    /// Runs [`crate::state::Machine::transition_initial`] and atomically prepares [`Self::runner`].
    fn transition_initial(
        &mut self,
        cc: CcStatus,
        vbus_ready: bool,
        allow_immediate_sink_attach: bool,
    ) -> Step {
        let outcome = self
            .with_machine(|m| m.transition_initial(cc, vbus_ready, allow_immediate_sink_attach));
        self.apply_step(outcome)
    }

    /// Settles a persistent `tRpValueChange` expiry read error in [`Self::machine`] and atomically
    /// updates [`Self::runner`].
    fn settle_rp_debounce_read_error(&mut self) -> Step {
        let outcome = self.with_machine(Machine::settle_rp_debounce_read_error);
        self.apply_step(outcome)
    }

    /// Holds a partner whose attach callbacks failed in `AttachWait` until its CC terminations
    /// change.
    fn hold_failed_attach(&mut self, role: PowerRole) {
        self.runner.committed_callback = None;
        if self.with_machine(|m| m.hold_failed_attach(role)) {
            self.cancel_timer();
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
}
