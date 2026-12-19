// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Deadline timer slots and expiry calculation for [`crate::TypecPort`].

use crate::port::{PortConfig, RecoveryConfig, TypecState};
use crate::runner::{PortState, RunnerState};
use crate::state::DebounceTimer;
use fuchsia_async as fasync;

/// Whether [`TimerKind::DischargeTimeout`] is an initial timeout window or a single disarm-retry
/// fallback after `write_vbus_discharge(false)` failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DischargeTimeoutKind {
    Initial,
    DisarmRetry { already_counted: bool },
}

/// Timer category tracked in [`DeadlineSlot`]s inside [`crate::TypecPort`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimerKind {
    /// Debounce window (`tCCDebounce`, `tPDDebounce`, `tSRCDisconnect`, or `tRpValueChange`);
    /// `allow_recovery` permits one `CC_STATUS` resample recovery if `tCCDebounce` hits a read
    /// error.
    Debounce { allow_recovery: bool },
    /// Remaining `tErrorRecovery` hold before re-enabling CC on `set_enabled(true)`.
    EnableHold,
    /// `tErrorRecovery` CC-open hold before `ErrorRecovery -> Unattached`.
    ErrorRecovery,
    /// Post-`vSafe0V` noise filter (`vsafe0v_debounce`), keeping an active countdown across
    /// duplicate alerts.
    Vsafe0v,
    /// Safety bound on an armed VBUS discharge or `AttachWait.SRC` `vSafe0V` wait
    /// (`discharge_timeout`), keeping an active deadline across bounces back to `Unattached` and
    /// omitting [`PortState::is_busy`].
    DischargeTimeout(DischargeTimeoutKind),
    /// Bounded exponential backoff retrying failed `Unattached` detection.
    DetectionRetry { attempt: u8 },
}

impl TimerKind {
    /// Whether arming `self` replaces an already-running timer (`true`) or preserves its countdown
    /// (`false`).
    pub(crate) const fn replaces_existing(self) -> bool {
        matches!(
            self,
            Self::Debounce { .. }
                | Self::EnableHold
                | Self::ErrorRecovery
                | Self::DetectionRetry { .. }
        )
    }

    pub(crate) fn slot_mut(self, runner: &mut RunnerState) -> &mut DeadlineSlot {
        match self {
            Self::EnableHold => &mut runner.enable_hold_timer,
            Self::ErrorRecovery => &mut runner.error_recovery_timer,
            Self::Debounce { .. } => &mut runner.timer,
            Self::Vsafe0v => &mut runner.vsafe0v_timer,
            Self::DischargeTimeout(..) => &mut runner.discharge_timer,
            Self::DetectionRetry { .. } => &mut runner.detection_retry.timer,
        }
    }

    pub(crate) fn can_fire(self, state: &PortState) -> bool {
        match self {
            Self::Debounce { .. } => !state.machine.is_disabled(),
            Self::EnableHold => state.machine.is_disabled() && state.runner.disabled_at.is_some(),
            Self::ErrorRecovery => {
                !state.machine.is_disabled()
                    && state.machine.typec_state() == TypecState::ErrorRecovery
            }
            Self::Vsafe0v => state.can_disarm_vsafe0v(),
            Self::DischargeTimeout(..) => {
                state.runner.hw.vbus_discharge.is_enabled() || state.machine.needs_vsafe0v_bound()
            }
            Self::DetectionRetry { attempt } => {
                debug_assert!(state.runner.detection_retry.matches(attempt));
                state.can_retry_detection()
            }
        }
    }

    pub(crate) fn deadline_for(
        self,
        state: &PortState,
        config: &PortConfig,
        now: fasync::BootInstant,
    ) -> Option<fasync::BootInstant> {
        if !self.can_fire(state) {
            return None;
        }
        match self {
            Self::EnableHold => {
                state.runner.disabled_at.map(|at| at + state.error_recovery_duration(config))
            }
            _ => self.duration_for(state, config, now).map(|dur| {
                fasync::BootInstant::from_nanos(
                    now.into_nanos().saturating_add(dur.into_nanos().max(0)),
                )
            }),
        }
    }

    fn duration_for(
        self,
        state: &PortState,
        config: &PortConfig,
        now: fasync::BootInstant,
    ) -> Option<zx::BootDuration> {
        match self {
            Self::Debounce { .. } => state.machine.debounce_timer().and_then(|kind| match kind {
                DebounceTimer::CcAttach => Some(config.cc_debounce),
                DebounceTimer::SnkExit => Some(config.pd_debounce),
                DebounceTimer::SrcDisconnect => {
                    Some(if state.machine.cc_status.looking4connection {
                        config.src_disconnect.max(crate::port::APPLY_RC_SETTLE_FLOOR)
                    } else {
                        config.src_disconnect
                    })
                }
                DebounceTimer::RpValueChange => Some(config.rp_value_change),
                DebounceTimer::BulkDischarge => (config.bulk_discharge_timeout
                    != zx::BootDuration::INFINITE)
                    .then_some(config.bulk_discharge_timeout),
                DebounceTimer::DrpTry => Some(state.machine.drp_try),
                DebounceTimer::TryCcDebounce { deadline } => Some(match deadline {
                    Some(deadline) => {
                        bounded_try_cc_debounce_duration(deadline, config.try_cc_debounce, now)
                    }
                    None => config.try_cc_debounce,
                }),
                DebounceTimer::TryWaitSrcDebounce => Some(config.try_wait_src_debounce),
            }),
            Self::EnableHold => None,
            Self::ErrorRecovery => Some(state.error_recovery_duration(config)),
            Self::Vsafe0v => Some(config.vsafe0v_debounce),
            Self::DischargeTimeout(..) => (config.discharge_timeout != zx::BootDuration::INFINITE)
                .then_some(config.discharge_timeout),
            Self::DetectionRetry { attempt } => config.detection_retry.delay_for_attempt(attempt),
        }
    }
}

/// Clamps `try_cc_debounce` so an unsettled `Try.SNK` VBUS-wait or `TryWait.SRC` tick lands cleanly
/// on its `tDRPTry` `deadline`.
fn bounded_try_cc_debounce_duration(
    deadline: zx::BootInstant,
    try_cc_debounce: zx::BootDuration,
    now: fasync::BootInstant,
) -> zx::BootDuration {
    let remaining = deadline - now.into_zx();
    if remaining <= zx::BootDuration::ZERO {
        zx::BootDuration::ZERO
    } else if try_cc_debounce > zx::BootDuration::ZERO {
        remaining.min(try_cc_debounce)
    } else {
        remaining
    }
}

/// Armed deadline timer metadata; clearing the slot drops any held wake lease.
struct ArmedDeadline {
    kind: TimerKind,
    id: u64,
    deadline: fasync::BootInstant,
    wake_lease: Option<zx::EventPair>,
}

/// Slot holding at most one active [`ArmedDeadline`]; replacing or clearing advances the per-slot
/// generation ID without spawning a separate task.
pub(crate) struct DeadlineSlot {
    active: Option<ArmedDeadline>,
    next_id: u64,
}

impl DeadlineSlot {
    pub(crate) const fn new() -> Self {
        Self { active: None, next_id: 0 }
    }

    pub(crate) const fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn clear(&mut self) {
        self.active = None;
    }

    pub(crate) fn clear_if(&mut self, pred: impl FnOnce(TimerKind) -> bool) {
        if self.active.as_ref().is_some_and(|h| pred(h.kind)) {
            self.active = None;
        }
    }

    pub(crate) fn take_wake_lease_and_clear(&mut self) -> Option<zx::EventPair> {
        self.active.take().and_then(|mut h| h.wake_lease.take())
    }

    pub(crate) fn deadline_info(&self) -> Option<PendingTimer> {
        self.active.as_ref().map(|h| PendingTimer { kind: h.kind, id: h.id, deadline: h.deadline })
    }

    pub(crate) fn replace(
        &mut self,
        kind: TimerKind,
        deadline: fasync::BootInstant,
        wake_lease: Option<&zx::EventPair>,
    ) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        let wake_lease = wake_lease.and_then(|l| {
            l.duplicate_handle(zx::Rights::SAME_RIGHTS)
                .inspect_err(|e| log::warn!("Failed to duplicate wake lease for timer: {e:?}"))
                .ok()
        });
        self.active = Some(ArmedDeadline { kind, id, deadline, wake_lease });
        id
    }

    pub(crate) fn retain_active(&mut self, wake_lease: Option<&zx::EventPair>) -> bool {
        let Some(handle) = &mut self.active else {
            return false;
        };
        if let Some(lease) = wake_lease {
            match lease.duplicate_handle(zx::Rights::SAME_RIGHTS) {
                Ok(dup) => handle.wake_lease = Some(dup),
                Err(e) => log::warn!("Failed to duplicate wake lease for active timer: {e:?}"),
            }
        }
        true
    }

    /// Clears the active timer if its ID matches `id`, returning `Some(wake_lease)` on match
    /// (`Some(None)` when it held no lease) or `None` if already cancelled or superseded.
    pub(crate) fn take_if_id(&mut self, id: u64) -> Option<Option<zx::EventPair>> {
        self.active.take_if(|h| h.id == id).map(|mut h| h.wake_lease.take())
    }

    pub(crate) fn id(&self) -> Option<u64> {
        self.active.as_ref().map(|h| h.id)
    }
}

/// Bounded exponential-backoff timer and attempt counter for failed `Unattached` detection
/// retries.
pub(crate) struct DetectionRetrySlot {
    pub(crate) timer: DeadlineSlot,
    attempts: u8,
}

impl DetectionRetrySlot {
    pub(crate) const fn new() -> Self {
        Self { timer: DeadlineSlot::new(), attempts: 0 }
    }

    pub(crate) fn clear(&mut self) {
        self.timer.clear();
        self.attempts = 0;
    }

    pub(crate) const fn matches(&self, attempt: u8) -> bool {
        self.attempts == attempt
    }

    pub(crate) fn is_exhausted(&self, cfg: RecoveryConfig) -> bool {
        !cfg.is_enabled() || (!self.timer.is_active() && self.attempts >= cfg.max_attempts)
    }

    /// Advances `attempts` when a new retry timer may be armed.
    pub(crate) fn next_attempt(&mut self, cfg: RecoveryConfig) -> Option<u8> {
        if self.timer.is_active() || !cfg.is_enabled() || self.attempts >= cfg.max_attempts {
            return None;
        }
        self.attempts += 1;
        Some(self.attempts)
    }
}

/// Due or next-armed timer token returned by [`crate::TypecPort::wait_next_timer`] or
/// [`crate::TypecPort::next_due_timer`] and executed via [`crate::TypecPort::run_timer`].
#[derive(Clone, Copy, Debug)]
pub struct PendingTimer {
    pub(crate) kind: TimerKind,
    pub(crate) id: u64,
    pub(crate) deadline: fasync::BootInstant,
}

impl PendingTimer {
    /// Returns the monotonic boot deadline at which this timer expires.
    pub const fn deadline(&self) -> fasync::BootInstant {
        self.deadline
    }
}

/// Result of calling [`crate::TypecPort::set_enabled`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableStatus {
    /// Port state transition completed synchronously on this call.
    Complete,
    /// Port enable must wait for the remaining `tErrorRecovery` hold; pump
    /// [`crate::TypecPort::wait_next_timer`] / [`crate::TypecPort::run_timer`] until the hold ends.
    ///
    /// A pending hold ends in one of four ways:
    /// 1. `run_timer` returns `Some(TimerOutcome::EnableCompleted(res))` when the hold expires.
    /// 2. `set_enabled(false)` cancels the hold immediately (`Ok(EnableStatus::Complete)` or
    ///    `Err`).
    /// 3. A subsequent `set_enabled(true)` called after the hold deadline finishes inline
    ///    (`Ok(EnableStatus::Complete)` or `Err`), leaving any earlier timer token stale
    ///    (`run_timer` returns `None`).
    /// 4. Dropping a mutating turn future mid-await clears the hold and sets
    ///    [`crate::TypecStatus::turn_aborted`] (`recover_from_reset` does not re-arm it; a
    ///    non-aborted `recover_from_reset` refreshes the hold deadline without ending it).
    Holding,
}

/// Outcome returned by [`crate::TypecPort::run_timer`] when a timer completes a deferred
/// operation that callers may await externally.
#[non_exhaustive]
#[derive(Debug)]
pub enum TimerOutcome {
    /// A deferred [`crate::TypecPort::set_enabled`]`(true)` finished its `tErrorRecovery` hold.
    EnableCompleted(crate::Result<()>),
}

pub(crate) async fn wait_timer(timer: PendingTimer) -> PendingTimer {
    if timer.deadline > fasync::BootInstant::now() {
        fasync::Timer::new(timer.deadline).await;
    }
    timer
}
