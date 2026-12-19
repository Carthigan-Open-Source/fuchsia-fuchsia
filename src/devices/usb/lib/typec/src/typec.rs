// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Driver integration traits for [`crate::TypecPort`], separating hardware mechanism from product
//! policy on the driver's controller type:
//! - [`PortController`]: hardware mechanism (CC and VBUS register operations).
//! - [`Typec`]: board and product policy (handling attach, Sink `Rp`, detach, unattached, and
//!   `vSafe0V` notifications, receiving [`AttachInfo`] on attach).

use crate::cc::{CcStatus, PowerRole, RoleControl, RpValue};
use crate::port::AttachInfo;
use anyhow::Result;
use fidl_next_fuchsia_hardware_usb_connector as fconnector;
use std::future::Future;

/// Hardware operations a port controller performs for [`crate::TypecPort`], in USB Type-C terms.
///
/// [`crate::TypecPort`] drives these methods sequentially with exclusive `&mut self` access without
/// holding any lock. Implementations should handle transport-level bus retries internally when their
/// transport requires it, while [`crate::TypecPort`] performs a single high-level retry on selected
/// transitions (for example, cutting VBUS or VCONN, clearing or configuring attached state, opening
/// or closing VBUS paths, and committing `ROLE_CONTROL`).
pub trait PortController: Send {
    /// Reads and decodes instantaneous `CC_STATUS`.
    ///
    /// With `ROLE_CONTROL.DRP = 0`, decode using `ROLE_CONTROL.CC1`/`CC2` rather than
    /// `CC_STATUS.ConnectResult` (which can still reflect the prior toggle result across `Try.SNK`
    /// or `TryWait.SRC`; TCPCI Rev 2.0 Ver 1.3 Figure 4-24, Table 4-22).
    fn read_cc_status(&mut self) -> impl Future<Output = Result<CcStatus>> + Send;

    /// Returns whether VBUS is at `vSafe0V` (below 0.8 V).
    fn is_vbus_safe0v(&mut self) -> impl Future<Output = Result<bool>> + Send;

    /// Returns whether VBUS is present for a Sink: `true` once 5 V Default VBUS (`vSafe5V`) is
    /// detected on rise (`AttachWait.SNK -> Attached.SNK`, USB Type-C R2.5 §4.5.2.2.4.2; e.g.
    /// `> 4.0 V` in TCPCI Rev 2.0 Ver 1.3 Table 4-23) and `false` once VBUS falls below
    /// `vSinkDisconnect` (`0.8 V`–`3.67 V`, R2.5 Table 4-3; `< 3.5 V` in TCPCI) for VBUS-loss
    /// disconnect (`Attached.SNK -> Unattached.SNK`, §4.5.2.2.5.2).
    fn is_vbus_present(&mut self) -> impl Future<Output = Result<bool>> + Send;

    /// Starts or stops applying a bleed load that discharges VBUS toward `vSafe0V` (for example
    /// TCPCI `POWER_CONTROL.ForceDischarge`; never set while sourcing `vSafe5V` in `Attached.SRC`),
    /// returning whether software-controlled discharge is now armed (`Ok(false)` when disarmed or
    /// when the hardware lacks a controllable discharge load, such as TCPCI
    /// `DEVICE_CAPABILITIES_1.ForceDischarge = 0`).
    ///
    /// On TCPCI, implement with `POWER_CONTROL.ForceDischarge` (non-blocking; does not inhibit
    /// `Look4Connection`) rather than `AutoDischargeDisconnect`. Never arm while sourcing
    /// `vSafe5V`. [`crate::TypecPort`] starts discharge with VBUS above `vSafe0V` on entering
    /// `Unattached`, `AttachWait.SRC` (which must load VBUS, USB Type-C R2.5 §4.5.2.2.8.1), or
    /// `TryWait.SRC` and right after cutting sourced VBUS, and stops it on `AttachWait.SNK`,
    /// `Try.SNK`, attach, enable, reset recovery (which resynchronizes power-path state so drivers
    /// must not reset controller power-path registers directly), and debounced `vSafe0V` (and
    /// re-arms on a `vSafe0V` bounce). On edge-triggered hardware like TCPCI `POWER_CONTROL.ForceDischarge`
    /// (TCPCI Rev 2.0 Ver 1.3 §4.4.5.4.3, §4.4.18.2), implementations must always produce a
    /// `0 -> 1` edge when `armed = true` (clearing the bit first if already set). Defaults to
    /// `Ok(false)` for hardware that does not expose controllable VBUS discharge.
    fn write_vbus_discharge(&mut self, _armed: bool) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }

    /// Presents the CC terminations in `role` (TCPCI `ROLE_CONTROL`).
    ///
    /// [`crate::TypecPort`] writes the `Unattached` sub-state's terminations
    /// ([`PortType::role_control`] for `Unattached.SNK`, [`RoleControl::DRP_RP`] for a DRP's
    /// `Unattached.SRC`), commits the resolved terminations with toggling off upon attach (single-pin `Rd/Open` or `Open/Rd` on
    /// standard Sink attach, `Rd/Rd` on `DebugAccessory.SNK`, `Rp/Rp` on Source; TCPCI Rev 2.0
    /// Ver 1.3 Figure 4-24), switches between [`RoleControl::STATIC_RD`] (or single-pin `Rd` while
    /// probing live VBUS) and static `Rp/Rp` mid-session across `Try.SNK` and `TryWait.SRC`, and
    /// forces terminations open while disabled. Defaults to `Ok(())` only for
    /// [`RoleControl::STATIC_RD`] on fixed-`Rd` Sink hardware, returning an error for
    /// [`RoleControl::FORCE_OPEN`] or DRP roles unless overridden.
    fn write_role_control(&mut self, role: RoleControl) -> impl Future<Output = Result<()>> + Send {
        async move {
            if role == RoleControl::STATIC_RD {
                Ok(())
            } else {
                anyhow::bail!(
                    "PortController::write_role_control is not implemented for {role:?} \
                     (required for set_enabled(false) and PortType::Drp)"
                )
            }
        }
    }

    /// Reads the presented CC terminations (TCPCI `ROLE_CONTROL`), e.g. to adopt those a bootloader
    /// left, or `None` if the hardware cannot report them.
    ///
    /// Drivers use [`crate::TypecPort::refresh_role_control`] rather than calling it directly. Defaults
    /// to `None` for fixed terminations.
    fn read_role_control(&mut self) -> impl Future<Output = Result<Option<RoleControl>>> + Send {
        async { Ok(None) }
    }

    /// Starts or restarts connection detection (TCPCI `COMMAND.Look4Connection`, Rev 2.0 Ver 1.3
    /// §4.4.8): starts autonomous toggling for a DRP `ROLE_CONTROL`, and restarts detection for a
    /// fixed role (TCPCI Table 4-27).
    ///
    /// TCPCI drivers (both [`PortType::Drp`] toggling and fixed-role restart per TCPCI Rev 2.0 Ver
    /// 1.3 §4.4.8 Table 4-27) **must** override this method; only non-TCPCI fixed-role controllers
    /// that restart detection directly on static terminations can inherit the `Ok(())` default.
    /// [`crate::TypecPort`] calls this (retrying once on error) on entering `Unattached` after
    /// presenting its terminations.
    fn look_for_connection(&mut self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Opens or closes the path from VBUS to the system load (TCPCI `COMMAND.SinkVbus` /
    /// `DisableSinkVbus`), returning whether a controller-managed sink path is now open
    /// (`Ok(false)` when closed or when VBUS sinking is managed externally).
    ///
    /// [`crate::TypecPort`] opens the path before [`Typec::on_partner_attached`] on `Attached.SNK`
    /// and closes it on detach, `AttachWait.SRC`, `Unattached`, and unconditionally on
    /// [`crate::TypecPort::set_enabled`]`(false)` (or [`crate::TypecPort::recover_from_reset`] while
    /// disabled) so a disabled port stops drawing VBUS power. Controllers whose `SinkVbus` gates
    /// power-path FETs must keep a hardware input-current ceiling `<= 500 mA` (Default USB Power,
    /// USB Type-C R2.5 Table 4-20) until `on_partner_attached` configures the committed `Rp` limit.
    /// Because `DisableSinkVbus` (`0x44`) may also discharge VBUS to `vSafe0V` (TCPCI Rev 2.0 Ver
    /// 1.3 §4.4.8 Table 4-27), [`crate::TypecPort`] skips closing across `AttachWait.SNK`, held Sink
    /// attaches, non-detach `Unattached` entries on live partner VBUS (until VBUS drops), and
    /// enabled reset recovery. [`crate::TypecPort`] caches the last confirmed state (resynchronized
    /// through [`crate::TypecPort::recover_from_reset`] after a controller register reset); defaults to
    /// `Ok(false)` when managed externally.
    fn write_vbus_sink(&mut self, _enable: bool) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }

    /// Enables or disables sourcing VBUS (`vSafe5V`) to the partner.
    ///
    /// Starts with [`crate::TypecStatus::vbus_source_enabled`]` == false` (and
    /// [`crate::TypecPort::sync_initial_state`], cold-boot [`crate::TypecPort::set_enabled`]`(false)`,
    /// and [`crate::TypecPort::recover_from_reset`] call `write_vbus_source(false)` before sampling
    /// VBUS or forcing CC open so any bootloader- or reset-left supply is turned off), enables it
    /// on entering `Attached.SRC` before [`Typec::on_partner_attached`], and disables it on
    /// `AttachWait`, on detach before [`Typec::on_partner_detached`], on a failed Source attach, on
    /// [`crate::TypecPort::handle_vbus_fault`], on [`crate::TypecPort::handle_source_supply_lost`],
    /// on disable, on a port-type change, and on reset recovery. If a cut fails, the port disables
    /// itself via [`DisableReason::SourceStuck`] and retries stopping sourcing on alerts, resets,
    /// or [`crate::TypecPort::set_enabled`]. Defaults to refusing to source VBUS.
    fn write_vbus_source(&mut self, enable: bool) -> impl Future<Output = Result<()>> + Send {
        async move {
            if enable { Err(anyhow::anyhow!("sourcing VBUS is not supported")) } else { Ok(()) }
        }
    }

    /// Enables or disables sourcing VCONN (`5 V`, `POWER_CONTROL.EnableVconn`). Defaults to
    /// refusing `Some(_)` (`with_vconn_source(true)` requires an implementation).
    ///
    /// Applies `orientation` (`Some(Normal)` supplies VCONN on `CC2` while `CC1` is the active CC
    /// wire, `Some(Reverse)` supplies VCONN on `CC1` while `CC2` is active, `None` turns VCONN off)
    /// before [`Self::write_vbus_source`]`(true)` on `Attached.SRC` with `SRC.Ra` (R2.5 Table 4-32
    /// Note 1; TCPCI Figure 4-24). Set `TCPC_CONTROL.PlugOrientation` to match `orientation`
    /// (§4.4.5.1 Table 4-15) before `POWER_CONTROL.EnableVconn = 1` (§4.4.5.4 Table 4-19). Boot/reset
    /// `write_vconn(None)` runs only when [`crate::TypecConfig::with_vconn_source`]`(true)` is
    /// configured; [`crate::TypecPort`] owns VCONN across the attach lifecycle until a future USB
    /// PD `VCONN_Swap` / `PR_Swap` layer.
    fn write_vconn(
        &mut self,
        orientation: Option<fconnector::Orientation>,
    ) -> impl Future<Output = Result<()>> + Send {
        async move {
            if orientation.is_some() {
                Err(anyhow::anyhow!(
                    "PortController::write_vconn is not implemented \
                     (required for with_vconn_source(true))"
                ))
            } else {
                Ok(())
            }
        }
    }

    /// Configures controller state tied to an attached partner (`TCPC_CONTROL.PlugOrientation`
    /// before `POWER_CONTROL.AutoDischargeDisconnect` on TCPCI so `AutoDischargeDisconnect`
    /// monitors the resolved pin; TCPCI Rev 2.0 Ver 1.3 §4.4.5.4.1 p.56, Figure 4-24 p.94)
    /// before enabling Source VBUS/VCONN or invoking [`Typec::on_partner_attached`]. Sink attach
    /// intentionally opens the sink path first (differing from Figure 4-24) so optional attach
    /// configuration cannot block charging and initial inrush does not trip Sink disconnect
    /// detection (§4.4.5.4.2 p.56).
    ///
    /// With `AutoDischargeDisconnect = 1`, TCPCI autonomously disables Source VBUS on `SRC.Open`
    /// after `tTCPCFilter` (Figure 4-25 p.95), usually before software handles `SRC.Open`. When an
    /// external charger or regulator supplies Source VBUS instead of the TCPC,
    /// `AutoDischargeDisconnect` cannot shut off that boost on `SRC.Open` and discharges against
    /// it during `tSRCDisconnect`, so external-boost drivers should cut VBUS early or opt out of
    /// `AutoDischargeDisconnect`. Otherwise drivers must let [`crate::TypecPort::handle_cc_status`]
    /// drive disconnect rather than routing disconnect cutoffs into
    /// [`crate::TypecPort::handle_source_supply_lost`]. See the crate `README.md` for interactions
    /// with USB PD role/hard resets.
    ///
    /// Called only when plug orientation is known (`Attached.SRC`, `Attached.SNK`, and oriented
    /// `DebugAccessory.SNK`); skipped for unoriented `DebugAccessory.SNK`, because
    /// `TCPC_CONTROL.PlugOrientation` has no unoriented encoding and `AutoDischargeDisconnect`
    /// monitors a resolved CC pin (TCPCI Rev 2.0 Ver 1.3 §4.4.5.1 Table 4-15, §4.4.5.4.1).
    ///
    /// On Sink attach, if committing `ROLE_CONTROL` (`DRP = 0`) fails, `configure_attached` is
    /// deferred until a later alert commits non-DRP `Rd` (running after
    /// [`Typec::on_partner_attached`]); on a cold-boot Sink attach with `ROLE_CONTROL` already
    /// committed, a persistent `clear_attached` failure logs a warning and skips
    /// `configure_attached` while keeping `clear_attached` pending for the next role write or
    /// detach.
    ///
    /// [`crate::TypecPort`] retries a transient error once; persistent failures abort Source attach
    /// without sourcing VBUS, while Sink attach failures log a warning and continue without further
    /// retries.
    fn configure_attached(
        &mut self,
        _role: PowerRole,
        _orientation: fconnector::Orientation,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Clears controller state tied to an attached partner (`POWER_CONTROL.AutoDischargeDisconnect`)
    /// strictly before any `ROLE_CONTROL` write or `Look4Connection` restart (TCPCI Figure 4-25
    /// p.95 and Figure 4-26 p.96), except when writing [`RoleControl::FORCE_OPEN`] while VBUS or
    /// VCONN sourcing could not be stopped. In that stuck-source fallback, `clear_attached` is
    /// attempted best-effort before `FORCE_OPEN` so a responding controller clears
    /// `AutoDischargeDisconnect` and avoids entering `Connected_Invalid` (TCPCI Figure 4-19 p.89,
    /// §4.6 p.88), while a controller whose `clear_attached` write fails still proceeds with
    /// `FORCE_OPEN` to drop `Rp` promptly and retries `clear_attached` on later alerts, disables, or
    /// enables. Implementations must be idempotent because `clear_attached` also runs at cold boot
    /// and after a failed `configure_attached`. Runs once at cold boot before initial `Unattached` or
    /// `Disabled` writes in case a prior boot stage left it armed, and is skipped after a
    /// controller-reset [`crate::TypecPort::recover_from_reset`], which assumes register reset
    /// returned `AutoDischargeDisconnect` to `0b` (TCPCI Table 4-19 p.55; aborted-turn recovery
    /// still clears it). Source teardowns cut VCONN/VBUS
    /// first, and detach or `Disabled` transitions close the sink path before returning to
    /// `Unattached` or finishing `set_enabled(false)`.
    fn clear_attached(&mut self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
}

/// Why [`crate::TypecPort`] disabled its CC terminations and invoked [`Typec::on_port_disabled`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DisableReason {
    /// [`crate::TypecPort::set_enabled`]`(false)` disabled the port.
    #[non_exhaustive]
    Requested {
        /// Whether an attached partner was just torn down via [`Typec::on_partner_detached`].
        detached_partner: bool,
    },
    /// [`crate::TypecPort::set_enabled`]`(true)` failed to restore `ROLE_CONTROL` after
    /// [`Typec::on_port_enabling`] and left the port disabled (a stuck VBUS source rejects
    /// `set_enabled(true)` before `on_port_enabling`).
    EnableFailed,
    /// VBUS or VCONN sourcing could not be cut on detach, teardown, fault, initial sync, or
    /// [`crate::TypecPort::set_enabled`]`(false)`, leaving the port disabled while sourcing remains
    /// active.
    #[non_exhaustive]
    SourceStuck {
        /// Whether an attached partner was just torn down via [`Typec::on_partner_detached`].
        detached_partner: bool,
        /// Whether hardware VBUS sourcing is tracked as active (matching
        /// [`crate::TypecStatus::vbus_source_enabled`]).
        vbus_source_enabled: bool,
        /// Whether hardware VCONN sourcing is tracked as active (matching
        /// [`crate::TypecStatus::vconn_enabled`]).
        vconn_enabled: bool,
    },
}

/// Board and product policy a driver implements to integrate [`crate::TypecPort`].
///
/// Callbacks run sequentially on `&mut self` inside a turn and should complete in bounded time so
/// Spec response windows (such as `tSinkAdj`) are not delayed:
/// - Read transition state from callback arguments ([`AttachInfo`], [`RpValue`], [`DisableReason`],
///   `is_disabled`), driver fields, a [`crate::TypecPort::with_snapshot_observer`] hook, or a
///   port status snapshot published cleanly outside the turn.
pub trait Typec: Send {
    /// Invoked when the port enters `Unattached`, after updating the sink path, VBUS discharge
    /// (attach-debounce read-error recovery leaves both unchanged so live partner VBUS is not
    /// disturbed; reflected in [`crate::TypecStatus::vbus_discharge_armed`]), and `ROLE_CONTROL`
    /// (reflected in [`crate::TypecStatus::role_control`]); [`PortController::look_for_connection`]
    /// restarts detection once no partner is pending.
    ///
    /// May run again while already in `Unattached` (for example on
    /// [`crate::TypecPort::sync_initial_state`], re-enable, reset recovery, or port-type changes),
    /// so implementations must be idempotent.
    fn on_unattached(&mut self) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked on transitioning to `Attached.SNK`, `DebugAccessory.SNK` (distinguished via
    /// [`AttachInfo::accessory`]), or `Attached.SRC`: after `tCCDebounce`, or immediately for a
    /// Source partner already attached with VBUS during [`crate::TypecPort::sync_initial_state`]. For
    /// [`crate::PowerRole::Sink`], `partner.sink_rp_level` carries the initial committed `Rp`
    /// advertisement; later changes arrive via [`Self::on_sink_rp_changed`]. For
    /// [`crate::PowerRole::Source`], [`PortController::write_vbus_source`]`(true)` (and
    /// [`PortController::write_vconn`]`(Some(..))` for `Attached.SRC` with `SRC.Ra` when
    /// [`crate::TypecConfig::with_vconn_source`]`(true)` is configured, indicated by
    /// `partner.vconn_enabled`) has already succeeded.
    ///
    /// On `Err`, the port cuts any VCONN and VBUS it began sourcing, holds the partner in
    /// `AttachWait` until its CC terminations change (including across VBUS power cycles while `Rp`
    /// stays asserted), and does not call [`Self::on_partner_detached`], so retry transient bus
    /// errors internally and undo any partial setup before returning `Err` for an unrecoverable
    /// fault. Likewise, if a turn future is dropped mid-callback, the attach is rolled back and
    /// subsequent [`crate::TypecPort::recover_from_reset`] invokes [`Self::on_partner_detached`]
    /// strictly before [`Self::on_port_reset`] so any partial attach setup can be undone. For
    /// [`crate::PowerRole::Sink`], the sink path stays open while partner VBUS remains
    /// present (closing once VBUS drops or the partner detaches), so keep a safe hardware
    /// input-current ceiling.
    fn on_partner_attached(
        &mut self,
        _partner: AttachInfo,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Invoked when the partner Source changes its `Rp` current advertisement (`Default`,
    /// `Rp1_5A`, `Rp3_0A`) after attaching as a Sink (`Attached.SNK`, or `DebugAccessory.SNK`
    /// whose level comes from its `Rp` pair per USB Type-C R2.5 Table B-2), once the new level has
    /// been debounced for `tRpValueChange` (§4.5.2.3, §4.6.2.1). Read the attach-time level from
    /// [`AttachInfo::sink_rp_level`] inside [`Self::on_partner_attached`]; because the new level is
    /// already committed when this runs, handle or retry any current-limit update failure internally.
    fn on_sink_rp_changed(
        &mut self,
        _rp: RpValue,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked upon completing disconnect debounce and transitioning out of `Attached.*` (after
    /// [`crate::TypecPort`] stops, or on a faulted bus attempts to stop, sourcing VCONN and VBUS on
    /// a Source detach). When triggered by stuck-source self-disable or `set_enabled(false)`, the
    /// port has already entered `Disabled` (or `AttachWait.SRC` (`Held`) / `Unattached` if
    /// `FORCE_OPEN` failed during a steady / already-disconnecting Source session) and attempted
    /// [`RoleControl::FORCE_OPEN`] before this callback runs.
    ///
    /// Also invoked (before [`Self::on_port_reset`]) if [`crate::TypecPort::recover_from_reset`]
    /// recovers a turn dropped mid-attach or mid-detach, so implementations should treat a repeated
    /// or unsolicited detach after an aborted attach as a no-op.
    fn on_partner_detached(
        &mut self,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Informational notification invoked in `Unattached` (including while disabled) once an armed
    /// VBUS discharge disarms at `vSafe0V` (after [`crate::TypecConfig::with_vsafe0v_debounce`], or
    /// when [`crate::TypecConfig::with_discharge_timeout`] samples `vSafe0V`).
    ///
    /// Not invoked when `Unattached` is entered already at `vSafe0V`, when
    /// [`PortController::write_vbus_discharge`] reports `Ok(false)` (unsupported), or when the
    /// discharge timeout stops discharge above `vSafe0V`, so do not gate connection detection solely
    /// on this hook.
    fn on_vsafe0v(
        &mut self,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked once the port disables CC terminations: by [`crate::TypecPort::set_enabled`]`(false)`
    /// ([`DisableReason::Requested`], after stopping VCONN/VBUS sourcing and tearing down any
    /// attached partner), if [`crate::TypecPort::set_enabled`]`(true)` fails to restore
    /// `ROLE_CONTROL` after [`Self::on_port_enabling`] ([`DisableReason::EnableFailed`]), or when
    /// VBUS or VCONN sourcing cannot be stopped ([`DisableReason::SourceStuck`]), so the driver
    /// can quiesce the rest of the port (e.g. charger detection and data switches).
    fn on_port_disabled(
        &mut self,
        _reason: DisableReason,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked by [`crate::TypecPort::set_enabled`]`(true)` before `ROLE_CONTROL` is restored, so
    /// the driver can re-arm what it quiesced in [`Self::on_port_disabled`].
    fn on_port_enabling(
        &mut self,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked by [`crate::TypecPort::recover_from_reset`] (including after an aborted mutating
    /// [`crate::TypecPort`] turn) after attempting to stop VCONN and VBUS sourcing and finishing any
    /// active partner teardown via [`Self::on_partner_detached`], **before** the port updates VBUS
    /// discharge, closes a disabled sink path, or rewrites `ROLE_CONTROL` (`is_disabled` reflects
    /// whether the port was disabled when the reset ran; a stuck source may still disable it
    /// afterwards via [`Self::on_port_disabled`]). Drivers should restore cleared controller
    /// configuration (fault clears, bus enables, alert masks) without re-enabling peripherals that
    /// [`Self::on_port_disabled`] quiesced. When `is_disabled` is `true`, also idempotently ensure
    /// those peripherals stay quiesced, since dropping a `set_enabled` turn mid-await can leave
    /// the port disabled without delivering [`Self::on_port_disabled`].
    fn on_port_reset(
        &mut self,
        _is_disabled: bool,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }
}
