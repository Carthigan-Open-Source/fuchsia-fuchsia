// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Type-C port state container ([`TypecPort`]), attach metadata ([`AttachInfo`]), status
//! snapshot ([`TypecStatus`]), public state enums ([`TypecState`], [`PortType`],
//! [`DebounceDirection`]), and timing configuration ([`TypecConfig`]).

use crate::cc::{Accessory, CcStatus, PowerRole, RoleControl, RpValue};
use crate::runner::PortState;
use crate::state::{DisabledReasonLabel, Telemetry};
use fidl_next_fuchsia_hardware_usb_connector as fconnector;
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use std::fmt;

#[cfg(test)]
use futures::lock::Mutex as AsyncMutex;
#[cfg(test)]
use std::sync::{Arc, OnceLock};

/// Default `tCCDebounce` (170ms within the 100ms - 200ms window; R2.5 Table 4-34).
pub(crate) const DEFAULT_T_CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(170);

/// Default `tPDDebounce` (20ms within the 10ms - 20ms window; R2.5 Table 4-34).
pub(crate) const DEFAULT_T_PD_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(20);

/// Default `tSRCDisconnect` (0ms of the 0ms - 20ms window, so a Source removes VBUS immediately on
/// `SRC.Open`; R2.5 Table 4-34).
pub(crate) const DEFAULT_T_SRC_DISCONNECT: zx::BootDuration = zx::BootDuration::ZERO;

/// Minimum `tSRCDisconnect` debounce when `Attached.SRC` observes `Looking4Connection == 1`
/// (e.g. after a late `Apply_Rp` `ROLE_CONTROL` commit): covers TCPCI Rev 2.0 Ver 1.3
/// `tCcStatusDelay` (200 us, Table 4-49) + `tTCPCFilter` (500 us, Table 4-21) while staying within
/// USB Type-C R2.5 Table 4-34's `0..20 ms` `tSRCDisconnect` window.
pub(crate) const APPLY_RC_SETTLE_FLOOR: zx::BootDuration = zx::BootDuration::from_millis(5);

/// Default settle delay after changing a static (`DRP = 0`) `ROLE_CONTROL` before reading
/// `CC_STATUS` (`tCcStatusDelay` + `tTCPCFilter` = 700us, rounded up to 1ms).
pub(crate) const DEFAULT_ROLE_CONTROL_SETTLE: zx::BootDuration = zx::BootDuration::from_millis(1);

/// Default `tRpValueChange` (15ms within the 10ms - 20ms window; R2.5 Table 4-34).
pub(crate) const DEFAULT_T_RP_VALUE_CHANGE: zx::BootDuration = zx::BootDuration::from_millis(15);

/// Minimum `tErrorRecovery` in USB Type-C R2.5 Table 4-34 (`25ms`).
const T_ERROR_RECOVERY_MIN: zx::BootDuration = zx::BootDuration::from_millis(25);

/// Minimum `tErrorRecovery` after a Source was sourcing VCONN in the previous state (`240ms`,
/// USB Type-C R2.5 Table 4-34).
pub(crate) const T_ERROR_RECOVERY_VCONN_MIN: zx::BootDuration = zx::BootDuration::from_millis(240);

/// Default `tErrorRecovery` (`100ms`; `25ms` minimum in R2.5 Table 4-34): how long CC stays open
/// in `ErrorRecovery` or after [`crate::TypecExt::set_enabled`]`(false)` so slower partners
/// reliably observe a detach.
pub(crate) const DEFAULT_T_ERROR_RECOVERY: zx::BootDuration = zx::BootDuration::from_millis(100);

/// Default bound on a VBUS discharge that never reaches `vSafe0V`: 650ms, matching `tVBUSOFF` and
/// the `tVsafe0V` maximum `AttachWait.SRC` has to load VBUS down to `vSafe0V` (R2.5 Table 4-32,
/// §4.5.2.2.8.1).
pub(crate) const DEFAULT_DISCHARGE_TIMEOUT: zx::BootDuration = zx::BootDuration::from_millis(650);

/// Default `tBulkDischarge` (275ms; R2.5 Table 4-32, §4.5.2.2.8.2): how long `AttachWait.SRC`
/// waits in `Held(SupplyLost)` for Source VBUS bulk capacitance to decay before exiting via
/// `ErrorRecovery`.
pub(crate) const DEFAULT_T_BULK_DISCHARGE: zx::BootDuration = zx::BootDuration::from_millis(275);

/// Default post-`vSafe0V` debounce duration (`0ms`; configurable via
/// [`TypecConfig::with_vsafe0v_debounce`]).
pub(crate) const DEFAULT_VSAFE0V_DEBOUNCE: zx::BootDuration = zx::BootDuration::ZERO;

/// Default `tDRPTry` (100ms within the 75ms - 150ms window; R2.5 Table 4-33): how long `Try.SNK`
/// waits before monitoring CC, and the longest `TryWait.SRC` waits for `SRC.Rd`.
///
/// Table 4-33 describes `tDRPTry` as the `Try.SRC` wait and `tDRPTryWait` as the `Try.SNK` one,
/// but the `Try.SNK` and `TryWait.SRC` exit rules (R2.5 §4.5.2.2.12.2, §4.5.2.2.13.2) use
/// `tDRPTry`; `tDRPTryWait` applies only to a Sink with Accessory Support leaving `Try.SNK` for
/// `Unsupported.Accessory`.
pub(crate) const DEFAULT_T_DRP_TRY: zx::BootDuration = zx::BootDuration::from_millis(100);

/// Default `tTryCCDebounce` (15ms within the 10ms - 20ms window; R2.5 Table 4-34).
pub(crate) const DEFAULT_T_TRY_CC_DEBOUNCE: zx::BootDuration = zx::BootDuration::from_millis(15);

/// Default `TryWait.SRC` CC debounce (170ms, extending R2.5 §4.5.2.2.13.2's `tTryCCDebounce` to
/// match `tCCDebounce` so autonomously toggling DRP peers are rejected).
pub(crate) const DEFAULT_TRY_WAIT_SRC_DEBOUNCE: zx::BootDuration = DEFAULT_T_CC_DEBOUNCE;

/// Default window (500ms, ~5x max `tDRP` in R2.5 Table 4-33) after `TryWait.SRC` exits to
/// `Unattached.SNK` during which a re-entering `AttachWait.SRC` skips repeating `Try.SNK`.
pub(crate) const DEFAULT_TRY_SNK_COOLDOWN: zx::BootDuration = zx::BootDuration::from_millis(500);

/// Connection state of a Type-C port, named as in USB Type-C R2.5 §4.5.2.2.
///
/// New spec states may be added, so drivers should use the query methods
/// ([`Self::power_role`], [`Self::is_attached`], [`Self::is_unattached`],
/// [`Self::is_sourcing_vbus`]) rather than match on variants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TypecState {
    /// `Unattached.SNK`: presenting `Rd` (static, or seeding a DRP's `Looking4Connection` toggle
    /// when not entered from `AttachWait.SNK`). It stays reported while the TCPC toggles
    /// autonomously until a partner is found or the port leaves `Unattached`.
    #[default]
    UnattachedSnk,
    /// `Unattached.SRC`: a DRP that left `AttachWait.SNK` and seeds its `Looking4Connection`
    /// toggle with `Rp`. It stays reported while the TCPC toggles autonomously, until a partner
    /// is found or the port re-enters `Unattached`.
    UnattachedSrc,
    /// `AttachWait.SNK`: debouncing a Source's `Rp` (`tCCDebounce`) and waiting for VBUS. Also
    /// holds an `Rp/Rp` Debug Accessory when Sink Debug Accessory Mode is disabled. A Source whose
    /// attach failed is held the same way.
    AttachWaitSnk,
    /// `Attached.SNK`: attached to a Source as a power Sink.
    AttachedSnk,
    /// `DebugAccessory.SNK`: attached to a DTS Source (`Rp/Rp`) with Sink Debug Accessory Mode
    /// enabled; [`crate::TypecExt::accessory`] / [`AttachInfo::accessory`] return
    /// [`Some(crate::Accessory::DebugAccessorySnk)`].
    DebugAccessorySnk,
    /// `AttachWait.SRC`: debouncing a Sink's `Rd` (`tCCDebounce`) and waiting for `vSafe0V`. Also
    /// holds an unsupported `Rd/Rd` or `Ra/Ra` partner until its terminations change. A partner
    /// whose attach failed is held the same way. So is a Sink partner after a VBUS fault, a lost
    /// supply while this port sourced it, or repeated `vSafe0V` discharge timeouts.
    AttachWaitSrc,
    /// `Attached.SRC`: attached to a Sink (R2.5 §4.5.2.2.9).
    /// The only state in which [`crate::TypecPort`] enables VBUS sourcing.
    AttachedSrc,
    /// `ErrorRecovery`: CC open for `tErrorRecovery` so the partner detaches before entering
    /// `Unattached`.
    ErrorRecovery,
    /// `Try.SNK` (R2.5 §4.5.2.2.12): a Sink-preferring DRP ([`PortType::Drp`]`(`[`TryRole::Sink`]`)`)
    /// presents `Rd` on both pins instead of entering `Attached.SRC`, to see whether the partner
    /// can source VBUS.
    TrySnk,
    /// `TryWait.SRC` (R2.5 §4.5.2.2.13): the partner did not become a Source in `Try.SNK`; the port
    /// presents `Rp` again and attaches as a Source if the partner's `Rd` returns within `tDRPTry`.
    TryWaitSrc,
    /// `Disabled`: CC terminations removed (`ROLE_CONTROL = FORCE_OPEN`).
    /// [`crate::TypecExt::set_enabled`]`(true)` re-enables the port.
    Disabled,
}

impl TypecState {
    /// Returns the spec name of the state (used in Inspect and logs).
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::UnattachedSnk => "Unattached.SNK",
            Self::UnattachedSrc => "Unattached.SRC",
            Self::AttachWaitSnk => "AttachWait.SNK",
            Self::AttachedSnk => "Attached.SNK",
            Self::DebugAccessorySnk => "DebugAccessory.SNK",
            Self::AttachWaitSrc => "AttachWait.SRC",
            Self::AttachedSrc => "Attached.SRC",
            Self::ErrorRecovery => "ErrorRecovery",
            Self::TrySnk => "Try.SNK",
            Self::TryWaitSrc => "TryWait.SRC",
            Self::Disabled => "Disabled",
        }
    }

    /// Returns `true` in an `Unattached` state.
    pub const fn is_unattached(self) -> bool {
        match self {
            Self::UnattachedSnk | Self::UnattachedSrc => true,
            Self::AttachWaitSnk
            | Self::AttachedSnk
            | Self::DebugAccessorySnk
            | Self::AttachWaitSrc
            | Self::AttachedSrc
            | Self::ErrorRecovery
            | Self::TrySnk
            | Self::TryWaitSrc
            | Self::Disabled => false,
        }
    }

    /// Returns `true` once a partner is attached (`Attached.SNK`, `DebugAccessory.SNK`, or
    /// `Attached.SRC`).
    pub const fn is_attached(self) -> bool {
        self.power_role().is_some()
    }

    /// Returns `true` if the port is in a state that sources VBUS (`Attached.SRC`).
    pub const fn is_sourcing_vbus(self) -> bool {
        match self {
            Self::AttachedSrc => true,
            Self::UnattachedSnk
            | Self::UnattachedSrc
            | Self::AttachWaitSnk
            | Self::AttachedSnk
            | Self::DebugAccessorySnk
            | Self::AttachWaitSrc
            | Self::ErrorRecovery
            | Self::TrySnk
            | Self::TryWaitSrc
            | Self::Disabled => false,
        }
    }

    /// Returns the attached [`PowerRole`], or `None` while unattached, disabled, recovering, or
    /// debouncing.
    pub const fn power_role(self) -> Option<PowerRole> {
        match self {
            Self::AttachedSnk | Self::DebugAccessorySnk => Some(PowerRole::Sink),
            Self::AttachedSrc => Some(PowerRole::Source),
            Self::UnattachedSnk
            | Self::UnattachedSrc
            | Self::AttachWaitSnk
            | Self::AttachWaitSrc
            | Self::ErrorRecovery
            | Self::TrySnk
            | Self::TryWaitSrc
            | Self::Disabled => None,
        }
    }
}

/// Preferred power role for a [`PortType::Drp`] port (USB Type-C R2.5 §4.5.1.4.1).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TryRole {
    /// Plain DRP with no role preference (DRP-to-DRP role resolves randomly).
    None,
    /// Sink-preferring DRP using `Try.SNK` / `TryWait.SRC` (R2.5 §4.5.2.2.12-13).
    Sink,
}

impl TryRole {
    /// Inspect label.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Sink => "sink",
        }
    }
}

/// Type-C port type (USB Type-C R2.5, Section 4.5.1.4), selecting the `ROLE_CONTROL` that
/// [`TypecPort`] presents while unattached.
///
/// Source-only `PortType::Source` (`Unattached.SRC` / static `Rp/Rp`) and configurable Source
/// `Rp` are deferred until a consumer needs them (tracked in <https://fxbug.dev/575661321>).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PortType {
    /// Sink-only port presenting static `Rd` on both CC pins ([`RoleControl::STATIC_RD`]).
    #[default]
    Sink,
    /// Dual-Role Power port toggling between `Rp` and `Rd` ([`RoleControl::DRP_RD`]) and sourcing
    /// VBUS through [`crate::PortController::write_vbus_source`] once attached as a Source, with
    /// explicit [`TryRole`] preference (USB Type-C R2.5 §4.5.1.4.1).
    Drp(TryRole),
}

impl PortType {
    /// Returns the `ROLE_CONTROL` presented in `Unattached.SNK`.
    pub(crate) const fn role_control(self) -> RoleControl {
        match self {
            Self::Sink => RoleControl::STATIC_RD,
            Self::Drp(_) => RoleControl::DRP_RD,
        }
    }

    /// Returns `true` when this port is configured as a [`PortType::Drp`].
    pub(crate) const fn is_drp(self) -> bool {
        matches!(self, Self::Drp(_))
    }

    /// Returns `true` when `Try.SNK` is enabled on this port.
    pub(crate) const fn try_snk_enabled(self) -> bool {
        matches!(self, Self::Drp(TryRole::Sink))
    }

    /// Inspect label.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Sink => "sink",
            Self::Drp(_) => "drp",
        }
    }
}

/// Direction of an active Type-C debounce operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DebounceDirection {
    /// Debouncing a Sink or Source attachment (`tCCDebounce`), `Try.SNK` (`tDRPTry` /
    /// `tTryCCDebounce`), or `TryWait.SRC` (`tTryCCDebounce` / `try_wait_src_debounce`).
    Attach,
    /// Debouncing an `AttachWait.SNK` exit (`tPDDebounce`), a Source CC disconnect
    /// (`tSRCDisconnect`), or an in-flight detach callback.
    Disconnect,
}

impl DebounceDirection {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Attach => "attach",
            Self::Disconnect => "disconnect",
        }
    }
}

/// Maximum left-shift exponent when computing exponential recovery backoff delays.
const MAX_RECOVERY_BACKOFF_SHIFT: u32 = 16;

/// Bounded exponential-backoff retry policy for automatic [`TypecPort`] recovery
/// ([`TypecConfig::with_detection_retry`]).
///
/// Retries run without holding a wake lease across backoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecoveryConfig {
    /// Initial backoff delay before the first recovery attempt.
    pub initial_delay: zx::BootDuration,
    /// Upper bound on exponential backoff between attempts.
    pub max_delay: zx::BootDuration,
    /// Maximum automatic recovery attempts (`0` disables automatic recovery).
    pub max_attempts: u8,
}

impl RecoveryConfig {
    /// Disabled automatic recovery.
    pub const DISABLED: Self = Self {
        initial_delay: zx::BootDuration::ZERO,
        max_delay: zx::BootDuration::ZERO,
        max_attempts: 0,
    };

    /// Creates a bounded exponential-backoff recovery policy.
    pub const fn new(
        initial_delay: zx::BootDuration,
        max_delay: zx::BootDuration,
        max_attempts: u8,
    ) -> Self {
        Self { initial_delay, max_delay, max_attempts }
    }

    pub(crate) const fn is_enabled(self) -> bool {
        self.max_attempts > 0
    }

    /// Computes the clamped exponential backoff delay for 1-indexed `attempt`.
    pub(crate) fn delay_for_attempt(self, attempt: u8) -> Option<zx::BootDuration> {
        if !self.is_enabled() || attempt == 0 || attempt > self.max_attempts {
            return None;
        }
        let initial = self.initial_delay.max(zx::BootDuration::ZERO);
        let max_delay = self.max_delay.max(initial);
        let shift = u32::from(attempt.saturating_sub(1)).min(MAX_RECOVERY_BACKOFF_SHIFT);
        let scaled = initial.into_nanos().saturating_mul(1i64 << shift);
        Some(zx::BootDuration::from_nanos(scaled).min(max_delay))
    }
}

/// Default bounded detection retry policy (3 attempts: 250ms, 500ms, 1s).
pub(crate) const DEFAULT_DETECTION_RETRY: RecoveryConfig =
    RecoveryConfig::new(zx::BootDuration::from_millis(250), zx::BootDuration::from_seconds(1), 3);

/// Timing and recovery policy of a [`TypecPort`], named after USB Type-C R2.5 Table 4-32/4-34.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PortConfig {
    /// `tCCDebounce`, before `AttachWait.* -> Attached.*`.
    pub(crate) cc_debounce: zx::BootDuration,
    /// `tPDDebounce`, before `AttachWait.SNK` exits on `SNK.Open`.
    pub(crate) pd_debounce: zx::BootDuration,
    /// `tSRCDisconnect`, before `Attached.SRC` exits on `SRC.Open`.
    pub(crate) src_disconnect: zx::BootDuration,
    /// `tRpValueChange`, before reporting a new `Attached.SNK` `Rp` level.
    pub(crate) rp_value_change: zx::BootDuration,
    /// Post-`vSafe0V` debounce applied by [`crate::TypecExt::handle_vbus_change`] before
    /// re-verifying [`crate::PortController::is_vbus_safe0v`] and disarming VBUS discharge.
    pub(crate) vsafe0v_debounce: zx::BootDuration,
    /// `tErrorRecovery`, the time CC stays open in `ErrorRecovery` or after a disable.
    pub(crate) error_recovery: zx::BootDuration,
    /// Settle delay before re-sampling `CC_STATUS` after changing a static (`DRP = 0`)
    /// `ROLE_CONTROL`.
    pub(crate) role_control_settle: zx::BootDuration,
    /// Bound on a VBUS discharge that never reaches `vSafe0V` (`INFINITE` disables it).
    pub(crate) discharge_timeout: zx::BootDuration,
    /// Bound `tBulkDischarge` on `AttachWait.SRC` (`Held(SupplyLost)`) before entering
    /// `ErrorRecovery` (`INFINITE` disables it).
    pub(crate) bulk_discharge_timeout: zx::BootDuration,
    /// `tTryCCDebounce`, how long CC must be stable in `Try.SNK` and how often `TryWait.SRC` scans
    /// for `SRC.Rd`.
    pub(crate) try_cc_debounce: zx::BootDuration,
    /// `TryWait.SRC` CC debounce once `SRC.Rd` is seen on one pin (`170ms` default).
    pub(crate) try_wait_src_debounce: zx::BootDuration,
    /// Bounded retry policy for failed `Unattached` `ROLE_CONTROL` or `Look4Connection` writes.
    pub(crate) detection_retry: RecoveryConfig,
    /// Whether an enabled port pulses `ErrorRecovery` after a controller register reset before
    /// returning to `Unattached`.
    pub(crate) reset_error_recovery: bool,
}

impl PortConfig {
    pub(crate) const fn new() -> Self {
        Self {
            cc_debounce: DEFAULT_T_CC_DEBOUNCE,
            pd_debounce: DEFAULT_T_PD_DEBOUNCE,
            src_disconnect: DEFAULT_T_SRC_DISCONNECT,
            rp_value_change: DEFAULT_T_RP_VALUE_CHANGE,
            vsafe0v_debounce: DEFAULT_VSAFE0V_DEBOUNCE,
            error_recovery: DEFAULT_T_ERROR_RECOVERY,
            role_control_settle: DEFAULT_ROLE_CONTROL_SETTLE,
            discharge_timeout: DEFAULT_DISCHARGE_TIMEOUT,
            bulk_discharge_timeout: DEFAULT_T_BULK_DISCHARGE,
            try_cc_debounce: DEFAULT_T_TRY_CC_DEBOUNCE,
            try_wait_src_debounce: DEFAULT_TRY_WAIT_SRC_DEBOUNCE,
            detection_retry: DEFAULT_DETECTION_RETRY,
            reset_error_recovery: false,
        }
    }
}

/// Configuration for a [`TypecPort`], combining USB Type-C R2.5 Table 4-32/4-33/4-34 timing,
/// recovery backoff, initial [`PortType`], and feature flags.
#[must_use = "TypecConfig builders return a modified copy; pass it to TypecPort::new"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypecConfig {
    pub(crate) timing: PortConfig,
    /// Initial [`PortType`] (`Sink` by default).
    pub(crate) port_type: PortType,
    /// `tDRPTry`, how long `Try.SNK` waits before checking CC and the longest `TryWait.SRC` waits
    /// for `SRC.Rd`.
    pub(crate) drp_try: zx::BootDuration,
    /// Cooldown window after `TryWait.SRC` exits to `Unattached.SNK` before `Try.SNK` repeats.
    pub(crate) try_snk_cooldown: zx::BootDuration,
    /// Whether `Rp/Rp` Debug Accessory connects as `DebugAccessory.SNK`.
    pub(crate) sink_debug_accessory_mode: bool,
    /// Whether `Attached.SRC` sources VCONN when `SRC.Ra` is present.
    pub(crate) vconn_source: bool,
}

impl TypecConfig {
    /// Creates a new [`PortType::Sink`] [`TypecConfig`] with USB Type-C timing (`tCCDebounce`
    /// 170ms, `tPDDebounce` 20ms, `tSRCDisconnect` 0ms, `tRpValueChange` 15ms, `tErrorRecovery`
    /// 100ms, `tDRPTry` 100ms, `tTryCCDebounce` 15ms, `TryWait.SRC` debounce 170ms), a 1ms
    /// `ROLE_CONTROL` settle delay, a 650ms discharge bound, a 275ms bulk-discharge bound, bounded
    /// detection retries (3 attempts: 250ms, 500ms, 1s), no `vSafe0V` debounce, a 500ms `Try.SNK`
    /// cooldown, and `DebugAccessory.SNK`, VCONN sourcing, and reset `ErrorRecovery` disabled.
    pub const fn new() -> Self {
        Self {
            timing: PortConfig::new(),
            port_type: PortType::Sink,
            drp_try: DEFAULT_T_DRP_TRY,
            try_snk_cooldown: DEFAULT_TRY_SNK_COOLDOWN,
            sink_debug_accessory_mode: false,
            vconn_source: false,
        }
    }

    /// Configures `tCCDebounce` (100ms - 200ms; defaults to 170ms).
    ///
    /// Out-of-range durations (such as `0ms`) are permitted for deterministic unit testing.
    pub const fn with_cc_debounce(mut self, t_cc_debounce: zx::BootDuration) -> Self {
        self.timing.cc_debounce = t_cc_debounce;
        self
    }

    /// Configures `tPDDebounce` (10ms - 20ms; defaults to 20ms), used when `AttachWait.SNK` exits
    /// on `SNK.Open` (R2.5 §4.5.2.2.4.2).
    ///
    /// Out-of-range durations (such as `0ms`) are permitted for deterministic unit testing.
    pub const fn with_pd_debounce(mut self, t_pd_debounce: zx::BootDuration) -> Self {
        self.timing.pd_debounce = t_pd_debounce;
        self
    }

    /// Configures `tSRCDisconnect` (0ms - 20ms; defaults to 0ms), used when detaching from
    /// `Attached.SRC` (R2.5 §4.5.2.2.9.2).
    ///
    /// Out-of-range durations (such as `> 20ms`) are permitted for deterministic unit testing.
    pub const fn with_src_disconnect(mut self, t_src_disconnect: zx::BootDuration) -> Self {
        self.timing.src_disconnect = t_src_disconnect;
        self
    }

    /// Configures `tRpValueChange` (10ms - 20ms; defaults to 15ms), used before reporting a Sink
    /// `Rp` change via [`crate::Typec::on_sink_rp_changed`] (R2.5 §4.5.2.3).
    ///
    /// Out-of-range durations (such as `0ms`) are permitted for deterministic unit testing.
    pub const fn with_rp_value_change(mut self, t_rp_value_change: zx::BootDuration) -> Self {
        self.timing.rp_value_change = t_rp_value_change;
        self
    }

    /// Configures a post-`vSafe0V` debounce duration (defaults to `0ms`) applied by
    /// [`crate::TypecExt::handle_vbus_change`] before re-verifying
    /// [`crate::PortController::is_vbus_safe0v`], disarming VBUS discharge, and (in `Unattached`)
    /// invoking [`crate::Typec::on_vsafe0v`].
    ///
    /// This is a noise filter for the `vSafe0V` comparator, not a Type-C timing parameter.
    pub const fn with_vsafe0v_debounce(mut self, vsafe0v_debounce: zx::BootDuration) -> Self {
        self.timing.vsafe0v_debounce = vsafe0v_debounce;
        self
    }

    /// Configures `tErrorRecovery`: how long CC stays open in `ErrorRecovery` or after
    /// [`crate::TypecExt::set_enabled`]`(false)` so the partner observes a detach.
    ///
    /// Defaults to `100ms` (`25ms` minimum in USB Type-C R2.5 Table 4-34, raised to `240ms` since
    /// VCONN was last sourced or failed to start until the next `Unattached` or `ErrorRecovery`
    /// settle unless `error_recovery` is `0ms`); [`TypecPort::new`] logs a warning below `25ms`.
    /// Shorter durations (such as `0ms`) are accepted without clamping for deterministic unit
    /// tests.
    pub const fn with_error_recovery(mut self, error_recovery: zx::BootDuration) -> Self {
        self.timing.error_recovery = error_recovery;
        self
    }

    /// Configures how long `Unattached` waits before re-sampling `CC_STATUS` after changing a
    /// static (`DRP = 0`) `ROLE_CONTROL` (defaults to 1ms to cover hardware switch + filter
    /// settling).
    ///
    /// `zx::BootDuration::ZERO` disables the delay for deterministic unit testing.
    pub const fn with_role_control_settle(mut self, role_control_settle: zx::BootDuration) -> Self {
        self.timing.role_control_settle = role_control_settle;
        self
    }

    /// Configures how long VBUS discharge may run without reaching `vSafe0V` (defaults to 650ms,
    /// matching `tVBUSOFF` and `tVsafe0V` in R2.5 Table 4-32 as a safety bound). On expiry
    /// [`TypecPort`] stops discharge; in `AttachWait.SRC` (R2.5 §4.5.2.2.8.2) or as a library
    /// extension in `TryWait.SRC` (§4.5.2.2.13.2 defines no discharge timeout) it exits through
    /// `ErrorRecovery` once and holds an attachable Sink partner in `AttachWait.SRC` until unplug
    /// on a second consecutive timeout (or resets via `ErrorRecovery` if no Sink partner remains on
    /// CC).
    ///
    /// `zx::BootDuration::INFINITE` disables the bound, which unit tests use to keep discharge
    /// armed without a real-time timer.
    pub const fn with_discharge_timeout(mut self, discharge_timeout: zx::BootDuration) -> Self {
        self.timing.discharge_timeout = discharge_timeout;
        self
    }

    /// Configures `tBulkDischarge` (defaults to 275ms; R2.5 Table 4-32, §4.5.2.2.8.2): how long
    /// `AttachWait.SRC` (`Held(SupplyLost)`) waits for bulk VBUS capacitance decay before exiting
    /// via `ErrorRecovery`. `zx::BootDuration::INFINITE` disables the timeout.
    pub const fn with_bulk_discharge_timeout(
        mut self,
        bulk_discharge_timeout: zx::BootDuration,
    ) -> Self {
        self.timing.bulk_discharge_timeout = bulk_discharge_timeout;
        self
    }

    /// Configures `tDRPTry` (75ms - 150ms; defaults to 100ms): how long `Try.SNK` waits before
    /// monitoring CC, and the longest `TryWait.SRC` waits for the partner's `Rd`.
    pub const fn with_drp_try(mut self, t_drp_try: zx::BootDuration) -> Self {
        self.drp_try = t_drp_try;
        self
    }

    /// Configures `tTryCCDebounce` (10ms - 20ms; defaults to 15ms): how long CC must stay stable
    /// in `Try.SNK`, and how often `TryWait.SRC` re-samples CC while waiting for `SRC.Rd`.
    pub const fn with_try_cc_debounce(mut self, t_try_cc_debounce: zx::BootDuration) -> Self {
        self.timing.try_cc_debounce = t_try_cc_debounce;
        self
    }

    /// Configures the `TryWait.SRC` `SRC.Rd` debounce duration (defaults to `170ms`, extending
    /// R2.5 §4.5.2.2.13.2's `tTryCCDebounce` to match `tCCDebounce` so toggling DRP peers are
    /// rejected; `TryWait.SRC` scanning ticks without `SRC.Rd` still use `tTryCCDebounce`).
    ///
    /// Out-of-range durations (such as `0ms`) are permitted for deterministic unit testing.
    pub const fn with_try_wait_src_debounce(
        mut self,
        try_wait_src_debounce: zx::BootDuration,
    ) -> Self {
        self.timing.try_wait_src_debounce = try_wait_src_debounce;
        self
    }

    /// Configures how long after `TryWait.SRC` exits to `Unattached.SNK` a re-entering
    /// `AttachWait.SRC` skips repeating `Try.SNK` (defaults to `500ms`, ~5x max `tDRP` in R2.5
    /// Table 4-33, without running a timer or holding a wake lease).
    ///
    /// Passing `zx::BootDuration::ZERO` resets `Try.SNK` on every `Unattached` entry (strict R2.5
    /// Figure 4-17); passing `zx::BootDuration::INFINITE` keeps it suppressed across `Unattached`
    /// until an attach completes, `AttachWait.SNK`, `ErrorRecovery`, disable, `set_port_type`, or
    /// register reset.
    pub const fn with_try_snk_cooldown(mut self, cooldown: zx::BootDuration) -> Self {
        self.try_snk_cooldown = cooldown;
        self
    }

    /// Configures bounded exponential backoff for retrying failed `Unattached` `ROLE_CONTROL` or
    /// `Look4Connection` writes (defaults to 3 attempts: 250ms, 500ms, 1s; pass
    /// [`RecoveryConfig::DISABLED`] to disable timer-driven retries).
    ///
    /// Retries run without holding a wake lease across the backoff window and without inflating
    /// `enable_failure_count`.
    pub const fn with_detection_retry(mut self, detection_retry: RecoveryConfig) -> Self {
        self.timing.detection_retry = detection_retry;
        self
    }

    /// Controls whether an enabled port pulses `ErrorRecovery` (`FORCE_OPEN` for `tErrorRecovery`,
    /// USB Type-C R2.5 §4.5.2.2.2) after a controller register reset before returning to
    /// `Unattached` (disabled by default).
    ///
    /// Enable this on self-powered ports whose controller supports `ROLE_CONTROL = FORCE_OPEN` so
    /// an attached partner observes open CC terminations after a register reset (whose power-on
    /// default may be `Rd/Rd`, TCPCI Table 4-17) instead of immediately re-latching stale session
    /// state. Leave disabled on fixed-`Rd` controllers and bus-powered ports that must not drop
    /// VBUS on reset.
    pub const fn with_reset_error_recovery(mut self, enabled: bool) -> Self {
        self.timing.reset_error_recovery = enabled;
        self
    }

    /// Configures the initial [`PortType`] (defaults to [`PortType::Sink`]); change it at runtime
    /// with [`crate::TypecExt::set_port_type`].
    pub const fn with_port_type(mut self, port_type: PortType) -> Self {
        self.port_type = port_type;
        self
    }

    /// Enables or disables `DebugAccessory.SNK` for a DTS Source (`Rp/Rp`, e.g. a SuzyQ debug
    /// cable; disabled by default).
    pub const fn with_sink_debug_accessory_mode(mut self, enabled: bool) -> Self {
        self.sink_debug_accessory_mode = enabled;
        self
    }

    /// Enables or disables VCONN sourcing in `Attached.SRC` when `SRC.Ra` is present on the
    /// inactive CC pin (disabled by default).
    ///
    /// Enabling this requires [`crate::PortController::write_vconn`] to be implemented.
    pub const fn with_vconn_source(mut self, enabled: bool) -> Self {
        self.vconn_source = enabled;
        self
    }
}

impl Default for TypecConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// USB Type-C Port state container embedded in a driver implementing [`crate::Typec`].
///
/// Holds the [`TypecConfig`] timing policy, actor scope, and synchronized
/// [`crate::CcStatus`], [`TypecState`], and runner state; all state operations are accessed via
/// [`crate::TypecExt`].
pub struct TypecPort {
    /// Scope on which the port actor and debounce timers are spawned.
    pub(crate) scope: fasync::ScopeHandle,
    /// Immutable timing and recovery policy; `Machine` owns `port_type`, `drp_try`,
    /// `try_snk_cooldown`, and feature flags.
    pub(crate) config: PortConfig,
    pub(crate) state: Mutex<PortState>,
    #[cfg(test)]
    pub(crate) debounce_gate: OnceLock<Arc<AsyncMutex<()>>>,
}

impl fmt::Debug for TypecPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("TypecPort");
        let last_updated_time = if let Some(state) = self.state.try_lock() {
            let typec_state = state.machine.typec_state();
            debug
                .field("cc_status", &state.machine.visible_cc_status())
                .field("role_control", &state.runner.hw.role_control)
                .field("detection_pending", &state.is_detection_pending())
                .field("typec_state", &typec_state)
                .field("attached_power_role", &typec_state.power_role())
                .field("is_connected", &typec_state.is_attached())
                .field("is_sourcing_vbus", &typec_state.is_sourcing_vbus())
                .field("vbus_source_enabled", &state.runner.hw.is_source_enabled())
                .field("vbus_discharge_armed", &state.runner.hw.vbus_discharge.is_enabled())
                .field("vbus_seen_below_present", &state.runner.hw.vbus_seen_below_present)
                .field("vbus_sink_enabled", &state.runner.hw.vbus_sink.is_enabled())
                .field("role_control_synced", &state.runner.hw.role_sync.is_role_synced())
                .field("needs_clear_attached", &state.runner.hw.needs_clear_attached)
                .field("is_disabled", &state.machine.is_disabled())
                .field("drp_try", &state.machine.drp_try)
                .field("try_snk_cooldown", &state.machine.try_snk_cooldown)
                .field("port_type", &state.machine.port_type)
                .field("sink_debug_accessory_mode", &state.machine.sink_debug_accessory_mode)
                .field("vconn_source", &state.machine.vconn_source)
                .field("vconn_enabled", &state.runner.hw.is_vconn_enabled());
            Some(state.machine.telemetry.last_updated_time)
        } else {
            debug.field("state", &"<locked>");
            None
        };
        debug.field("config", &self.config);
        if let Some(last_updated_time) = last_updated_time {
            debug.field("last_updated_time", &last_updated_time);
        }
        debug.finish()
    }
}

impl TypecPort {
    /// Creates a new [`TypecPort`] initialized from `config`.
    ///
    /// Cancelling `scope` aborts in-flight runner tasks and timers without invoking detach
    /// callbacks (whereas closing `scope` blocks new actor spawns and timers while letting an
    /// in-flight actor finish), so drivers shutting down must disarm VBUS discharge, close or
    /// restore the sink path, and place hardware in a safe state directly.
    pub fn new(scope: fasync::ScopeHandle, config: TypecConfig) -> Self {
        if config.timing.error_recovery < T_ERROR_RECOVERY_MIN {
            log::warn!(
                "Configuring tErrorRecovery ({:?}) below USB Type-C R2.5 25ms minimum",
                config.timing.error_recovery
            );
        }
        Self {
            scope,
            config: config.timing,
            state: Mutex::new(PortState::new(&config)),
            #[cfg(test)]
            debounce_gate: OnceLock::new(),
        }
    }

    /// Returns the gate that holds debounce timers in flight while it is locked.
    #[cfg(test)]
    pub(crate) fn debounce_gate(&self) -> &Arc<AsyncMutex<()>> {
        self.debounce_gate.get_or_init(|| Arc::new(AsyncMutex::new(())))
    }
}

/// Committed partner metadata passed to [`crate::Typec::on_partner_attached`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachInfo {
    /// Attached power role (`PowerRole::Sink` or `PowerRole::Source`).
    pub role: PowerRole,
    /// Cable plug orientation, or `None` when unoriented (e.g. `DebugAccessory.SNK`).
    pub orientation: Option<fconnector::Orientation>,
    /// Active accessory mode (`DebugAccessorySnk` for `Rp/Rp`), or `None` for standard attach.
    pub accessory: Option<Accessory>,
    /// Initial Sink `Rp` advertisement, or `None` when attached as `PowerRole::Source`.
    pub sink_rp_level: Option<RpValue>,
    /// Whether VCONN sourcing is active (`Attached.SRC` with `SRC.Ra` when enabled).
    pub vconn_enabled: bool,
}

impl AttachInfo {
    /// Creates an [`AttachInfo`] for `role` with `None`/`false` optional metadata.
    pub const fn new(role: PowerRole) -> Self {
        Self { role, orientation: None, accessory: None, sink_rp_level: None, vconn_enabled: false }
    }
}

/// Immutable operational status snapshot of a Type-C port.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypecStatus {
    /// Current [`TypecState`] (including an in-flight `on_partner_attached` candidate).
    pub state: TypecState,
    /// Cable plug orientation, or `None` when unattached, disabled, or unoriented.
    pub orientation: Option<fconnector::Orientation>,
    /// Active [`Accessory`] mode, if any.
    pub accessory: Option<Accessory>,
    /// Committed Sink `Rp` level, or `None` unless attached as a Sink.
    pub sink_rp_level: Option<RpValue>,
    /// Most recent processed [`CcStatus`] (`Open` while disabled).
    pub cc_status: CcStatus,
    /// Last written or read `ROLE_CONTROL`, or `None` when unknown or after reset.
    pub role_control: Option<RoleControl>,
    /// Current [`PortType`].
    pub port_type: PortType,
    /// `true` while VBUS sourcing is active or a stop write failed.
    pub vbus_source_enabled: bool,
    /// `true` while VCONN sourcing is active or a stop write failed.
    pub vconn_enabled: bool,
    /// `true` if VBUS discharge is armed (or a disarm write failed).
    pub vbus_discharge_armed: bool,
    /// `true` unless a failed reset recovery or `set_enabled(true)` left `ROLE_CONTROL`
    /// unsynchronized.
    pub role_control_synced: bool,
    /// `true` if an `Unattached` `ROLE_CONTROL` / `Look4Connection` write failed or
    /// `!role_control_synced` while enabled.
    pub detection_pending: bool,
    /// Active attach or disconnect debounce direction, if any.
    pub active_debounce_direction: Option<DebounceDirection>,
    /// `true` if a debounce timer or async operation is currently in flight (always `true` inside
    /// [`crate::Typec`] callbacks).
    pub busy: bool,
}

impl TypecStatus {
    /// Returns `true` if attached (`Attached.SNK`, `DebugAccessory.SNK`, or Source states).
    pub const fn is_connected(&self) -> bool {
        self.state.is_attached()
    }

    /// Returns the attached [`PowerRole`], if connected.
    pub const fn attached_power_role(&self) -> Option<PowerRole> {
        self.state.power_role()
    }

    /// Returns `true` if the port is `Disabled`.
    pub const fn is_disabled(&self) -> bool {
        matches!(self.state, TypecState::Disabled)
    }
}

/// Internal port snapshot combining [`TypecStatus`] with Inspect-only telemetry fields.
pub(crate) struct PortSnapshot {
    pub(crate) status: TypecStatus,
    pub(crate) vbus_sink_enabled: bool,
    pub(crate) needs_clear_attached: bool,
    pub(crate) disabled_reason: Option<DisabledReasonLabel>,
    pub(crate) pending_timer: &'static str,
    pub(crate) partner_held: bool,
    pub(crate) partner_held_reason: &'static str,
    pub(crate) telemetry: Telemetry,
}
