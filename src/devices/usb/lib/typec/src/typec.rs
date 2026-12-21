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
/// transport requires it.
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
    /// `Try.SNK`, attach, and debounced `vSafe0V` (while re-arming on a `vSafe0V` bounce,
    /// preserving active bleed across `set_enabled(true)`, and re-evaluating residual VBUS during
    /// reset recovery, so drivers must not reset controller power-path registers directly). On
    /// edge-triggered hardware like TCPCI `POWER_CONTROL.ForceDischarge`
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
    /// [`crate::TypecPort`] calls this on entering `Unattached` after presenting its terminations.
    fn look_for_connection(&mut self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Opens or closes the VBUS sink path (`COMMAND.SinkVbus` / `DisableSinkVbus`), returning
    /// `Ok(true)` if a controller-managed sink path is now open or `Ok(false)` when closed or
    /// externally managed (default).
    ///
    /// - Opens before [`Typec::on_partner_attached`] on `Attached.SNK` and closes on detach or
    ///   disable, keeping partner VBUS paths open across `AttachWait.SNK` / reset while live.
    /// - Controllers whose `SinkVbus` gates power-path FETs must keep an input-current ceiling
    ///   `<= 500 mA` (Default USB Power, R2.5 Table 4-20) until `on_partner_attached` applies `Rp`.
    fn write_vbus_sink(&mut self, _enable: bool) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }

    /// Enables or disables sourcing `vSafe5V` VBUS to the partner (defaults to refusing `true`).
    ///
    /// - `TypecPort` clears boot/reset sourcing via `write_vbus_source(false)` before sampling VBUS
    ///   or forcing CC open, enables sourcing on `Attached.SRC` before [`Typec::on_partner_attached`],
    ///   and disables it before detaching or tearing down a Source session.
    /// - Failing to cut sourcing disables the port via [`DisableReason::SourceStuck`] and retries
    ///   cutting on subsequent alerts, resets, or `set_enabled`.
    fn write_vbus_source(&mut self, enable: bool) -> impl Future<Output = Result<()>> + Send {
        async move {
            if enable { Err(anyhow::anyhow!("sourcing VBUS is not supported")) } else { Ok(()) }
        }
    }

    /// Enables or disables sourcing 5 V VCONN (`POWER_CONTROL.EnableVconn`); defaults to refusing
    /// `Some(_)` (`with_vconn_source(true)` requires an implementation).
    ///
    /// - `Normal` supplies VCONN on `CC2` (`CC1` active); `Reverse` supplies VCONN on `CC1`.
    /// - Applied before [`Self::write_vbus_source`]`(true)` on `Attached.SRC` with `SRC.Ra` (set
    ///   `TCPC_CONTROL.PlugOrientation` before `EnableVconn = 1`; TCPCI §4.4.5.1, §4.4.5.4).
    /// - Boot/reset `write_vconn(None)` runs only when `with_vconn_source(true)` is configured.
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

    /// Configures controller state tied to an attached partner (`PlugOrientation` before
    /// `AutoDischargeDisconnect` on TCPCI; Figure 4-24) before sourcing VBUS/VCONN or invoking
    /// [`Typec::on_partner_attached`].
    ///
    /// - Called for `Attached.SRC`, `Attached.SNK`, and oriented `DebugAccessory.SNK` (skipped for
    ///   unoriented `DebugAccessory.SNK`, if `clear_attached` fails, or if static `Rd` commit
    ///   failed).
    /// - Drivers using external Source VBUS with `AutoDischargeDisconnect = 1` must cut boost early
    ///   or opt out of `AutoDischargeDisconnect`; otherwise let [`crate::TypecPort::handle_cc_status`]
    ///   drive `SRC.Open` disconnect rather than [`crate::TypecPort::handle_source_supply_lost`].
    /// - Transient bus retries belong in [`PortController`]: failure aborts Source attach without
    ///   sourcing VBUS, whereas Sink attach logs a warning and continues.
    fn configure_attached(
        &mut self,
        _role: PowerRole,
        _orientation: fconnector::Orientation,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Clears attached controller state (`AutoDischargeDisconnect` / `PlugOrientation`) before any
    /// `ROLE_CONTROL` write or `Look4Connection` restart (TCPCI Figures 4-25, 4-26), except
    /// best-effort before `FORCE_OPEN` on a stuck Source or after controller-reset recovery.
    ///
    /// Must be idempotent (also runs at cold boot and after a failed `configure_attached`).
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

    /// Invoked on attaching (`Attached.SNK`, `DebugAccessory.SNK`, or `Attached.SRC`).
    ///
    /// - For Sink, `partner.sink_rp_level` holds the attached `Rp`; the sink path remains open across
    ///   attach until VBUS drops or detach.
    /// - For Source, VBUS (and VCONN if `partner.vconn_enabled`) is already enabled. Returning `Err`
    ///   cuts VCONN/VBUS, holds the partner in `AttachWait` without calling `on_partner_detached`,
    ///   and leaves partial peripheral state for the caller (or for `on_partner_detached` if a
    ///   turn is dropped mid-callback before `recover_from_reset`).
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
    /// Not invoked when `Unattached` is entered already at `vSafe0V` without an in-flight
    /// `vSafe0V` debounce, when [`PortController::write_vbus_discharge`] reports `Ok(false)`
    /// (unsupported), when [`crate::TypecPort::recover_from_reset`] cancels an active debounce
    /// before restoring, or when the discharge timeout stops discharge above `vSafe0V`, so do not
    /// gate connection detection solely on this hook.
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

    /// Invoked by [`crate::TypecPort::recover_from_reset`] after stopping sourcing and detaching any
    /// active partner, before restoring discharge, closing a disabled sink path, or writing `ROLE_CONTROL`.
    ///
    /// Restore cleared controller state (faults, alert masks) without re-enabling peripherals
    /// quiesced by [`Self::on_port_disabled`]; when `is_disabled` is `true`, idempotently keep
    /// them quiesced.
    fn on_port_reset(
        &mut self,
        _is_disabled: bool,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }
}
