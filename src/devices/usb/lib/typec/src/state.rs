// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Synchronous USB Type-C connection state machine (USB Type-C R2.5, Section 4.5.2).

mod sink;

use self::sink::{SinkAttachSample, SinkStage};
use crate::cc::{Accessory, CcPinState, CcStatus, PowerRole, RoleControl, RpValue};
use crate::port::{DebounceDirection, PortType, TypecConfig, TypecState};
use fidl_next_fuchsia_hardware_usb_connector as fconnector;

/// Connection phase of [`Machine`]; projected onto [`TypecState`] by [`Machine::typec_state`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Port is unattached or actively DRP-toggling (`Looking4Connection`), seeded for the given
    /// [`PowerRole`] (`Unattached.SNK` or `Unattached.SRC`).
    Unattached(PowerRole),
    /// `AttachWait.{SNK,SRC}`: qualifying a partner termination before committing `Attached`.
    AttachWait { role: PowerRole, stage: AttachWaitStage },
    /// `Attached.SNK` or `DebugAccessory.SNK`: `cc_status` fixes the attach-time CC pins
    /// (`orientation` and `accessory`), while `rp` tracks the committed Sink `Rp` advertisement.
    AttachedSnk { cc_status: CcStatus, rp: RpValue, stage: SinkStage },
    /// `Attached.SRC`: `cc_status` fixes the attach-time CC pins (`orientation`), `vconn`
    /// latches whether VCONN sourcing was acquired on entry until detach or VCONN fault teardown,
    /// and `disconnecting` tracks an active `tSRCDisconnect` debounce.
    AttachedSrc { cc_status: CcStatus, vconn: bool, disconnecting: bool },
    /// `ErrorRecovery`: CC open for `tErrorRecovery` before entering `Unattached`.
    ErrorRecovery,
    /// `Try.SNK` (R2.5 §4.5.2.2.12): a Sink-preferring DRP presents `Rd` on both pins to see
    /// whether its Source-capable partner switches to `Rp`, falling back once to single-pin `Rd`
    /// on `probed_pin` (`vbus_wait_deadline.is_some()`) if live partner VBUS persists without a
    /// decoded `SNK.Rp` (library extension deviating from R2.5 §4.5.2.2.12.1).
    TrySnk {
        probed_pin: fconnector::Orientation,
        vbus_wait_deadline: Option<zx::BootInstant>,
        stage: TrySnkStage,
    },
    /// `TryWait.SRC` (R2.5 §4.5.2.2.13): the partner did not become a Source, so the port presents
    /// `Rp` again until `tDRPTry` (`deadline`) passes without `SRC.Rd`.
    TryWaitSrc { stage: TryWaitSrcStage, deadline: zx::BootInstant },
}

/// Sub-stage within [`Phase::TrySnk`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrySnkStage {
    /// Waiting `tDRPTry` before monitoring CC (R2.5 §4.5.2.2.12.2).
    WaitingDrpTry,
    /// Debouncing `tTryCCDebounce` (`rp` is whether `SNK.Rp` is on exactly one pin).
    Debouncing { rp: bool },
    /// Polling every `tTryCCDebounce` up to `vbus_wait_deadline` while live VBUS persists with
    /// `CC_STATUS` still `Open` or `Looking4Connection`.
    PollingVbusWait,
    /// `SNK.Rp` held for `tTryCCDebounce`; waiting for VBUS before `Attached.SNK`.
    WaitingForVbus,
}

/// Sub-stage within [`Phase::TryWaitSrc`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TryWaitSrcStage {
    /// Ticking `tTryCCDebounce` while scanning (`rd_seen: false`) or `try_wait_src_debounce` once
    /// `SRC.Rd` is on one pin (`rd_seen: true`).
    Debouncing { rd_seen: bool },
    /// `SRC.Rd` held on one pin for `try_wait_src_debounce`; waiting for `vSafe0V` before
    /// `Attached.SRC` (R2.5 §4.5.2.2.13.2).
    WaitingForVbus,
    /// `tDRPTry` has passed with `SRC.Rd` on both pins, which only a CC change can end, so no tick
    /// runs.
    Parked,
}

impl Phase {
    /// Returns the [`DebounceTimer`] active in `self`, if any.
    const fn debounce_timer(self) -> Option<DebounceTimer> {
        match self {
            Self::AttachWait { stage: AttachWaitStage::DebouncingCc, .. } => {
                Some(DebounceTimer::CcAttach)
            }
            Self::AttachWait { stage: AttachWaitStage::DebouncingSnkExit, .. } => {
                Some(DebounceTimer::SnkExit)
            }
            Self::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::Held(HoldReason::SupplyLost),
            } => Some(DebounceTimer::BulkDischarge),
            Self::AttachedSrc { disconnecting: true, .. } => Some(DebounceTimer::SrcDisconnect),
            Self::AttachedSnk {
                stage: SinkStage::DebouncingRpRise { .. } | SinkStage::DebouncingRpFall { .. },
                ..
            } => Some(DebounceTimer::RpValueChange),
            Self::TrySnk { stage: TrySnkStage::WaitingDrpTry, .. } => Some(DebounceTimer::DrpTry),
            Self::TrySnk { stage: TrySnkStage::Debouncing { .. }, .. } => {
                Some(DebounceTimer::TryCcDebounce { deadline: None })
            }
            Self::TrySnk { vbus_wait_deadline, stage: TrySnkStage::PollingVbusWait, .. } => {
                Some(DebounceTimer::TryCcDebounce { deadline: vbus_wait_deadline })
            }
            Self::TryWaitSrc { stage: TryWaitSrcStage::Debouncing { rd_seen: true }, .. } => {
                Some(DebounceTimer::TryWaitSrcDebounce)
            }
            Self::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: false },
                deadline,
            } => Some(DebounceTimer::TryCcDebounce { deadline: Some(deadline) }),
            _ => None,
        }
    }
}

/// Sub-stage within [`Phase::AttachWait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttachWaitStage {
    /// Debouncing `tCCDebounce` before qualifying VBUS and entering `Attached`.
    DebouncingCc,
    /// `tCCDebounce` has expired; waiting only for VBUS qualification (`vVBUSPresent` for Sink,
    /// `vSafe0V` for Source) before entering `Attached`.
    WaitingForVbus,
    /// `AttachWait.SNK` debouncing `tPDDebounce` after CC open before returning to `Unattached`.
    DebouncingSnkExit,
    /// Holding a partner in `AttachWait.{SNK,SRC}` without an active debounce timer until its CC
    /// terminations change: `SRC.Ra/SRC.Ra` or an unsupported Debug Accessory (`SRC.Rd/SRC.Rd`, or
    /// `Rp/Rp` with `DebugAccessory.SNK` disabled), a failed attach, a failed Source disable, a
    /// VBUS fault, a lost Source supply, or repeated `AttachWait.SRC` discharge timeouts.
    Held(HoldReason),
}

/// Why a partner is held in [`AttachWaitStage::Held`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HoldReason {
    /// Its terminations can never attach: `SRC.Ra/SRC.Ra` or an unsupported Debug Accessory.
    UnsupportedAccessory,
    /// Its attach callbacks failed; [`Machine::retry_held_source_attach`] retries a Source partner
    /// held this way.
    AttachFailed,
    /// Disabling CC terminations (`ROLE_CONTROL` `FORCE_OPEN`) failed while sourcing VBUS; the
    /// partner stays held until unplug or disable succeeds.
    DisableFailed,
    /// A VBUS fault tore down its Source session; it stays held until unplugged.
    VbusFault,
    /// The supply VBUS is sourced from went away; the attach may be retried once it returns.
    SupplyLost,
    /// Two consecutive `AttachWait.SRC` waits timed out before VBUS reached `vSafe0V`; the Sink
    /// partner stays held until unplugged.
    DischargeTimeout,
}

/// Tracks whether `Try.SNK` has already run for the current connection or a recent
/// `TryWait.SRC -> Unattached.SNK` exit, preventing repeated `Try.SNK` loops when a partner misses
/// `TryWait.SRC`'s `tDRPTry` window while expiring after an actual unplug.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TrySnkState {
    /// `Try.SNK` has not run for the current connection (or its cooldown expired).
    #[default]
    Ready,
    /// `Try.SNK` already ran for this connection attempt (or an `AttachWait.SRC` entered before a
    /// `TryWait.SRC` cooldown expired), so `AttachWait.SRC` attaches directly as Source without
    /// re-entering `Try.SNK`. If an `AttachWait.SRC` bounce aborts back to `Unattached` before
    /// committing `Attached.SRC`, `restore_cooldown` restores [`Self::CooldownUntil`].
    SuppressCurrent { restore_cooldown: Option<zx::BootInstant> },
    /// `TryWait.SRC` exited to `Unattached.SNK`; any `AttachWait.SRC` entered before `until`
    /// promotes to [`Self::SuppressCurrent`].
    CooldownUntil(zx::BootInstant),
}

impl HoldReason {
    /// Inspect label.
    const fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedAccessory => "unsupported_accessory",
            Self::AttachFailed => "attach_failed",
            Self::DisableFailed => "disable_failed",
            Self::VbusFault => "vbus_fault",
            Self::SupplyLost => "supply_lost",
            Self::DischargeTimeout => "discharge_timeout",
        }
    }
}

/// Inspect label describing why the port is disabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisabledReasonLabel {
    Requested,
    EnableFailed,
    SourceStuck,
}

impl DisabledReasonLabel {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::EnableFailed => "enable_failed",
            Self::SourceStuck => "source_stuck",
        }
    }
}

/// Synchronous USB Type-C connection state machine (USB Type-C R2.5, Section 4.5.2).
pub(crate) struct Machine {
    /// Most recent `CC_STATUS` sample; use [`Self::visible_cc_status`] to report `Open` while
    /// disabled.
    pub(crate) cc_status: CcStatus,
    /// Why the port is disabled (`Some` iff the port is `Disabled`), emitted as Inspect
    /// `disabled_reason`.
    pub(crate) disabled_reason: Option<DisabledReasonLabel>,
    /// Current connection lifecycle phase; [`Self::typec_state`] projects it onto [`TypecState`].
    phase: Phase,
    /// Whether an `Rp/Rp` Sink Debug Accessory (e.g. SuzyQ) may enter `Attached.SNK`.
    pub(crate) sink_debug_accessory_mode: bool,
    /// Whether VCONN sourcing is enabled in `Attached.SRC` when `SRC.Ra` is present.
    pub(crate) vconn_source: bool,
    /// Port type; a [`PortType::Sink`] port ignores partners it would have to source (`Rd`,
    /// `Ra/Ra`, `Rd/Rd`; R2.5 §4.5.1.4).
    pub(crate) port_type: PortType,
    /// In `AttachWait.SNK`, the earliest sample at the lowest `Rp` level seen since `tCCDebounce`
    /// started; [`Self::commit_attached`] commits both its CC pins and `Rp` when `Rp` rose during
    /// attach qualification and debounces the higher sample for `tRpValueChange` (R2.5 §4.5.2.3).
    sink_attach_base: Option<SinkAttachSample>,
    /// Consecutive `AttachWait.SRC` / `TryWait.SRC` `vSafe0V` timeouts since the last attach,
    /// `AttachWait.SNK`, detach/abort, retry, disable, `Unattached` reset/open-CC/`vSafe0V`, or
    /// reset recovery. Exiting to `ErrorRecovery` on the first timeout and holding a Sink partner
    /// until unplug (`HoldReason::DischargeTimeout`) on the second is library policy under R2.5
    /// §4.5.2.2.8.2.
    consecutive_discharge_timeouts: u8,
    /// `tDRPTry`, before `Try.SNK` monitors CC and the longest `TryWait.SRC` waits for `SRC.Rd`.
    pub(crate) drp_try: zx::BootDuration,
    /// Window after `TryWait.SRC` exits to `Unattached.SNK` during which a re-entering
    /// `AttachWait.SRC` skips repeating `Try.SNK` (`ZERO` disables; `INFINITE` keeps suppressed
    /// until attach/reset/disable).
    pub(crate) try_snk_cooldown: zx::BootDuration,
    /// Per-connection / cooldown `Try.SNK` suppression state.
    try_snk_state: TrySnkState,
    /// Whether the `EnterAttached(Sink)` transition in flight came from `Try.SNK`, so a failed Sink
    /// attach rolls back `try_snk_sink_count`.
    try_snk_sink_committed: bool,
    /// Inspect-only counters and timestamp.
    pub(crate) telemetry: Telemetry,
}

impl Machine {
    #[cfg(test)]
    pub(crate) const fn new() -> Self {
        Self::from_config(&TypecConfig::new())
    }

    pub(crate) const fn from_config(config: &TypecConfig) -> Self {
        Self {
            cc_status: CcStatus::new(CcPinState::Open, CcPinState::Open),
            disabled_reason: None,
            phase: Phase::Unattached(PowerRole::Sink),
            sink_debug_accessory_mode: config.sink_debug_accessory_mode,
            vconn_source: config.vconn_source,
            port_type: config.port_type,
            sink_attach_base: None,
            consecutive_discharge_timeouts: 0,
            drp_try: config.drp_try,
            try_snk_cooldown: config.try_snk_cooldown,
            try_snk_state: TrySnkState::Ready,
            try_snk_sink_committed: false,
            telemetry: Telemetry::new(),
        }
    }

    /// Projects current phase and disabled state onto the public [`TypecState`].
    pub(crate) const fn typec_state(&self) -> TypecState {
        if self.disabled_reason.is_some() {
            return TypecState::Disabled;
        }
        match self.phase {
            Phase::Unattached(PowerRole::Source) => TypecState::UnattachedSrc,
            Phase::Unattached(PowerRole::Sink) => TypecState::UnattachedSnk,
            Phase::AttachWait { role: PowerRole::Sink, .. } => TypecState::AttachWaitSnk,
            Phase::AttachWait { role: PowerRole::Source, .. } => TypecState::AttachWaitSrc,
            Phase::AttachedSnk { cc_status, .. } if self.is_debug_accessory(cc_status) => {
                TypecState::DebugAccessorySnk
            }
            Phase::AttachedSnk { .. } => TypecState::AttachedSnk,
            Phase::AttachedSrc { .. } => TypecState::AttachedSrc,
            Phase::ErrorRecovery => TypecState::ErrorRecovery,
            Phase::TrySnk { .. } => TypecState::TrySnk,
            Phase::TryWaitSrc { .. } => TypecState::TryWaitSrc,
        }
    }

    /// Returns `true` if `cc` is a DTS Source (`Rp/Rp`) that may enter `DebugAccessory.SNK`.
    const fn is_debug_accessory(&self, cc: CcStatus) -> bool {
        self.sink_debug_accessory_mode
            && matches!(cc.accessory(), Some(Accessory::DebugAccessorySnk))
    }

    /// Returns the `ROLE_CONTROL` presented in the current `Unattached` sub-state: the
    /// [`PortType`]'s value for `Unattached.SNK`, or the `Rp` toggle seed for `Unattached.SRC`.
    pub(crate) const fn unattached_role_control(&self) -> RoleControl {
        match (self.port_type, self.phase) {
            (PortType::Drp(_), Phase::Unattached(PowerRole::Source)) => RoleControl::DRP_RP,
            (port_type, _) => port_type.role_control(),
        }
    }

    /// Returns the active session classification for `set_port_type` and `retry_pending_detection`:
    /// `None` in `Unattached` or `ErrorRecovery`, `Some(PowerRole::Sink)` for Sink sessions (which
    /// also remain valid on `PortType::Sink`), and `Some(PowerRole::Source)` for all DRP-only
    /// sessions (`AttachWait.SRC`, `Try.SNK`, `TryWait.SRC`, `Attached.SRC`) that `set_port_type`
    /// must tear down when leaving [`PortType::Drp`].
    pub(crate) const fn session_role(&self) -> Option<PowerRole> {
        match self.phase {
            Phase::Unattached(_) | Phase::ErrorRecovery => None,
            Phase::AttachWait { role, .. } => Some(role),
            Phase::AttachedSnk { .. } => Some(PowerRole::Sink),
            Phase::AttachedSrc { .. } | Phase::TrySnk { .. } | Phase::TryWaitSrc { .. } => {
                Some(PowerRole::Source)
            }
        }
    }

    /// Replaces the `Unattached` toggle seed when currently in `Phase::Unattached`.
    pub(crate) fn set_unattached_seed(&mut self, role: PowerRole) {
        if matches!(self.phase, Phase::Unattached(_)) {
            self.set_phase(Phase::Unattached(role));
        }
    }

    pub(crate) const fn is_disabled(&self) -> bool {
        self.disabled_reason.is_some()
    }

    /// Plug orientation when attached to a standard single-pin Source partner (`SNK.Rp` on one CC
    /// pin), or `None` for `DebugAccessory.SNK`, non-Sink phases, or Source sessions.
    pub(crate) fn standard_sink_orientation(&self) -> Option<fconnector::Orientation> {
        match self.phase {
            Phase::AttachedSnk { cc_status, .. } if cc_status.rp_on_one_pin() => {
                cc_status.orientation()
            }
            _ => None,
        }
    }

    /// Returns why a partner is held in `AttachWait`, or `None` if no partner is held.
    pub(crate) const fn hold_reason(&self) -> Option<HoldReason> {
        match self.phase {
            Phase::AttachWait { stage: AttachWaitStage::Held(reason), .. } => Some(reason),
            _ => None,
        }
    }

    /// Returns `true` while a partner is held in `AttachWait` until its terminations change.
    pub(crate) const fn is_partner_held(&self) -> bool {
        self.hold_reason().is_some()
    }

    /// Returns the `tDRPTry` deadline while in `Try.SNK` VBUS-present polling or
    /// [`Phase::TryWaitSrc`], if set.
    #[cfg(test)]
    pub(crate) const fn try_deadline(&self) -> Option<zx::BootInstant> {
        match self.phase {
            Phase::TrySnk { vbus_wait_deadline, .. } => vbus_wait_deadline,
            Phase::TryWaitSrc { deadline, .. } => Some(deadline),
            _ => None,
        }
    }

    /// Returns the single-pin `Rd` [`RoleControl`] for the probed pin while in `Try.SNK`.
    pub(crate) const fn try_snk_single_pin_role(&self) -> Option<RoleControl> {
        match self.phase {
            Phase::TrySnk { probed_pin, .. } => {
                Some(RoleControl::STATIC_RD.resolved(PowerRole::Sink, Some(probed_pin)))
            }
            _ => None,
        }
    }

    /// Returns `true` when `Try.SNK` is debouncing or polling with no `SNK.Rp` seen yet, `cc` is
    /// still `Open` or `Looking4Connection`, and any `tDRPTry` VBUS-wait deadline is still in the
    /// future.
    pub(crate) fn can_extend_try_snk_vbus_wait(&self, cc: CcStatus, now: zx::BootInstant) -> bool {
        let Phase::TrySnk {
            vbus_wait_deadline,
            stage: TrySnkStage::Debouncing { rp: false } | TrySnkStage::PollingVbusWait,
            ..
        } = self.phase
        else {
            return false;
        };
        vbus_wait_deadline.is_none_or(|deadline| now < deadline)
            && (cc.looking4connection
                || (matches!(cc.cc1, CcPinState::Open) && matches!(cc.cc2, CcPinState::Open)))
    }

    /// Inspect label for why a partner is held, or `none` if no partner is held.
    pub(crate) const fn partner_held_reason(&self) -> &'static str {
        match self.hold_reason() {
            Some(reason) => reason.as_str(),
            None => "none",
        }
    }

    /// Returns `true` when the port is in `Attached.SRC`, `TryWait.SRC` with `SRC.Rd` on one pin,
    /// or `AttachWait.SRC` other than a hold for an unsupported accessory, prior VBUS fault, failed
    /// disable, or discharge timeout.
    pub(crate) const fn has_faultable_source_session(&self) -> bool {
        if self.is_disabled() {
            return false;
        }
        match self.phase {
            Phase::AttachedSrc { .. } => true,
            Phase::TryWaitSrc { .. } if self.cc_status.rd_on_one_pin() => true,
            Phase::AttachWait { role: PowerRole::Source, stage } => !matches!(
                stage,
                AttachWaitStage::Held(
                    HoldReason::VbusFault
                        | HoldReason::UnsupportedAccessory
                        | HoldReason::DisableFailed
                        | HoldReason::DischargeTimeout
                )
            ),
            _ => false,
        }
    }

    /// Returns `true` when [`Self::cc_status`] currently matches an attachable Sink partner
    /// (`PowerRole::Source` in host role).
    pub(crate) fn has_attachable_source_cc(&self) -> bool {
        self.classify(self.cc_status)
            == Some(ClassifiedPartner { role: PowerRole::Source, attachable: true })
    }

    /// Returns `true` while consecutive `AttachWait.SRC` `vSafe0V` timeouts remain non-zero.
    pub(crate) const fn has_pending_discharge_timeouts(&self) -> bool {
        self.consecutive_discharge_timeouts > 0
    }

    /// Returns `true` when `phase` is an attached state (`Attached.SNK`, `DebugAccessory.SNK`, or
    /// `Attached.SRC`).
    pub(crate) const fn is_attached_phase(&self) -> bool {
        matches!(self.phase, Phase::AttachedSnk { .. } | Phase::AttachedSrc { .. })
    }

    /// Returns the plug [`fconnector::Orientation`] with latched VCONN ownership in standard
    /// `Attached.SRC`, or `None` when disabled or VCONN is inactive.
    pub(crate) const fn vconn_orientation(&self) -> Option<fconnector::Orientation> {
        if self.is_disabled() {
            return None;
        }
        match self.phase {
            Phase::AttachedSrc { cc_status, vconn: true, .. } => cc_status.orientation(),
            _ => None,
        }
    }

    /// Returns `true` when the port should drive VCONN: enabled, in `Attached.SRC`, and VCONN
    /// ownership is latched.
    pub(crate) const fn should_source_vconn(&self) -> bool {
        self.vconn_orientation().is_some()
    }

    /// Clears latched VCONN ownership after turning VCONN off for a fault while remaining in
    /// `Attached.SRC`.
    pub(crate) fn clear_attached_vconn(&mut self) {
        if let Phase::AttachedSrc { cc_status, disconnecting, .. } = self.phase {
            self.set_phase(Phase::AttachedSrc { cc_status, vconn: false, disconnecting });
        }
    }

    /// Returns `true` while a Sink partner is held in `AttachWait.SNK` until its terminations
    /// change.
    pub(crate) const fn is_held_sink(&self) -> bool {
        !self.is_disabled()
            && matches!(
                self.phase,
                Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::Held(..) }
            )
    }

    /// Returns the externally visible `CC_STATUS` (`Open` while disabled).
    pub(crate) fn visible_cc_status(&self) -> CcStatus {
        if self.is_disabled() { CcStatus::default() } else { self.cc_status }
    }

    /// Returns the [`DebounceDirection`] of an uncommitted debounce phase in [`Self::phase`].
    pub(crate) const fn uncommitted_debounce_direction(&self) -> Option<DebounceDirection> {
        match self.phase {
            Phase::AttachWait { stage: AttachWaitStage::DebouncingCc, .. }
            | Phase::TrySnk {
                stage:
                    TrySnkStage::WaitingDrpTry
                    | TrySnkStage::Debouncing { .. }
                    | TrySnkStage::PollingVbusWait,
                ..
            }
            | Phase::TryWaitSrc { stage: TryWaitSrcStage::Debouncing { .. }, .. } => {
                Some(DebounceDirection::Attach)
            }
            Phase::AttachWait { stage: AttachWaitStage::DebouncingSnkExit, .. }
            | Phase::AttachedSrc { disconnecting: true, .. } => Some(DebounceDirection::Disconnect),
            _ => None,
        }
    }

    /// Returns the [`DebounceTimer`] active in the current phase, if any.
    pub(crate) const fn debounce_timer(&self) -> Option<DebounceTimer> {
        self.phase.debounce_timer()
    }

    fn set_phase(&mut self, next_phase: Phase) {
        debug_assert!(!matches!(
            next_phase,
            Phase::AttachedSrc { vconn: true, .. } if !self.vconn_source
        ));
        self.phase = next_phase;
        self.try_snk_sink_committed = false;
        match next_phase {
            Phase::Unattached(_) => {
                self.try_snk_state = match self.try_snk_state {
                    TrySnkState::SuppressCurrent { restore_cooldown: Some(until) } => {
                        TrySnkState::CooldownUntil(until)
                    }
                    TrySnkState::SuppressCurrent { restore_cooldown: None } => TrySnkState::Ready,
                    other => other,
                };
            }
            Phase::AttachWait { role: PowerRole::Sink, .. }
            | Phase::AttachedSnk { .. }
            | Phase::ErrorRecovery => {
                self.try_snk_state = TrySnkState::Ready;
            }
            _ => {}
        }
        // Only `AttachWait.SNK` (or `record_attached` once `Attached.SNK` succeeds) clears the
        // counter; keeping it across `Try.SNK` ensures two consecutive `TryWait.SRC` timeouts
        // still hold an attachable partner (`HoldReason::DischargeTimeout`) if `AttachWait.SRC`
        // passed at `vSafe0V`.
        if matches!(next_phase, Phase::AttachWait { role: PowerRole::Sink, .. }) {
            self.consecutive_discharge_timeouts = 0;
        }
        if !matches!(
            next_phase,
            Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc | AttachWaitStage::WaitingForVbus
            } | Phase::TrySnk {
                stage: TrySnkStage::Debouncing { rp: true } | TrySnkStage::WaitingForVbus,
                ..
            }
        ) {
            self.sink_attach_base = None;
        }
    }

    /// Records an `AttachWait.SRC` `vSafe0V` timeout, returning `true` when repeated consecutive
    /// timeouts require holding the partner (or resetting via `ErrorRecovery` if no Sink is on CC).
    pub(crate) fn record_source_vsafe0v_timeout(&mut self) -> bool {
        self.consecutive_discharge_timeouts = self.consecutive_discharge_timeouts.saturating_add(1);
        self.consecutive_discharge_timeouts > 1
    }

    /// Clears the consecutive `AttachWait.SRC` `vSafe0V` timeout counter.
    pub(crate) fn reset_discharge_timeouts(&mut self) {
        self.consecutive_discharge_timeouts = 0;
    }

    /// Returns the `CC_STATUS` that drives [`Self::orientation`] and [`Self::accessory`].
    fn active_cc(&self) -> Option<CcStatus> {
        if self.is_disabled() {
            return None;
        }
        match self.phase {
            Phase::AttachedSnk { cc_status, .. } | Phase::AttachedSrc { cc_status, .. } => {
                Some(cc_status)
            }
            Phase::AttachWait {
                stage: AttachWaitStage::DebouncingCc | AttachWaitStage::WaitingForVbus,
                ..
            } => Some(self.cc_status),
            Phase::Unattached(_)
            | Phase::ErrorRecovery
            | Phase::TrySnk { .. }
            | Phase::TryWaitSrc { .. }
            | Phase::AttachWait {
                stage: AttachWaitStage::DebouncingSnkExit | AttachWaitStage::Held(..),
                ..
            } => None,
        }
    }

    /// Plug orientation of the committed attachment or debounce candidate.
    pub(crate) fn orientation(&self) -> Option<fconnector::Orientation> {
        self.active_cc()?.orientation()
    }

    /// Supported accessory of the committed attachment or debounce candidate.
    pub(crate) fn accessory(&self) -> Option<Accessory> {
        match self.active_cc()?.accessory() {
            Some(Accessory::DebugAccessorySnk) if self.sink_debug_accessory_mode => {
                Some(Accessory::DebugAccessorySnk)
            }
            Some(Accessory::DebugAccessorySnk | Accessory::UnorientedDebugAccessorySrc) | None => {
                None
            }
        }
    }

    /// `Rp` level the attached Source advertises, as last committed in `Attached.SNK` or
    /// `DebugAccessory.SNK`: a new level counts only once stable for `tRpValueChange` (R2.5
    /// §4.5.2.3). `None` unless attached as a Sink.
    pub(crate) fn sink_rp_level(&self) -> Option<RpValue> {
        match self.phase {
            Phase::AttachedSnk { rp, .. } if !self.is_disabled() => Some(rp),
            _ => None,
        }
    }

    /// Increments `attach_count` (plus `source_attach_count` for Source attaches and
    /// `try_snk_sink_count` when attaching as Sink from `Try.SNK`) and clears consecutive discharge
    /// timeouts once `on_partner_attached` succeeds.
    pub(crate) fn record_attached(&mut self) {
        self.telemetry.attach_count += 1;
        if matches!(self.phase, Phase::AttachedSrc { .. }) {
            self.telemetry.source_attach_count += 1;
        }
        if std::mem::take(&mut self.try_snk_sink_committed) {
            self.telemetry.try_snk_sink_count += 1;
        }
        if let TrySnkState::SuppressCurrent { restore_cooldown } = &mut self.try_snk_state {
            *restore_cooldown = None;
        }
        self.consecutive_discharge_timeouts = 0;
    }

    /// Rolls back a failed `Attached` commit for `role` and, if the port is still enabled in
    /// `Attached(role)`, holds the partner in `AttachWait` until its terminations change; returns
    /// whether it entered the hold. A held Source partner may be retried through
    /// [`Self::retry_held_source_attach`].
    pub(crate) fn hold_failed_attach(&mut self, role: PowerRole) -> bool {
        let failures = match role {
            PowerRole::Sink => &mut self.telemetry.sink_attach_failure_count,
            PowerRole::Source => &mut self.telemetry.source_attach_failure_count,
        };
        *failures += 1;
        let is_attached_in_role = matches!(
            (role, self.phase),
            (PowerRole::Sink, Phase::AttachedSnk { .. })
                | (PowerRole::Source, Phase::AttachedSrc { .. })
        );
        if is_attached_in_role && !self.is_disabled() {
            self.set_phase(Phase::AttachWait {
                role,
                stage: AttachWaitStage::Held(HoldReason::AttachFailed),
            });
            return true;
        }
        false
    }

    /// Holds a steady Source partner in `AttachWait.SRC` without re-attaching after a failed
    /// `ROLE_CONTROL` `FORCE_OPEN` disable stopped Source VBUS while `Rp` remained on CC.
    pub(crate) fn hold_detached_source(&mut self) {
        debug_assert!(matches!(self.phase, Phase::AttachedSrc { disconnecting: false, .. }));
        self.set_phase(Phase::AttachWait {
            role: PowerRole::Source,
            stage: AttachWaitStage::Held(HoldReason::DisableFailed),
        });
    }

    /// Clears `cc_status` and enters [`Phase::ErrorRecovery`].
    pub(crate) fn enter_error_recovery(&mut self) {
        if self.uncommitted_debounce_direction().is_some() {
            self.telemetry.debounce_cancelled_count += 1;
        }
        self.cc_status = CcStatus::default();
        self.set_phase(Phase::ErrorRecovery);
    }

    /// Leaves [`Phase::ErrorRecovery`] for `Unattached.SNK` if still enabled in `ErrorRecovery`,
    /// returning whether the phase changed.
    pub(crate) fn exit_error_recovery(&mut self) -> bool {
        if self.is_disabled() || self.phase != Phase::ErrorRecovery {
            return false;
        }
        self.set_phase(Phase::Unattached(PowerRole::Sink));
        true
    }

    /// Holds a Source partner in `AttachWait.SRC` after its session ended for `reason`; returns
    /// whether `Attached.SRC` had an uncommitted `tSRCDisconnect` in flight.
    pub(crate) fn hold_source_partner(&mut self, reason: HoldReason) -> bool {
        if self.uncommitted_debounce_direction().is_some() {
            self.telemetry.debounce_cancelled_count += 1;
        }
        let (was_disconnecting, committed_cc) = match self.phase {
            Phase::AttachedSrc { cc_status, disconnecting, .. } => (disconnecting, Some(cc_status)),
            _ => (false, None),
        };
        if let Some(cc) = committed_cc {
            self.cc_status = cc;
        }
        self.set_phase(Phase::AttachWait {
            role: PowerRole::Source,
            stage: AttachWaitStage::Held(reason),
        });
        was_disconnecting
    }

    /// Returns a partner held in `AttachWait.SRC` after a failed Source attach or a lost supply to
    /// waiting for `vSafe0V`, so the attach is qualified again, returning the previous
    /// [`HoldReason`] when it did. Partners held for unattachable terminations
    /// (`SRC.Ra/SRC.Ra`, `SRC.Rd/SRC.Rd`), after a VBUS fault, after a failed disable, or after
    /// repeated discharge timeouts stay held.
    pub(crate) fn retry_held_source_attach(&mut self) -> Option<HoldReason> {
        let Phase::AttachWait {
            role: PowerRole::Source,
            stage:
                AttachWaitStage::Held(prev_reason @ (HoldReason::AttachFailed | HoldReason::SupplyLost)),
        } = self.phase
        else {
            return None;
        };
        if self.is_disabled()
            || self.classify(self.cc_status)
                != Some(ClassifiedPartner { role: PowerRole::Source, attachable: true })
        {
            return None;
        }
        self.consecutive_discharge_timeouts = 0;
        self.set_phase(Phase::AttachWait {
            role: PowerRole::Source,
            stage: AttachWaitStage::WaitingForVbus,
        });
        Some(prev_reason)
    }

    /// Re-holds a partner still in `AttachWait.SRC` (`WaitingForVbus`) under `reason` if
    /// re-qualifying VBUS failed before transitioning out of `WaitingForVbus`.
    pub(crate) fn rehold_waiting_source(&mut self, reason: HoldReason) -> bool {
        if !self.is_disabled()
            && self.phase
                == (Phase::AttachWait {
                    role: PowerRole::Source,
                    stage: AttachWaitStage::WaitingForVbus,
                })
        {
            self.hold_source_partner(reason);
            true
        } else {
            false
        }
    }

    /// Clears an active `TryWait.SRC` cooldown without resetting an in-progress `Try.SNK` /
    /// `TryWait.SRC` once-per-connection suppression latch.
    pub(crate) fn clear_try_snk_cooldown(&mut self) {
        if matches!(
            self.try_snk_state,
            TrySnkState::CooldownUntil(_)
                | TrySnkState::SuppressCurrent { restore_cooldown: Some(_) }
        ) {
            self.try_snk_state = TrySnkState::Ready;
        }
    }

    /// Enters `Phase::Unattached(role)`, clearing any pre-`Unattached` partner termination from
    /// [`Self::cc_status`] and reporting whether one was present (`resample_cc`).
    fn enter_unattached(&mut self, role: PowerRole, detached_from: Option<PowerRole>) -> Step {
        let resample_cc = self.classify(self.cc_status).is_some();
        if resample_cc {
            self.cc_status = CcStatus::default();
        }
        self.consecutive_discharge_timeouts = 0;
        self.set_phase(Phase::Unattached(role));
        Step::Advanced(Some(Effect::EnterUnattached { detached_from, resample_cc }))
    }

    /// Settles `phase` when cancelling an uncommitted debounce (`AttachedSrc { disconnecting: true
    /// }` or `SinkStage::DebouncingRp*` returns to steady attachment while keeping the committed
    /// `Rp` level; `Unattached` preserves its seed while `AttachWait` resets to `Unattached.SNK`).
    pub(crate) fn cancel_debounce(&mut self) {
        if self.uncommitted_debounce_direction().is_some() {
            self.telemetry.debounce_cancelled_count += 1;
        }
        match self.phase {
            Phase::AttachedSrc { cc_status, vconn, .. } => {
                self.cc_status = cc_status;
                self.set_phase(Phase::AttachedSrc { cc_status, vconn, disconnecting: false });
            }
            Phase::AttachedSnk {
                cc_status,
                rp,
                stage: SinkStage::DebouncingRpRise { .. } | SinkStage::DebouncingRpFall { .. },
            } => {
                self.set_sink_stage(cc_status, rp, SinkStage::Steady);
            }
            Phase::AttachedSnk { stage: SinkStage::Steady, .. } | Phase::ErrorRecovery => {}
            Phase::Unattached(_) => {
                self.cc_status = CcStatus::default();
            }
            Phase::AttachWait { .. } | Phase::TrySnk { .. } | Phase::TryWaitSrc { .. } => {
                self.cc_status = CcStatus::default();
                self.consecutive_discharge_timeouts = 0;
                self.try_snk_state = TrySnkState::Ready;
                self.set_phase(Phase::Unattached(PowerRole::Sink));
            }
        }
    }

    /// Enters `Disabled` with `reason`, returning `true` if previously enabled.
    pub(crate) fn enter_disabled(&mut self, reason: DisabledReasonLabel) -> bool {
        if self.disabled_reason.is_some() {
            return false;
        }
        self.cancel_debounce();
        self.consecutive_discharge_timeouts = 0;
        self.try_snk_state = TrySnkState::Ready;
        self.disabled_reason = Some(reason);
        true
    }

    /// Exits `Disabled`, returning `true` if previously disabled.
    pub(crate) fn exit_disabled(&mut self) -> bool {
        if self.disabled_reason.take().is_none() {
            return false;
        }
        self.consecutive_discharge_timeouts = 0;
        true
    }

    #[cfg(test)]
    pub(crate) fn set_disabled(&mut self, disabled: bool) -> bool {
        if disabled {
            self.enter_disabled(DisabledReasonLabel::Requested)
        } else {
            self.exit_disabled()
        }
    }

    /// Resets the port to disconnected (`disabled` flag preserved) and cancels any uncommitted
    /// debounce.
    pub(crate) fn reset_to_disconnected(&mut self) {
        if self.uncommitted_debounce_direction().is_some() {
            self.telemetry.debounce_cancelled_count += 1;
        }
        self.cc_status = CcStatus::default();
        self.consecutive_discharge_timeouts = 0;
        self.try_snk_state = TrySnkState::Ready;
        self.set_phase(Phase::Unattached(PowerRole::Sink));
    }

    /// Advances the state machine on `event` by dispatching on the current [`Phase`], ending or
    /// parking `TryWait.SRC` once its `tDRPTry` deadline passes without single-pin `SRC.Rd`.
    pub(crate) fn transition(&mut self, event: Event, now: zx::BootInstant) -> Step {
        if self.ignores_event(event) {
            return Step::Absorbed;
        }
        let cc = event.cc();
        let prev_cc = std::mem::replace(&mut self.cc_status, cc);

        match self.phase {
            Phase::Unattached(role) => {
                self.enter_attach_wait(WaitOrigin::Unattached(role), cc, now)
            }
            Phase::AttachWait { role, stage } => {
                self.attach_wait_transition(role, stage, event, prev_cc, now)
            }
            Phase::AttachedSnk { cc_status: committed_cc, rp: committed_rp, stage } => {
                self.sink_attached_transition(committed_cc, committed_rp, stage, event)
            }
            Phase::AttachedSrc { cc_status: committed_cc, vconn, disconnecting } => {
                self.source_attached_transition(committed_cc, vconn, disconnecting, event)
            }
            // CC is open for `tErrorRecovery`; the runner leaves this state.
            Phase::ErrorRecovery => Step::Absorbed,
            Phase::TrySnk { probed_pin, vbus_wait_deadline, stage } => {
                self.try_snk_transition(probed_pin, vbus_wait_deadline, stage, event, prev_cc, now)
            }
            Phase::TryWaitSrc { stage, deadline } => {
                let step = self.try_wait_src_transition(stage, deadline, event, prev_cc, now);
                if !matches!(step, Step::Advanced(Some(_)))
                    && let Some(timed_out) = self.try_wait_src_timed_out(now)
                {
                    return timed_out;
                }
                step
            }
        }
    }

    /// Returns `true` when the current [`Phase`] ignores `event` without updating
    /// [`Self::cc_status`] or touching any running debounce timer.
    const fn ignores_event(&self, event: Event) -> bool {
        if self.is_disabled() || matches!(self.phase, Phase::ErrorRecovery) {
            return true;
        }
        if matches!(self.phase, Phase::TrySnk { stage: TrySnkStage::WaitingDrpTry, .. })
            && !matches!(event, Event::DebounceExpired { .. })
        {
            return true;
        }
        match event {
            Event::DebounceExpired { .. } => self.phase.debounce_timer().is_none(),
            Event::VbusChanged { vbus_ready, .. } => !matches!(
                (self.vbus_action(), vbus_ready),
                (VbusAction::QualifyAttach(_), true) | (VbusAction::CheckSinkDisconnect, false)
            ),
            // Ignore transient `Looking4Connection == 1` samples in phases that cannot stall on a
            // persistent sample: autonomous DRP toggling (`Unattached`) and `Attached.SNK` (which
            // detaches on VBUS loss rather than CC). `AttachWait` leaves `DRP = 1` untouched until
            // attach, so `Looking4Connection` is not pulsed during `tCCDebounce` and triggers
            // `AttachWait` exit right away; `Attached.SRC` debounces `tSRCDisconnect` floored above
            // TCPCI's settle window (`APPLY_RC_SETTLE_FLOOR`).
            Event::CcChanged(cc) => {
                cc.looking4connection
                    && matches!(self.phase, Phase::Unattached(_) | Phase::AttachedSnk { .. })
            }
        }
    }

    fn attach_wait_transition(
        &mut self,
        role: PowerRole,
        stage: AttachWaitStage,
        event: Event,
        prev_cc: CcStatus,
        now: zx::BootInstant,
    ) -> Step {
        match (stage, event) {
            // Keep the `tPDDebounce` exit timer running while CC remains Open/toggling.
            (AttachWaitStage::DebouncingSnkExit, Event::CcChanged(cc))
                if self.classify(cc).is_none() =>
            {
                Step::Absorbed
            }
            // `tPDDebounce` elapsed with CC still Open (USB Type-C R2.5 §4.5.2.2.4.2): a DRP
            // enters `Unattached.SRC` rather than `Unattached.SNK`.
            (AttachWaitStage::DebouncingSnkExit, Event::DebounceExpired { cc, .. })
                if self.classify(cc).is_none() =>
            {
                let unattached_role = match self.port_type {
                    PortType::Drp(_) => PowerRole::Source,
                    PortType::Sink => PowerRole::Sink,
                };
                self.enter_unattached(unattached_role, None)
            }
            // A held partner stays held until its terminations change; unattachable accessory
            // holds (`SRC.Ra/SRC.Ra`, unsupported DAM) absorb any unattachable termination in the
            // same role, whereas fault/lost-supply holds stay distinct until the exact partner changes.
            (AttachWaitStage::Held(reason), Event::CcChanged(cc))
                if self.matches_partner(role, prev_cc, cc)
                    || (reason == HoldReason::UnsupportedAccessory
                        && matches!(
                            self.classify(cc),
                            Some(ClassifiedPartner { role: r, attachable: false }) if r == role
                        )) =>
            {
                Step::Absorbed
            }
            // Same-pin `Rp` value or `Ra` change does not reset `tCCDebounce` or VBUS wait; a
            // new `Rp` level must still be stable for `tRpValueChange` once attached.
            (
                AttachWaitStage::DebouncingCc | AttachWaitStage::WaitingForVbus,
                Event::CcChanged(cc),
            ) if self.matches_partner(role, prev_cc, cc) => {
                self.note_sink_attach_sample(role, prev_cc, cc);
                Step::Absorbed
            }
            // `tCCDebounce` elapsed: commit if VBUS is qualified (`vSafe0V` / `vVBUSPresent`),
            // otherwise wait in `AttachWait` for `Event::VbusChanged`.
            (AttachWaitStage::DebouncingCc, Event::DebounceExpired { cc, vbus_ready })
                if self.matches_partner(role, prev_cc, cc) =>
            {
                self.note_sink_attach_sample(role, prev_cc, cc);
                if vbus_ready {
                    self.attach_or_try_snk(role, cc)
                } else {
                    self.set_phase(Phase::AttachWait {
                        role,
                        stage: AttachWaitStage::WaitingForVbus,
                    });
                    Step::Advanced(None)
                }
            }
            // VBUS became qualified after `tCCDebounce` had already completed.
            (AttachWaitStage::WaitingForVbus, Event::VbusChanged { cc, .. })
                if self.matches_partner(role, prev_cc, cc) =>
            {
                self.note_sink_attach_sample(role, prev_cc, cc);
                self.attach_or_try_snk(role, cc)
            }
            // Partner role, CC pin, or Open state changed: re-evaluate `AttachWait`.
            (
                _,
                Event::CcChanged(cc)
                | Event::DebounceExpired { cc, .. }
                | Event::VbusChanged { cc, .. },
            ) => {
                if self.uncommitted_debounce_direction().is_some() {
                    self.telemetry.debounce_cancelled_count += 1;
                }
                self.enter_attach_wait(WaitOrigin::AttachWait(role), cc, now)
            }
        }
    }

    /// Commits `Attached.*`, except that a Sink-preferring DRP goes to `Try.SNK` instead of
    /// `Attached.SRC`, once per connection (R2.5 §4.5.2.2.8.2, §4.5.1.4.1).
    fn attach_or_try_snk(&mut self, role: PowerRole, cc: CcStatus) -> Step {
        if role == PowerRole::Source
            && self.port_type.try_snk_enabled()
            && self.try_snk_state == TrySnkState::Ready
        {
            let Some(probed_pin) = cc.orientation() else {
                debug_assert!(false, "attachable Source CC must have orientation: {cc:?}");
                return self.commit_attached(role, cc);
            };
            self.try_snk_state = TrySnkState::SuppressCurrent { restore_cooldown: None };
            self.telemetry.try_snk_count += 1;
            self.set_phase(Phase::TrySnk {
                probed_pin,
                vbus_wait_deadline: None,
                stage: TrySnkStage::WaitingDrpTry,
            });
            return Step::Advanced(Some(Effect::EnterTrySnk));
        }
        self.commit_attached(role, cc)
    }

    /// Exits `TryWait.SRC` to `Unattached.SNK`, arming [`TrySnkState::CooldownUntil`] when
    /// `try_snk_cooldown` is positive so a still-connected partner that missed `tDRPTry` does not
    /// loop through `Try.SNK` again on the next DRP toggle.
    fn exit_try_wait_src_to_unattached(&mut self, now: zx::BootInstant) -> Step {
        let step = self.enter_unattached(PowerRole::Sink, None);
        if self.try_snk_cooldown > zx::BootDuration::ZERO {
            self.try_snk_state = TrySnkState::CooldownUntil(now + self.try_snk_cooldown);
        }
        step
    }

    /// Enters `TryWait.SRC` with `deadline = now + self.drp_try`.
    fn enter_try_wait_src(&mut self, now: zx::BootInstant) -> Step {
        self.set_phase(Phase::TryWaitSrc {
            stage: TryWaitSrcStage::Debouncing { rd_seen: false },
            deadline: now + self.drp_try,
        });
        Step::Advanced(Some(Effect::EnterTryWaitSrc))
    }

    fn commit_try_snk_sink(&mut self, prev_cc: CcStatus, cc: CcStatus) -> Step {
        self.note_sink_attach_sample(PowerRole::Sink, prev_cc, cc);
        let step = self.commit_attached(PowerRole::Sink, cc);
        self.try_snk_sink_committed = true;
        step
    }

    fn poll_try_snk_vbus_wait(
        &mut self,
        probed_pin: fconnector::Orientation,
        vbus_wait_deadline: Option<zx::BootInstant>,
        now: zx::BootInstant,
    ) -> Step {
        let first_probe = vbus_wait_deadline.is_none();
        let deadline = vbus_wait_deadline.unwrap_or_else(|| now + self.drp_try);
        if now >= deadline {
            return self.enter_try_wait_src(now);
        }
        let effect = first_probe.then(|| {
            Effect::ProbeTrySnkSinglePinRd(
                RoleControl::STATIC_RD.resolved(PowerRole::Sink, Some(probed_pin)),
            )
        });
        self.set_phase(Phase::TrySnk {
            probed_pin,
            vbus_wait_deadline: Some(deadline),
            stage: TrySnkStage::PollingVbusWait,
        });
        Step::Advanced(effect)
    }

    /// `Try.SNK` (R2.5 §4.5.2.2.12.2): after `tDRPTry`, attaches as a Sink once `SNK.Rp` has been
    /// on exactly one pin for `tTryCCDebounce` and VBUS is present, or goes to `TryWait.SRC` once
    /// `SNK.Rp` has been absent for `tTryCCDebounce` (extending polling every `tTryCCDebounce` up
    /// to `+tDRPTry` with a one-time single-pin `Rd` probe when live VBUS arrives without decoded
    /// `Rp`). With `SNK.Rp` but no VBUS it waits for either to change, without a bound: a DRP
    /// partner may take `tCCDebounce` and more to source VBUS (R2.5 §4.5.3.1.4 CASE 3).
    fn try_snk_transition(
        &mut self,
        probed_pin: fconnector::Orientation,
        vbus_wait_deadline: Option<zx::BootInstant>,
        stage: TrySnkStage,
        event: Event,
        prev_cc: CcStatus,
        now: zx::BootInstant,
    ) -> Step {
        let cc = self.cc_status;
        let rp = cc.rp_on_one_pin();
        // A partner that adds, drops, or moves its `Rp` restarts `tTryCCDebounce`.
        let rp_changed =
            rp != prev_cc.rp_on_one_pin() || (rp && !prev_cc.shares_connected_cc_pin(cc));
        let next = |stage| Phase::TrySnk { probed_pin, vbus_wait_deadline, stage };
        match (stage, event) {
            (TrySnkStage::WaitingDrpTry, Event::DebounceExpired { .. }) => {
                self.set_phase(next(TrySnkStage::Debouncing { rp }));
                self.sink_attach_base = None;
                if rp {
                    self.note_sink_attach_sample(PowerRole::Sink, cc, cc);
                }
                Step::Advanced(None)
            }
            (
                TrySnkStage::Debouncing { rp: debounced },
                Event::DebounceExpired { vbus_ready, .. },
            ) if debounced == rp && !rp_changed => match (rp, vbus_ready) {
                (true, true) => self.commit_try_snk_sink(prev_cc, cc),
                (true, false) => {
                    self.note_sink_attach_sample(PowerRole::Sink, prev_cc, cc);
                    self.set_phase(next(TrySnkStage::WaitingForVbus));
                    Step::Advanced(None)
                }
                (false, true)
                    if cc.looking4connection
                        || (cc.cc1 == CcPinState::Open && cc.cc2 == CcPinState::Open) =>
                {
                    self.poll_try_snk_vbus_wait(probed_pin, vbus_wait_deadline, now)
                }
                (false, _) => self.enter_try_wait_src(now),
            },
            (TrySnkStage::PollingVbusWait, Event::DebounceExpired { vbus_ready, .. }) if !rp => {
                if vbus_ready
                    && (cc.looking4connection
                        || (cc.cc1 == CcPinState::Open && cc.cc2 == CcPinState::Open))
                {
                    self.poll_try_snk_vbus_wait(probed_pin, vbus_wait_deadline, now)
                } else {
                    self.enter_try_wait_src(now)
                }
            }
            (
                TrySnkStage::Debouncing { .. }
                | TrySnkStage::PollingVbusWait
                | TrySnkStage::WaitingForVbus,
                Event::CcChanged(_),
            ) if !rp_changed => {
                if rp {
                    self.note_sink_attach_sample(PowerRole::Sink, prev_cc, cc);
                }
                Step::Absorbed
            }
            (TrySnkStage::WaitingForVbus, Event::VbusChanged { .. }) if rp && !rp_changed => {
                self.commit_try_snk_sink(prev_cc, cc)
            }
            // `SNK.Rp` changed: debounce the new sample for `tTryCCDebounce`.
            (
                TrySnkStage::Debouncing { .. }
                | TrySnkStage::PollingVbusWait
                | TrySnkStage::WaitingForVbus,
                Event::CcChanged(_),
            )
            | (
                TrySnkStage::Debouncing { .. } | TrySnkStage::PollingVbusWait,
                Event::DebounceExpired { .. },
            )
            | (TrySnkStage::WaitingForVbus, Event::VbusChanged { .. }) => {
                self.set_phase(next(TrySnkStage::Debouncing { rp }));
                self.sink_attach_base = None;
                if rp {
                    self.note_sink_attach_sample(PowerRole::Sink, cc, cc);
                }
                Step::Advanced(None)
            }
            // `ignores_event` already filters non-timer events in `WaitingDrpTry`, `VbusChanged`
            // outside `WaitingForVbus`, and `DebounceExpired` outside active timer stages.
            _ => {
                debug_assert!(false, "unhandled Try.SNK transition: {stage:?} {event:?}");
                self.cc_status = prev_cc;
                Step::Absorbed
            }
        }
    }

    /// `TryWait.SRC`: attaches as a Source once `SRC.Rd` has been on one pin for
    /// `try_wait_src_debounce` (`170ms` default, extending R2.5 §4.5.2.2.13.2's `tTryCCDebounce`
    /// to match `tCCDebounce` so toggling DRP peers are rejected) with VBUS at `vSafe0V` (waiting
    /// [`TryWaitSrcStage::WaitingForVbus`] if VBUS is still above `vSafe0V`), or returns to
    /// `Unattached.SNK` after `tDRPTry` through [`Self::try_wait_src_timed_out`]. While scanning,
    /// the runner ticks every `tTryCCDebounce` because `CC_STATUS` can take `tCcStatusDelay +
    /// tTCPCFilter + tCcTCPCSampleRate` to settle after updating `ROLE_CONTROL` (`Rd/Rd` to
    /// `Rp/Rp`, TCPCI Rev 2.0 Ver 1.3 §4.4.6.1 p.61) and controllers may not raise a fresh
    /// `ALERT.CCStatus` once the Sink's `Rd` appears after switching terminations; once
    /// [`TryWaitSrcStage::Parked`] past `tDRPTry`, only a CC change moves it.
    fn try_wait_src_transition(
        &mut self,
        stage: TryWaitSrcStage,
        deadline: zx::BootInstant,
        event: Event,
        prev_cc: CcStatus,
        now: zx::BootInstant,
    ) -> Step {
        let cc = self.cc_status;
        let rd = cc.rd_on_one_pin();
        let rd_changed =
            rd != prev_cc.rd_on_one_pin() || (rd && !prev_cc.shares_connected_cc_pin(cc));
        match (stage, event) {
            (TryWaitSrcStage::Parked, Event::CcChanged(_)) if rd => {
                self.set_phase(Phase::TryWaitSrc {
                    stage: TryWaitSrcStage::Debouncing { rd_seen: true },
                    deadline,
                });
                Step::Advanced(None)
            }
            // `tDRPTry` has already passed, so losing `SRC.Rd` ends the state at once.
            (TryWaitSrcStage::Parked, Event::CcChanged(_)) if !cc.has_rd() => {
                self.exit_try_wait_src_to_unattached(now)
            }
            (TryWaitSrcStage::Parked, Event::CcChanged(_)) => Step::Absorbed,
            (TryWaitSrcStage::WaitingForVbus, Event::VbusChanged { .. }) if rd && !rd_changed => {
                self.commit_attached(PowerRole::Source, cc)
            }
            (TryWaitSrcStage::WaitingForVbus, Event::CcChanged(_)) if rd && !rd_changed => {
                Step::Absorbed
            }
            // `SRC.Rd` moved or disappeared while waiting for `vSafe0V`: resume debouncing
            // (or exit immediately if `tDRPTry` has already passed).
            (TryWaitSrcStage::WaitingForVbus, Event::CcChanged(_) | Event::VbusChanged { .. }) => {
                self.set_phase(Phase::TryWaitSrc {
                    stage: TryWaitSrcStage::Debouncing { rd_seen: rd },
                    deadline,
                });
                Step::Advanced(None)
            }
            (TryWaitSrcStage::Debouncing { .. }, Event::CcChanged(_)) if !rd_changed => {
                Step::Absorbed
            }
            // A new or moved `SRC.Rd` must then stay for a full `try_wait_src_debounce` window.
            (TryWaitSrcStage::Debouncing { .. }, Event::CcChanged(_)) if rd => {
                self.set_phase(Phase::TryWaitSrc {
                    stage: TryWaitSrcStage::Debouncing { rd_seen: true },
                    deadline,
                });
                Step::Advanced(None)
            }
            // `SRC.Rd` went away: wait until `tDRPTry` or exit immediately if past `deadline`.
            (TryWaitSrcStage::Debouncing { .. }, Event::CcChanged(_)) => {
                self.set_phase(Phase::TryWaitSrc {
                    stage: TryWaitSrcStage::Debouncing { rd_seen: false },
                    deadline,
                });
                Step::Advanced(None)
            }
            (
                TryWaitSrcStage::Debouncing { rd_seen },
                Event::DebounceExpired { vbus_ready, .. },
            ) => {
                if rd && rd_seen && !rd_changed {
                    if vbus_ready {
                        return self.commit_attached(PowerRole::Source, cc);
                    }
                    self.set_phase(Phase::TryWaitSrc {
                        stage: TryWaitSrcStage::WaitingForVbus,
                        deadline,
                    });
                    return Step::Advanced(None);
                }
                self.set_phase(Phase::TryWaitSrc {
                    stage: TryWaitSrcStage::Debouncing { rd_seen: rd },
                    deadline,
                });
                Step::Advanced(None)
            }
            // `ignores_event` already filters `VbusChanged` outside `WaitingForVbus` and
            // `DebounceExpired` in `WaitingForVbus` / `Parked`.
            _ => {
                debug_assert!(false, "unhandled TryWait.SRC transition: {stage:?} {event:?}");
                self.cc_status = prev_cc;
                Step::Absorbed
            }
        }
    }

    /// Once the `tDRPTry` `deadline` is at or before `now`, leaves `TryWait.SRC` for
    /// `Unattached.SNK` if neither pin has `SRC.Rd`, or parks it without a tick on `SRC.Rd/SRC.Rd`,
    /// which has no other exit (R2.5 §4.5.2.2.13.2). Returns the [`Step`] replacing the pending
    /// state, or `None` to keep ticking: before the deadline, or while `SRC.Rd` on one pin
    /// qualifies an attach, whose `vSafe0V` wait the runner bounds by `discharge_timeout`.
    fn try_wait_src_timed_out(&mut self, now: zx::BootInstant) -> Option<Step> {
        let Phase::TryWaitSrc { stage: TryWaitSrcStage::Debouncing { .. }, deadline } = self.phase
        else {
            return None;
        };
        if now < deadline || self.cc_status.rd_on_one_pin() {
            return None;
        }
        if self.cc_status.has_rd() {
            self.set_phase(Phase::TryWaitSrc { stage: TryWaitSrcStage::Parked, deadline });
            return Some(Step::Advanced(None));
        }
        Some(self.exit_try_wait_src_to_unattached(now))
    }

    fn source_attached_transition(
        &mut self,
        committed_cc: CcStatus,
        vconn: bool,
        disconnecting: bool,
        event: Event,
    ) -> Step {
        match event {
            // Partner `Rd` still present on the monitored CC pin: cancel any pending
            // `tSRCDisconnect` debounce.
            Event::CcChanged(cc) | Event::DebounceExpired { cc, .. }
                if cc.keeps_attached_source(committed_cc) =>
            {
                if disconnecting {
                    self.telemetry.debounce_cancelled_count += 1;
                    self.set_phase(Phase::AttachedSrc {
                        cc_status: committed_cc,
                        vconn,
                        disconnecting: false,
                    });
                    Step::Advanced(None)
                } else {
                    Step::Absorbed
                }
            }
            // Keep the running `tSRCDisconnect` timer across non-matching CC bounces.
            Event::CcChanged(_) if disconnecting => Step::Absorbed,
            // Source partner `Rd` lost on the active CC pin: start `tSRCDisconnect` (R2.5
            // §4.5.2.2.9.2).
            Event::CcChanged(_) => {
                self.set_phase(Phase::AttachedSrc {
                    cc_status: committed_cc,
                    vconn,
                    disconnecting: true,
                });
                Step::Advanced(None)
            }
            // `tSRCDisconnect` elapsed without `Rd` returning: commit detach.
            Event::DebounceExpired { .. } if disconnecting => {
                self.telemetry.disconnect_count += 1;
                self.enter_unattached(PowerRole::Sink, Some(PowerRole::Source))
            }
            _ => Step::Absorbed,
        }
    }

    /// Transitions from `origin` into `AttachWait` or the appropriate `Open` exit path for `cc`.
    fn enter_attach_wait(
        &mut self,
        origin: WaitOrigin,
        cc: CcStatus,
        now: zx::BootInstant,
    ) -> Step {
        match self.classify(cc) {
            Some(ClassifiedPartner { role, attachable }) => {
                let stage = if attachable {
                    AttachWaitStage::DebouncingCc
                } else {
                    AttachWaitStage::Held(HoldReason::UnsupportedAccessory)
                };
                self.set_phase(Phase::AttachWait { role, stage });
                if role == PowerRole::Source && stage == AttachWaitStage::DebouncingCc {
                    if let TrySnkState::CooldownUntil(until) = self.try_snk_state {
                        self.try_snk_state = if now < until {
                            TrySnkState::SuppressCurrent { restore_cooldown: Some(until) }
                        } else {
                            TrySnkState::Ready
                        };
                    }
                }
                // A new `tCCDebounce` starts, so an `Rp` change seen before it is already settled.
                self.sink_attach_base = None;
                if matches!(origin, WaitOrigin::AttachWait(r) if r == role) {
                    Step::Advanced(None)
                } else {
                    Step::Advanced(Some(Effect::EnterAttachWait(role)))
                }
            }
            None => match origin {
                // `AttachWait.SNK -> Unattached.{SNK,SRC}` requires `tPDDebounce` (R2.5
                // §4.5.2.2.4.2).
                WaitOrigin::AttachWait(PowerRole::Sink) => {
                    self.set_phase(Phase::AttachWait {
                        role: PowerRole::Sink,
                        stage: AttachWaitStage::DebouncingSnkExit,
                    });
                    Step::Advanced(None)
                }
                // `AttachWait.SRC` exits immediately on `SRC.Open`, a DRP to `Unattached.SNK` (R2.5
                // §4.5.2.2.8.2).
                WaitOrigin::AttachWait(PowerRole::Source) => {
                    self.enter_unattached(PowerRole::Sink, None)
                }
                // Already in `Unattached`: preserve `Phase::Unattached(role)` (`Unattached.SRC` vs
                // `Unattached.SNK`, R2.5 §4.5.2.2.7.2) while re-arming connection detection when
                // `Looking4Connection == 0` reported `Open` or lone `SRC.Ra`.
                WaitOrigin::Unattached(role) => self.enter_unattached(role, None),
            },
        }
    }

    /// Commits an `Attached.{SNK,SRC}` state transition.
    ///
    /// A Sink commits both the CC pins (`orientation`) and `Rp` from the earliest lowest-`Rp`
    /// sample seen during `AttachWait.SNK`: a rise debounces the higher sample for
    /// `tRpValueChange` (R2.5 §4.5.2.3), an equal-`Rp` DTS pin-pair step keeps the initial
    /// orientation, and a drop commits the lower sample at once.
    fn commit_attached(&mut self, role: PowerRole, cc: CcStatus) -> Step {
        let sink_base = self.sink_attach_base.take();
        match role {
            PowerRole::Sink => {
                let Some(cc_rp) = cc.sink_rp_level() else {
                    debug_assert!(false, "attachable Sink CC must have an Rp level: {cc:?}");
                    return self.enter_unattached(PowerRole::Sink, None);
                };
                let (cc_status, rp, stage) = match sink_base {
                    Some(base) if base.rp < cc_rp => {
                        (base.cc_status, base.rp, SinkStage::DebouncingRpRise { candidate: cc })
                    }
                    Some(base) if base.rp == cc_rp => (base.cc_status, cc_rp, SinkStage::Steady),
                    _ => (cc, cc_rp, SinkStage::Steady),
                };
                self.set_phase(Phase::AttachedSnk { cc_status, rp, stage });
                Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink)))
            }
            PowerRole::Source => {
                let vconn = self.vconn_source && cc.has_rd_and_ra();
                debug_assert!(!vconn || cc.orientation().is_some());
                self.set_phase(Phase::AttachedSrc { cc_status: cc, vconn, disconnecting: false });
                Step::Advanced(Some(Effect::EnterAttached(PowerRole::Source)))
            }
        }
    }

    /// Returns the [`VbusAction`] that VBUS change notifications should run in the current phase.
    pub(crate) const fn vbus_action(&self) -> VbusAction {
        if self.is_disabled() {
            return VbusAction::NoTransition;
        }
        match self.phase {
            Phase::AttachWait { role, stage: AttachWaitStage::WaitingForVbus } => {
                VbusAction::QualifyAttach(role)
            }
            Phase::TrySnk { stage: TrySnkStage::WaitingForVbus, .. } => {
                VbusAction::QualifyAttach(PowerRole::Sink)
            }
            Phase::TryWaitSrc { stage: TryWaitSrcStage::WaitingForVbus, .. } => {
                VbusAction::QualifyAttach(PowerRole::Source)
            }
            Phase::AttachedSnk { .. } => VbusAction::CheckSinkDisconnect,
            _ => VbusAction::NoTransition,
        }
    }

    /// Returns `true` when `cc` is an attachable partner in `role` sharing the same connected CC
    /// pin(s) as `prev_cc`.
    fn matches_partner(&self, role: PowerRole, prev_cc: CcStatus, cc: CcStatus) -> bool {
        !cc.looking4connection
            && self.attachable_role(cc) == Some(role)
            && prev_cc.shares_connected_cc_pin(cc)
    }

    /// Returns the [`PowerRole`] `cc` may attach as on this port.
    /// A [`PortType::Sink`] port ignores partners it would have to source (`Rd`, `Ra/Ra`,
    /// `Rd/Rd`).
    pub(crate) fn attachable_role(&self, cc: CcStatus) -> Option<PowerRole> {
        cc.attachable_role(self.sink_debug_accessory_mode).filter(|role| self.allows_role(*role))
    }

    const fn allows_role(&self, role: PowerRole) -> bool {
        match self.port_type {
            PortType::Drp(_) => true,
            PortType::Sink => matches!(role, PowerRole::Sink),
        }
    }

    /// Classifies `cc` into an attachable or held [`ClassifiedPartner`], or `None` when open or
    /// toggling (`Looking4Connection`).
    fn classify(&self, cc: CcStatus) -> Option<ClassifiedPartner> {
        if cc.looking4connection {
            return None;
        }
        if let Some(role) = self.attachable_role(cc) {
            return Some(ClassifiedPartner { role, attachable: true });
        }
        // `SRC.Ra/SRC.Ra` enters `AttachWait.SRC` (R2.5 §4.5.2.2.7.2) but never attaches.
        let unattachable_role = if cc.is_ra_ra() {
            Some(PowerRole::Source)
        } else {
            match cc.accessory() {
                Some(Accessory::DebugAccessorySnk) => Some(PowerRole::Sink),
                Some(Accessory::UnorientedDebugAccessorySrc) => Some(PowerRole::Source),
                None => None,
            }
        };
        unattachable_role
            .filter(|role| self.allows_role(*role))
            .map(|role| ClassifiedPartner { role, attachable: false })
    }

    /// Advances the state machine on initial hardware sync (`sync_initial_state`): commits
    /// `Attached.SNK` directly from `Unattached` or a pending `AttachWait.SNK` when a
    /// VBUS-supplying Source partner is present (partner and VBUS were already settled prior to
    /// driver startup), debounces `tCCDebounce` when VBUS is absent, qualifies an existing
    /// `WaitingForVbus` stage once VBUS is ready, and still enters `Unattached` when DRP toggling
    /// (`Looking4Connection`) left the port unattached so `on_unattached` runs.
    pub(crate) fn transition_initial(
        &mut self,
        cc: CcStatus,
        vbus_ready: bool,
        allow_immediate_sink_attach: bool,
        now: zx::BootInstant,
    ) -> Step {
        if self.is_disabled() {
            return Step::Absorbed;
        }
        if allow_immediate_sink_attach
            && vbus_ready
            && matches!(self.phase, Phase::Unattached(_))
            && !cc.looking4connection
            && self.attachable_role(cc) == Some(PowerRole::Sink)
        {
            debug_assert!(self.sink_attach_base.is_none());
            self.cc_status = cc;
            return self.commit_attached(PowerRole::Sink, cc);
        }
        let mut step = self.transition(Event::CcChanged(cc), now);
        // Only cold-boot `Unattached` (handled above) or an already-pending `AttachWait.SNK`
        // bypasses `tCCDebounce`: switching from `AttachWait.SRC` must run `enter_attach_wait`
        // and `tCCDebounce` before attaching.
        if vbus_ready && matches!(step, Step::Absorbed | Step::Advanced(None)) {
            if matches!(
                self.phase,
                Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc }
            ) {
                step = self.transition(Event::DebounceExpired { cc, vbus_ready }, now);
            } else if matches!(
                self.phase,
                Phase::AttachWait { stage: AttachWaitStage::WaitingForVbus, .. }
            ) {
                step = self.transition(Event::VbusChanged { cc, vbus_ready }, now);
            }
        }
        if let Phase::Unattached(role) = self.phase
            && step == Step::Absorbed
        {
            self.cc_status = cc;
            step = self.enter_unattached(role, None);
        }
        step
    }

    /// Returns the VBUS predicate role to pre-sample during [`Self::transition_initial`].
    ///
    /// A fresh Sink partner always debounces `tCCDebounce` first (R2.5 §4.5.2.2.8.2), so `vSafe0V`
    /// is pre-sampled only when the port is already waiting in `AttachWait.SRC` (`WaitingForVbus`).
    pub(crate) fn initial_vbus_role(&self, cc: CcStatus) -> Option<PowerRole> {
        if self.is_attached_phase() {
            return None;
        }
        match self.attachable_role(cc) {
            Some(PowerRole::Source)
                if !matches!(
                    self.phase,
                    Phase::AttachWait {
                        role: PowerRole::Source,
                        stage: AttachWaitStage::WaitingForVbus,
                    }
                ) =>
            {
                None
            }
            role => role,
        }
    }

    /// Returns the [`PowerRole`] whose VBUS check must be sampled to qualify `cc` when the
    /// active debounce timer expires in `AttachWait`, `Try.SNK`, or `TryWait.SRC`, or `None` if
    /// `cc` does not match the current attach candidate.
    pub(crate) fn attach_debounce_vbus_role(&self, cc: CcStatus) -> Option<PowerRole> {
        match self.phase {
            Phase::AttachWait { role, stage: AttachWaitStage::DebouncingCc }
                if self.matches_partner(role, self.cc_status, cc) =>
            {
                Some(role)
            }
            Phase::TrySnk { stage: TrySnkStage::Debouncing { rp: true, .. }, .. }
                if cc.rp_on_one_pin() && self.cc_status.shares_connected_cc_pin(cc) =>
            {
                Some(PowerRole::Sink)
            }
            Phase::TryWaitSrc { stage: TryWaitSrcStage::Debouncing { rd_seen: true }, .. }
                if cc.rd_on_one_pin() && self.cc_status.shares_connected_cc_pin(cc) =>
            {
                Some(PowerRole::Source)
            }
            _ => None,
        }
    }

    /// Returns `true` while the port is waiting in an unheld `AttachWait.SRC` or `TryWait.SRC`
    /// whose `vSafe0V` wait is bounded by `discharge_timeout`.
    pub(crate) const fn needs_vsafe0v_bound(&self) -> bool {
        !self.is_disabled()
            && !self.is_partner_held()
            && matches!(
                self.phase,
                Phase::AttachWait { role: PowerRole::Source, .. }
                    | Phase::TryWaitSrc {
                        stage: TryWaitSrcStage::Debouncing { .. } | TryWaitSrcStage::WaitingForVbus,
                        ..
                    }
            )
    }

    /// Returns `true` if the current phase permits disarming an armed VBUS discharge once
    /// `vSafe0V` is debounced (`Unattached`, including while `Disabled`, `AttachWait.SRC`,
    /// `ErrorRecovery`, or `TryWait.SRC`, where residual VBUS from a prior session may still be
    /// decaying toward `vSafe0V`).
    pub(crate) const fn allows_vsafe0v_disarm(&self) -> bool {
        matches!(self.phase, Phase::Unattached(_))
            || (!self.is_disabled()
                && matches!(
                    self.phase,
                    Phase::AttachWait { role: PowerRole::Source, .. }
                        | Phase::ErrorRecovery
                        | Phase::TryWaitSrc { .. }
                ))
    }

    /// Returns `true` when the current phase must not keep VBUS discharge armed and is not
    /// debouncing a disconnect back to `Unattached`.
    pub(crate) const fn should_retry_failed_disarm(&self) -> bool {
        !self.is_disabled()
            && !self.allows_vsafe0v_disarm()
            && !matches!(self.uncommitted_debounce_direction(), Some(DebounceDirection::Disconnect))
    }

    /// Returns `true` if the current phase permits invoking [`crate::Typec::on_vsafe0v`]
    /// (`Unattached`, including while `Disabled`).
    pub(crate) const fn allows_on_vsafe0v(&self) -> bool {
        matches!(self.phase, Phase::Unattached(_))
    }
}

/// Prior phase passed to [`Machine::enter_attach_wait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitOrigin {
    Unattached(PowerRole),
    AttachWait(PowerRole),
}

/// Partner role and whether its terminations can reach `Attached.*` rather than staying `Held`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClassifiedPartner {
    role: PowerRole,
    attachable: bool,
}

/// Action [`crate::runner`] should perform on a VBUS change notification in the current [`Phase`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VbusAction {
    /// `AttachWait.{SNK,SRC}` has completed `tCCDebounce` and waits for VBUS qualification
    /// (`is_vbus_present` for Sink, `is_vbus_safe0v` for Source).
    QualifyAttach(PowerRole),
    /// `Attached.SNK` / `DebugAccessory.SNK` monitors for VBUS falling below `vSinkDisconnect`.
    CheckSinkDisconnect,
    /// Phase does not transition on VBUS changes (`runner` checks only deferred sink-path cleanup
    /// and residual `vSafe0V` discharge disarm).
    NoTransition,
}

/// State machine transition events. Each carries the latest `CC_STATUS` sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// `CC_STATUS` changed.
    CcChanged(CcStatus),
    /// The running debounce timer expired; `vbus_ready` is whether VBUS is qualified for the
    /// `AttachWait` role (`vVBUSPresent` for Sink, `vSafe0V` for Source).
    DebounceExpired { cc: CcStatus, vbus_ready: bool },
    /// VBUS crossed a threshold; `vbus_ready` is the role's VBUS predicate (`vVBUSPresent` for
    /// Sink, `vSafe0V` for Source), matched against [`Machine::vbus_action`].
    VbusChanged { cc: CcStatus, vbus_ready: bool },
}

impl Event {
    const fn cc(self) -> CcStatus {
        match self {
            Self::CcChanged(cc)
            | Self::DebounceExpired { cc, .. }
            | Self::VbusChanged { cc, .. } => cc,
        }
    }
}

/// Asynchronous debounce timer owned by [`crate::runner`] matching [`Machine::debounce_timer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DebounceTimer {
    /// `tCCDebounce` before `AttachWait.* -> Attached.*`.
    CcAttach,
    /// `tPDDebounce` before `AttachWait.SNK -> Unattached.{SNK,SRC}`.
    SnkExit,
    /// `tSRCDisconnect` before `Attached.SRC -> Unattached`.
    SrcDisconnect,
    /// `tRpValueChange` before reporting a new `Attached.SNK` `Rp` level.
    RpValueChange,
    /// `tBulkDischarge` while `AttachWait.SRC` holds a partner for `HoldReason::SupplyLost`.
    BulkDischarge,
    /// `tDRPTry` before `Try.SNK` begins monitoring CC.
    DrpTry,
    /// `tTryCCDebounce` in `Try.SNK` or scanning for `SRC.Rd` in `TryWait.SRC`, optionally
    /// clamped to `deadline`.
    TryCcDebounce { deadline: Option<zx::BootInstant> },
    /// `TryWait.SRC` CC debounce (`170ms` default) once `SRC.Rd` is seen on one pin.
    TryWaitSrcDebounce,
}

impl DebounceTimer {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::CcAttach => "cc_attach",
            Self::SnkExit => "snk_exit",
            Self::SrcDisconnect => "disconnect",
            Self::RpValueChange => "rp_value_change",
            Self::BulkDischarge => "bulk_discharge",
            Self::DrpTry => "drp_try",
            Self::TryCcDebounce { .. } => "try_cc_debounce",
            Self::TryWaitSrcDebounce => "try_wait_src_debounce",
        }
    }
}

/// Outcome of feeding an [`Event`] into [`Machine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub(crate) enum Step {
    /// Event was ignored or absorbed without resetting the running debounce timer (sub-stage
    /// bounds such as `SinkStage::DebouncingRpFall::floor` may tighten).
    Absorbed,
    /// Phase updated: run `Option<Effect>` on the runner, then sync the debounce timer to
    /// [`Machine::debounce_timer`].
    Advanced(Option<Effect>),
}

impl Step {
    /// Whether this step stayed in the current phase (or only updated Sink `Rp`) rather than
    /// running `enter_attach_wait`, `attach_partner`, or `EnterUnattached`.
    pub(crate) const fn is_settled_non_transition(self) -> bool {
        matches!(self, Self::Absorbed | Self::Advanced(None | Some(Effect::NotifySinkRp(_))))
    }
}

/// Runner entry or notification hook emitted by [`Step::Advanced`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Effect {
    /// Entered `Unattached` (`detached_from` carries the ended `Attached.*` role on detach;
    /// `resample_cc` when the triggering sample still carried a partner termination).
    EnterUnattached { detached_from: Option<PowerRole>, resample_cc: bool },
    /// Entered `AttachWait.{SNK,SRC}` for `role` from `Unattached` or the opposite `AttachWait`
    /// role.
    EnterAttachWait(PowerRole),
    /// Committed `Attached.{SNK,SRC}` for `role`.
    EnterAttached(PowerRole),
    /// Confirmed a new `Rp` current advertisement while attached as a Sink.
    NotifySinkRp(RpValue),
    /// Entered `Try.SNK`: stop discharge and present `Rd/Rd`.
    EnterTrySnk,
    /// Switched once to single-pin `Rd` during `Try.SNK` live-VBUS polling.
    ProbeTrySnkSinglePinRd(RoleControl),
    /// Entered `TryWait.SRC`: present `Rp/Rp` and start discharging residual VBUS.
    EnterTryWaitSrc,
}

/// Inspect-only telemetry: transitions update it but never branch on it.
#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug))]
pub(crate) struct Telemetry {
    /// Time of the last [`TypecState`] change.
    pub(crate) last_updated_time: zx::BootInstant,
    /// Committed `Attached.*` transitions.
    pub(crate) attach_count: u64,
    /// Committed Source attaches (`Attached.SRC`).
    pub(crate) source_attach_count: u64,
    /// Confirmed detaches from `Attached.*`.
    pub(crate) disconnect_count: u64,
    /// Debounce timers cancelled or superseded before committing.
    pub(crate) debounce_cancelled_count: u64,
    /// Debounced Sink `Rp` level changes reported through `on_sink_rp_changed`.
    pub(crate) rp_change_count: u64,
    /// Sink attaches whose sink path or `on_partner_attached` failed, holding the partner.
    pub(crate) sink_attach_failure_count: u64,
    /// DRP Sink attaches whose `ROLE_CONTROL` commit (`DRP = 0`) failed after retry.
    pub(crate) sink_role_commit_failure_count: u64,
    /// Source attaches whose `ROLE_CONTROL` commit, discharge disarm, sink path close, VBUS source
    /// enable, or `on_partner_attached` failed, holding the partner.
    pub(crate) source_attach_failure_count: u64,
    /// VBUS faults reported in `Attached.SRC`, `TryWait.SRC` with `SRC.Rd` on one pin,
    /// `AttachWait.SRC` (unless held for `unsupported_accessory`, `vbus_fault`,
    /// `disable_failed`, or `discharge_timeout`), or while VBUS sourcing was on.
    pub(crate) vbus_fault_count: u64,
    /// VCONN overcurrent faults handled while VCONN sourcing was active or stuck.
    pub(crate) vconn_fault_count: u64,
    /// Source sessions ended because the supply VBUS is sourced from went away.
    pub(crate) source_supply_lost_count: u64,
    /// Times VBUS or VCONN sourcing could not be cut, so the port disabled itself.
    pub(crate) source_stuck_count: u64,
    /// Failed `ROLE_CONTROL` `FORCE_OPEN` writes while disabling, entering `ErrorRecovery`, or
    /// recovering from reset.
    pub(crate) disable_failure_count: u64,
    /// Failed `set_enabled(true)` (stopping VBUS source or restoring `ROLE_CONTROL`), active
    /// `ROLE_CONTROL` / `Look4Connection` writes (including `Try.SNK` and `TryWait.SRC`),
    /// `ErrorRecovery` exit or qualify-error recovery rewrites, reset-recovery rewrites, or
    /// debounce-timer detection retries.
    pub(crate) enable_failure_count: u64,
    /// Controller register resets recovered through `recover_from_reset` (incremented once
    /// `FORCE_OPEN` lands when `reset_error_recovery` is enabled, or once `Unattached` detection
    /// completes otherwise).
    pub(crate) reset_recovery_count: u64,
    /// Times `vSafe0V` did not arrive within the discharge timeout.
    pub(crate) discharge_timeout_count: u64,
    /// Entries into `Try.SNK`.
    pub(crate) try_snk_count: u64,
    /// `Try.SNK` entries that ended in `Attached.SNK`.
    pub(crate) try_snk_sink_count: u64,
}

impl Telemetry {
    const fn new() -> Self {
        Self {
            last_updated_time: zx::BootInstant::ZERO,
            attach_count: 0,
            source_attach_count: 0,
            disconnect_count: 0,
            debounce_cancelled_count: 0,
            rp_change_count: 0,
            sink_attach_failure_count: 0,
            sink_role_commit_failure_count: 0,
            source_attach_failure_count: 0,
            vbus_fault_count: 0,
            vconn_fault_count: 0,
            source_supply_lost_count: 0,
            source_stuck_count: 0,
            disable_failure_count: 0,
            enable_failure_count: 0,
            reset_recovery_count: 0,
            discharge_timeout_count: 0,
            try_snk_count: 0,
            try_snk_sink_count: 0,
        }
    }
}

// Mounted inside `state` so transition-table tests can inspect private `Phase` directly.
#[cfg(test)]
#[path = "tests/state.rs"]
mod tests;
