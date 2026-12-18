// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Driver integration traits for [`TypecPort`], split into three roles:
//! - [`PortController`]: hardware mechanism (CC and VBUS register operations), kept separate from
//!   policy so register-layer crates can implement it independently of board wiring.
//! - [`Typec`]: board and product policy (embedding [`TypecPort`] and handling attach, Sink `Rp`,
//!   detach, unattached, and `vSafe0V` notifications).
//! - [`TypecExt`]: blanket-implemented entry points and queries callers invoke on the driver,
//!   kept separate from [`Typec`] so drivers cannot override state-machine invariants.

use crate::actor::{Action, CcSampleMode, run_command};
use crate::cc::{Accessory, CcStatus, PowerRole, RoleControl, RpValue};
use crate::port::{AttachInfo, DebounceDirection, PortType, TypecPort, TypecState, TypecStatus};
use anyhow::Result;
use fidl_next_fuchsia_hardware_usb_connector as fconnector;
use log::debug;
use std::future::Future;
use std::sync::Arc;

/// Hardware operations a port controller performs for [`TypecPort`], in USB Type-C terms.
///
/// [`TypecPort`] drives these methods sequentially on the port actor (plus read-only
/// [`TypecExt::sample_attachable_role`]) without holding the port lock. Implementations should
/// handle transport-level bus retries internally when their transport requires it, while
/// [`TypecPort`] performs a single high-level retry on selected transitions (for example, cutting
/// VBUS or VCONN, clearing or configuring attached state, opening or closing VBUS paths, and
/// committing `ROLE_CONTROL`).
pub trait PortController: Send + Sync + 'static {
    /// Reads the instantaneous CC line state and returns the decoded [`CcStatus`]. May be called
    /// concurrently with actor turns through [`TypecExt::sample_attachable_role`].
    ///
    /// With `ROLE_CONTROL.DRP = 0`, drivers must decode `CC_STATUS` using `ROLE_CONTROL.CC1` /
    /// `CC2` rather than `CC_STATUS.ConnectResult` (which can still reflect the prior toggle
    /// result across `Try.SNK` or `TryWait.SRC`; TCPCI Rev 2.0 Ver 1.3 Figure 4-24, Table 4-22).
    fn read_cc_status(&self) -> impl Future<Output = Result<CcStatus>> + Send;

    /// Reads whether VBUS is at `vSafe0V` (below 0.8 V).
    fn is_vbus_safe0v(&self) -> impl Future<Output = Result<bool>> + Send;

    /// Reads whether VBUS is present for a Sink: `true` once 5 V Default VBUS (`vSafe5V`) is
    /// detected on rise (`AttachWait.SNK -> Attached.SNK`, USB Type-C R2.5 §4.5.2.2.4.2; e.g.
    /// `> 4.0 V` in TCPCI Rev 2.0 Ver 1.3 Table 4-23) and `false` once VBUS falls below
    /// `vSinkDisconnect` (`0.8 V`–`3.67 V`, R2.5 Table 4-3; `< 3.5 V` in TCPCI) for VBUS-loss
    /// disconnect (`Attached.SNK -> Unattached.SNK`, §4.5.2.2.5.2).
    fn is_vbus_present(&self) -> impl Future<Output = Result<bool>> + Send;

    /// Starts or stops applying a bleed load that discharges VBUS toward `vSafe0V` (for example
    /// TCPCI `POWER_CONTROL.ForceDischarge`; never set while sourcing `vSafe5V` in `Attached.SRC`),
    /// returning whether software-controlled discharge is now armed (`Ok(false)` when disarmed or
    /// when the hardware lacks a controllable discharge load, such as TCPCI
    /// `DEVICE_CAPABILITIES_1.ForceDischarge = 0`).
    ///
    /// On TCPCI, implement with `POWER_CONTROL.ForceDischarge` (non-blocking; does not inhibit
    /// `Look4Connection`) rather than `AutoDischargeDisconnect`. Never arm while sourcing
    /// `vSafe5V`. [`TypecPort`] starts discharge with VBUS above `vSafe0V` on entering `Unattached`,
    /// `AttachWait.SRC` (which must load VBUS, USB Type-C R2.5 §4.5.2.2.8.1), or `TryWait.SRC` and
    /// right after cutting sourced VBUS, and stops it on `AttachWait.SNK`, `Try.SNK`, attach,
    /// enable, reset recovery (which resynchronizes power-path state so drivers must not reset
    /// controller power-path registers directly), and debounced `vSafe0V` (and re-arms on a
    /// `vSafe0V` bounce). On edge-triggered hardware like TCPCI `POWER_CONTROL.ForceDischarge`
    /// (TCPCI Rev 2.0 Ver 1.3 §4.4.5.4.3, §4.4.18.2), implementations must always produce a
    /// `0 -> 1` edge when `armed = true` (clearing the bit first if already set). Defaults to
    /// `Ok(false)` for hardware that does not expose controllable VBUS discharge.
    fn write_vbus_discharge(&self, _armed: bool) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }

    /// Presents the CC terminations in `role` (TCPCI `ROLE_CONTROL`).
    ///
    /// [`TypecPort`] writes the `Unattached` sub-state's terminations ([`PortType::role_control`]
    /// for `Unattached.SNK`, [`RoleControl::DRP_RP`] for a DRP's `Unattached.SRC`), commits the
    /// resolved terminations with toggling off upon attach (single-pin `Rd/Open` or `Open/Rd` on
    /// standard Sink attach, `Rd/Rd` on `DebugAccessory.SNK`, `Rp/Rp` on Source; TCPCI Rev 2.0
    /// Ver 1.3 Figure 4-24), switches between [`RoleControl::STATIC_RD`] (or single-pin `Rd` while
    /// probing live VBUS) and static `Rp/Rp` mid-session across `Try.SNK` and `TryWait.SRC`, and
    /// forces terminations open while disabled. Defaults to `Ok(())` only for
    /// [`RoleControl::STATIC_RD`] on fixed-`Rd` Sink hardware, returning an error for
    /// [`RoleControl::FORCE_OPEN`] or DRP roles unless overridden.
    fn write_role_control(&self, role: RoleControl) -> impl Future<Output = Result<()>> + Send {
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
    /// Drivers use [`TypecExt::refresh_role_control`] rather than calling it directly. Defaults to
    /// `None` for fixed terminations.
    fn read_role_control(&self) -> impl Future<Output = Result<Option<RoleControl>>> + Send {
        async { Ok(None) }
    }

    /// Starts or restarts connection detection (TCPCI `COMMAND.Look4Connection`, Rev 2.0 Ver 1.3
    /// §4.4.8): starts autonomous toggling for a DRP `ROLE_CONTROL`, and restarts detection for a
    /// fixed role (TCPCI Table 4-27).
    ///
    /// TCPCI drivers (both [`PortType::Drp`] toggling and fixed-role restart per TCPCI Rev 2.0 Ver
    /// 1.3 §4.4.8 Table 4-27) **must** override this method; only non-TCPCI fixed-role controllers
    /// that restart detection directly on static terminations can inherit the `Ok(())` default.
    /// [`TypecPort`] calls this (retrying once on error) on entering `Unattached` after presenting
    /// its terminations.
    fn look_for_connection(&self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Opens or closes the path from VBUS to the system load (TCPCI `COMMAND.SinkVbus` /
    /// `DisableSinkVbus`), returning whether a controller-managed sink path is now open
    /// (`Ok(false)` when closed or when VBUS sinking is managed externally).
    ///
    /// [`TypecPort`] opens the path before [`Typec::on_partner_attached`] on `Attached.SNK` and
    /// closes it on detach, `AttachWait.SRC`, `Unattached`, and unconditionally on
    /// [`TypecExt::set_enabled`]`(false)` (or [`TypecExt::recover_from_reset`] while disabled) so a
    /// disabled port stops drawing VBUS power. Controllers whose `SinkVbus` gates power-path FETs
    /// must keep a hardware input-current ceiling `<= 500 mA` (Default USB Power, USB Type-C R2.5
    /// Table 4-20) until `on_partner_attached` configures the committed `Rp` limit. Because
    /// `DisableSinkVbus` (`0x44`) may also discharge VBUS to `vSafe0V` (TCPCI Rev 2.0 Ver 1.3
    /// §4.4.8 Table 4-27), [`TypecPort`] skips closing across `AttachWait.SNK`, held Sink
    /// attaches, non-detach `Unattached` entries on live partner VBUS (until VBUS drops), and
    /// enabled reset recovery. [`TypecPort`] caches the last confirmed state (resynchronized
    /// through [`TypecExt::recover_from_reset`] after a controller register reset); defaults to
    /// `Ok(false)` when managed externally.
    fn write_vbus_sink(&self, _enable: bool) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }

    /// Enables or disables sourcing VBUS (`vSafe5V`) to the partner.
    ///
    /// [`TypecPort`] starts with [`TypecExt::is_vbus_source_enabled`]` == false` (and
    /// [`TypecExt::sync_initial_state`], cold-boot [`TypecExt::set_enabled`]`(false)`, and
    /// [`TypecExt::recover_from_reset`] call `write_vbus_source(false)` before sampling VBUS or
    /// forcing CC open so any bootloader- or reset-left supply is turned off), enables it on
    /// entering `Attached.SRC` before [`Typec::on_partner_attached`], and disables it on
    /// `AttachWait`, on detach before [`Typec::on_partner_detached`], on a failed Source attach, on
    /// [`TypecExt::handle_vbus_fault`], on [`TypecExt::handle_source_supply_lost`], on disable, on
    /// a port-type change, and on reset recovery. If a cut fails, [`TypecPort`] disables the port
    /// via [`DisableReason::SourceStuck`] and retries stopping sourcing on alerts, resets, or
    /// [`TypecExt::set_enabled`]. Defaults to refusing to source VBUS.
    fn write_vbus_source(&self, enable: bool) -> impl Future<Output = Result<()>> + Send {
        async move {
            if enable { Err(anyhow::anyhow!("sourcing VBUS is not supported")) } else { Ok(()) }
        }
    }

    /// Enables or disables sourcing VCONN (`5 V`, `POWER_CONTROL.EnableVconn`). Defaults to
    /// refusing `Some(_)` (`with_vconn_source(true)` requires an implementation).
    ///
    /// `Some(Orientation::Normal)` supplies VCONN on `CC2` (`CC1` is the active CC wire),
    /// `Some(Orientation::Reverse)` supplies VCONN on `CC1` (`CC2` is the active CC wire), and
    /// `None` stops VCONN sourcing. Called before [`Self::write_vbus_source`]`(true)` on standard
    /// `Attached.SRC` with `SRC.Ra` (USB Type-C R2.5 Table 4-32 Note 1, TCPCI Rev 2.0 Ver 1.3
    /// Figure 4-24). TCPCI drivers must ensure `TCPC_CONTROL.PlugOrientation` matches `orientation`
    /// (§4.4.5.1 Table 4-15) before setting `POWER_CONTROL.EnableVconn = 1` (§4.4.5.4 Table 4-19).
    /// When [`crate::TypecConfig::with_vconn_source`]`(true)` is configured,
    /// [`TypecExt::sync_initial_state`] and [`TypecExt::recover_from_reset`] call
    /// `write_vconn(None)` to cut any boot- or reset-left VCONN rail (skipped when
    /// `with_vconn_source(false)` so non-VCONN ports incur no extra bus I/O). [`TypecPort`]
    /// currently owns VCONN state across the attach lifecycle, so a future USB PD
    /// `VCONN_Swap` / `PR_Swap` layer will need coordinated ownership.
    fn write_vconn(
        &self,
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
    /// `AutoDischargeDisconnect`. Otherwise drivers must let [`TypecExt::handle_cc_status`] drive
    /// disconnect rather than routing disconnect cutoffs into
    /// [`TypecExt::handle_source_supply_lost`]. See the crate `README.md` for interactions with USB
    /// PD role/hard resets.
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
    /// [`TypecPort`] retries a transient error once; persistent failures abort Source attach
    /// without sourcing VBUS, while Sink attach failures log a warning and continue without
    /// further retries.
    fn configure_attached(
        &self,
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
    /// `Disabled` writes in case a prior boot stage left it armed, and is skipped after
    /// [`TypecExt::recover_from_reset`], which assumes register reset returned
    /// `AutoDischargeDisconnect` to `0b` (TCPCI Table 4-19 p.55). Source teardowns cut VCONN/VBUS
    /// first, and detach or `Disabled` transitions close the sink path before returning to
    /// `Unattached` or finishing `set_enabled(false)`.
    fn clear_attached(&self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
}

/// Why [`TypecPort`] disabled its CC terminations and invoked [`Typec::on_port_disabled`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DisableReason {
    /// [`TypecExt::set_enabled`]`(false)` disabled the port.
    #[non_exhaustive]
    Requested {
        /// Whether an attached partner was just torn down via [`Typec::on_partner_detached`].
        detached_partner: bool,
    },
    /// [`TypecExt::set_enabled`]`(true)` failed to restore `ROLE_CONTROL` after
    /// [`Typec::on_port_enabling`] and left the port disabled (a stuck VBUS source rejects
    /// `set_enabled(true)` before `on_port_enabling`).
    EnableFailed,
    /// VBUS or VCONN sourcing could not be cut on detach, teardown, fault, initial sync, or
    /// [`TypecExt::set_enabled`]`(false)`, leaving the port disabled while sourcing remains active
    /// (query [`TypecExt::is_vbus_source_enabled`] and [`TypecExt::is_vconn_enabled`] to check
    /// which rail stayed on).
    #[non_exhaustive]
    SourceStuck {
        /// Whether an attached partner was just torn down via [`Typec::on_partner_detached`].
        detached_partner: bool,
    },
}

/// Board and product policy a driver implements to integrate [`TypecPort`]: the state container
/// and the callbacks the connection state machine invokes on transitions.
///
/// Callbacks run sequentially on the port actor without holding the port lock and should complete
/// in bounded time so queued transitions and Spec response windows (such as `tSinkAdj`) are not
/// delayed. Sync [`TypecExt`] queries (which already reflect the candidate attachment during
/// [`Self::on_partner_attached`], rolling back to `AttachWait` on `Err`) and
/// [`TypecExt::sample_attachable_role`] are safe inside them; awaiting same-port actor commands
/// (`handle_*`, `sync_initial_state`, `refresh_role_control`, `set_port_type`,
/// `retry_source_attach`, `set_enabled`, `recover_from_reset`) or
/// [`crate::testing::TypecTestExt::wait_for_debounce`] inside a callback (directly or via another
/// task) deadlocks the actor; spawn an independent task if a follow-up command is needed.
pub trait Typec: PortController {
    /// Returns a reference to the driver's [`TypecPort`] state container.
    fn typec(&self) -> &TypecPort;

    /// Invoked when the port enters `Unattached`, after updating the sink path, VBUS discharge (see
    /// [`TypecExt::is_vbus_discharge_armed`]; attach-debounce read-error recovery leaves both
    /// unchanged so live partner VBUS is not disturbed), and `ROLE_CONTROL` (see
    /// [`TypecExt::role_control`]); [`PortController::look_for_connection`] restarts detection once
    /// no partner is pending.
    ///
    /// May run again while already in `Unattached` (for example on [`TypecExt::sync_initial_state`],
    /// re-enable, reset recovery, or port-type changes), so implementations must be idempotent.
    fn on_unattached(&self) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked on transitioning to `Attached.SNK`, `DebugAccessory.SNK` (distinguished via
    /// [`AttachInfo::accessory`]), or `Attached.SRC`: after `tCCDebounce`, or immediately for a
    /// Source partner already attached with VBUS during [`TypecExt::sync_initial_state`]. For
    /// [`PowerRole::Sink`], `partner.sink_rp_level` carries the initial committed `Rp`
    /// advertisement; later changes arrive via [`Self::on_sink_rp_changed`]. For
    /// [`PowerRole::Source`], [`PortController::write_vbus_source`]`(true)` (and
    /// [`PortController::write_vconn`]`(Some(..))` for `Attached.SRC` with `SRC.Ra` when
    /// [`crate::TypecConfig::with_vconn_source`]`(true)` is configured, indicated by
    /// `partner.vconn_enabled`) has already succeeded.
    ///
    /// On `Err`, the port cuts any VCONN and VBUS it began sourcing, holds the partner in
    /// `AttachWait` until its CC terminations change (including across VBUS power cycles while `Rp`
    /// stays asserted), and does not call [`Self::on_partner_detached`], so retry transient bus
    /// errors internally and undo any partial setup before returning `Err` for an unrecoverable
    /// fault. For [`PowerRole::Sink`], the sink path stays open while partner VBUS remains present
    /// (closing once VBUS drops or the partner detaches), so keep a safe hardware input-current
    /// ceiling.
    fn on_partner_attached(
        &self,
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
        &self,
        _rp: RpValue,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked upon completing disconnect debounce and transitioning out of `Attached.*` (after
    /// [`TypecPort`] stops, or on a faulted bus attempts to stop, sourcing VCONN and VBUS on a
    /// Source detach). When triggered by stuck-source self-disable or `set_enabled(false)`, the
    /// port has already entered `Disabled` (or `AttachWait.SRC` (`Held`) / `Unattached` if
    /// `FORCE_OPEN` failed during a steady / already-disconnecting Source session) and attempted
    /// [`RoleControl::FORCE_OPEN`] before this callback runs.
    fn on_partner_detached(
        &self,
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
    fn on_vsafe0v(&self, _wake_lease: Option<&zx::EventPair>) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked once [`TypecPort`] disables its CC terminations: by
    /// [`TypecExt::set_enabled`]`(false)` ([`DisableReason::Requested`], after stopping VCONN/VBUS
    /// sourcing and tearing down any attached partner), if [`TypecExt::set_enabled`]`(true)` fails
    /// to restore `ROLE_CONTROL` after [`Self::on_port_enabling`] ([`DisableReason::EnableFailed`]),
    /// or when VBUS or VCONN sourcing cannot be stopped ([`DisableReason::SourceStuck`]), so
    /// the driver can quiesce the rest of the port (e.g. charger detection and data switches).
    fn on_port_disabled(
        &self,
        _reason: DisableReason,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked by [`TypecExt::set_enabled`]`(true)` before `ROLE_CONTROL` is restored, so the
    /// driver can re-arm what it quiesced in [`Self::on_port_disabled`].
    fn on_port_enabling(
        &self,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked by [`TypecExt::recover_from_reset`] after attempting to stop VCONN and VBUS sourcing
    /// and finishing any active partner teardown via [`Self::on_partner_detached`], **before**
    /// [`TypecPort`] updates VBUS discharge, closes a disabled sink path, or rewrites
    /// `ROLE_CONTROL` (`is_disabled` reflects whether the port was disabled when the reset ran; a
    /// stuck source may still disable it afterwards via [`Self::on_port_disabled`]). Drivers should
    /// restore cleared controller configuration (fault clears, bus enables, alert masks) without
    /// re-enabling peripherals that [`Self::on_port_disabled`] quiesced.
    fn on_port_reset(
        &self,
        _is_disabled: bool,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }
}

/// Blanket-implemented driver API on [`Typec`] types, split into two execution modes:
/// - **Actor commands (`self: &Arc<Self>`):** serialized in FIFO order on `port.scope` so
///   callbacks never overlap and dropping a caller's future does not abort an in-flight
///   transition. Do not `await` these from inside [`Typec`] callbacks. Interrupt loops should
///   `.await` `handle_*` before acknowledging the hardware IRQ so bursts coalesce in the
///   controller's alert register rather than queuing in software.
/// - **Queries and Inspect (`&self`):** lock-only state snapshots (plus read-only
///   [`Self::sample_attachable_role`]), safe from any context including [`Typec`] callbacks.
pub trait TypecExt: Typec {
    /// Processes a hardware `CC_STATUS` alert interrupt (first retrying any stuck VBUS/VCONN
    /// source cut outside `Attached.SRC`, pending `ROLE_CONTROL` sync, or pending `Unattached`
    /// connection detection). Returns `Ok(())` without queueing if the port is currently
    /// `Disabled`, `ROLE_CONTROL` is synchronized, both VBUS and VCONN sourcing are off, and no
    /// attached controller state cleanup (`clear_attached`) is pending (including while
    /// [`Self::set_enabled`]`(true)` is queued or waiting in `tErrorRecovery`).
    ///
    /// Checking these state flags outside the actor lock is race-free: actor commands run strictly
    /// sequentially, `enable_port` keeps `is_disabled() == true` across its non-blocking
    /// `tErrorRecovery` hold and re-samples `CC_STATUS` unconditionally once `ROLE_CONTROL` is
    /// restored before `set_enabled(true)` resolves, and when `!is_role_control_synced()`,
    /// `is_vbus_source_enabled()`, `is_vconn_enabled()`, or `needs_clear_attached`, the alert
    /// queues normally so the actor retries stopping any stuck VBUS/VCONN source, clearing
    /// attached state, and rewriting `ROLE_CONTROL` before reading CC.
    fn handle_cc_status(
        self: &Arc<Self>,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        let this = Arc::clone(self);
        async move {
            let skip = {
                let state = this.typec().state.lock();
                state.machine.is_disabled()
                    && state.runner.hw.role_sync.is_role_synced()
                    && !state.runner.hw.is_any_source_enabled()
                    && !state.runner.hw.needs_clear_attached
            };
            if skip {
                return Ok(());
            }
            run_command(this, wake_lease, Action::CcStatus(CcSampleMode::Alert)).await
        }
    }

    /// Processes a hardware VBUS status change interrupt:
    /// - In `AttachWait.SRC` or `TryWait.SRC`: qualifies Source attach once VBUS drops to 0 V
    ///   (`vSafe0V`), or debounces `vSafe0V` to disarm residual VBUS discharge while debounce or a
    ///   hold is active.
    /// - In `AttachWait.SNK` or `Try.SNK`: qualifies Sink attach once
    ///   [`PortController::is_vbus_present`] reports VBUS, or closes a held Sink's open sink path
    ///   once VBUS drops.
    /// - In `Attached.SNK` / `DebugAccessory.SNK`: immediately detaches the port if VBUS falls
    ///   below `vSinkDisconnect` (returning any `CC_STATUS` read error after completing the
    ///   detach).
    /// - In `Unattached`, `Disabled`, or while held in `AttachWait.SRC`: retries stopping any stuck
    ///   VBUS or VCONN source, closes an open `Unattached` sink path preserved on live VBUS once
    ///   VBUS drops (or retries closing an unconfirmed `Disabled` sink path), retries any pending
    ///   `ROLE_CONTROL` sync or `Unattached` connection detection, disarms VBUS discharge if live
    ///   external VBUS arrives in `Unattached` after VBUS was already below `vVBUSPresent` (or
    ///   after a failed disarm), and if residual VBUS discharge is armed at `vSafe0V`, starts a
    ///   [`crate::TypecConfig::with_vsafe0v_debounce`] timer (or runs immediately when `0`) that
    ///   re-verifies `vSafe0V`, stops VBUS discharge, and invokes [`Typec::on_vsafe0v`] in
    ///   `Unattached` / `Disabled`.
    fn handle_vbus_change(
        self: &Arc<Self>,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        run_command(Arc::clone(self), wake_lease, Action::VbusChange)
    }

    /// Synchronizes port state once during driver startup with initial hardware `CC_STATUS`, when a
    /// partner may already be attached (e.g. at cold boot). If [`Self::role_control`] is still
    /// `None`, reads `ROLE_CONTROL` via [`PortController::read_role_control`] first so
    /// bootloader-configured terminations are adopted even if [`Self::refresh_role_control`] was
    /// not called beforehand, calls [`PortController::write_vbus_source`]`(false)` (and
    /// [`PortController::write_vconn`]`(None)` when [`crate::TypecConfig::with_vconn_source`]`(true)`
    /// is configured) before sampling VBUS so any bootloader-left supply is turned off (drivers
    /// whose bootloader sourced VBUS should cut and bleed residual voltage to `vSafe0V` first,
    /// since live VBUS commits a Source partner immediately for dead-battery boot charging). Commits
    /// `Attached.SNK` / `DebugAccessory.SNK` from `Unattached` or a pending `AttachWait.SNK`
    /// without `tCCDebounce` when a VBUS-supplying Source partner is present (otherwise debouncing
    /// `tCCDebounce`); a Sink partner still gets `tCCDebounce` (R2.5 §4.5.2.2.8.2); with no
    /// partner, presents `Unattached` terminations, runs [`Typec::on_unattached`], and starts
    /// connection detection, returning `Err` if cutting boot VCONN/VBUS, reading `ROLE_CONTROL`,
    /// presenting `Unattached` `ROLE_CONTROL`, or starting detection fails. Callers should use
    /// [`Self::handle_cc_status`] and [`Self::handle_vbus_change`] at runtime so `tCCDebounce` is
    /// enforced.
    fn sync_initial_state(
        self: &Arc<Self>,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        run_command(Arc::clone(self), wake_lease, Action::CcStatus(CcSampleMode::InitialSync))
    }

    /// Returns the current [`TypecState`], including an in-flight [`Typec::on_partner_attached`]
    /// candidate (rolling back to `AttachWait` on `Err`).
    fn typec_state(&self) -> TypecState {
        self.status().state
    }

    /// Returns `true` if the port is attached (`Attached.SNK`, `DebugAccessory.SNK`, or
    /// `Attached.SRC`), including an in-flight [`Typec::on_partner_attached`] candidate (rolling
    /// back to `AttachWait` on `Err`).
    fn is_connected(&self) -> bool {
        self.status().is_connected()
    }

    /// Returns the attached [`PowerRole`] if currently in `Attached.SNK`, `DebugAccessory.SNK`, or
    /// `Attached.SRC`.
    fn attached_power_role(&self) -> Option<PowerRole> {
        self.status().attached_power_role()
    }

    /// Resolves the Type-C cable plug [`fconnector::Orientation`], or `None` when unattached,
    /// disabled, or unoriented.
    fn orientation(&self) -> Option<fconnector::Orientation> {
        self.status().orientation
    }

    /// Returns the active [`Accessory`] mode, or `None` when disabled or not in accessory mode.
    fn accessory(&self) -> Option<Accessory> {
        self.status().accessory
    }

    /// Returns the `Rp` level the attached Source advertises, as last reported through
    /// [`Typec::on_sink_rp_changed`] or committed at attach; `None` unless attached as a Sink.
    fn sink_rp_level(&self) -> Option<RpValue> {
        self.status().sink_rp_level
    }

    /// Returns the most recent [`CcStatus`] sample processed by the state machine (`Open` while
    /// disabled).
    fn cc_status(&self) -> CcStatus {
        self.status().cc_status
    }

    /// Returns the TCPCI [`RoleControl`] [`TypecPort`] last wrote or read (through
    /// [`Self::refresh_role_control`] or a state transition), or `None` before the first write or
    /// read or after a controller register reset (when Inspect `role_control` reports `"unknown"`).
    fn role_control(&self) -> Option<RoleControl> {
        self.status().role_control
    }

    /// Reads `ROLE_CONTROL` through [`PortController::read_role_control`] on the port actor and
    /// records any returned value for [`Self::role_control`] (preserving the previously recorded
    /// value when `read_role_control` returns `Ok(None)`).
    fn refresh_role_control(self: &Arc<Self>) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        run_command(Arc::clone(self), None, Action::RefreshRoleControl)
    }

    /// Returns `true` if VBUS discharge is armed, or if disarming through
    /// [`PortController::write_vbus_discharge`] failed.
    fn is_vbus_discharge_armed(&self) -> bool {
        self.status().vbus_discharge_armed
    }

    /// Returns the current [`PortType`].
    fn port_type(&self) -> PortType {
        self.status().port_type
    }

    /// Switches the [`PortType`].
    ///
    /// Leaving [`PortType::Drp`] during `AttachWait.SRC`, `Try.SNK`, `TryWait.SRC`, or
    /// `Attached.SRC` tears down the session (stops sourcing VCONN and VBUS and runs
    /// [`Typec::on_partner_detached`] if attached), then holds `ErrorRecovery`
    /// (`RoleControl::FORCE_OPEN` for `tErrorRecovery`) before entering `Unattached` and presenting
    /// the new [`PortType`]'s terminations (keeping any residual VBUS discharge running). Switching
    /// only [`TryRole`](crate::TryRole) between `PortType::Drp` variants updates the `Try.SNK`
    /// preference and clears any active `Try.SNK` cooldown without tearing down an active session
    /// or rewriting identical `DRP` terminations. If stopping VCONN or VBUS fails, the port
    /// disables itself via [`DisableReason::SourceStuck`]; if updating `ROLE_CONTROL` or restarting detection
    /// fails, the port keeps the new [`Self::port_type`] and marks [`Self::is_detection_pending`]
    /// for retry. In `Unattached`, changing between `Sink` and `Drp` updates [`Self::port_type`]
    /// immediately and runs [`Typec::on_unattached`] once `ROLE_CONTROL` succeeds and before
    /// `Look4Connection`, keeping [`Self::port_type`] and setting [`Self::is_detection_pending`]
    /// for retry if either `ROLE_CONTROL` or connection detection fails. During a Sink session the
    /// change is deferred until the port next enters `Unattached`.
    fn set_port_type(
        self: &Arc<Self>,
        port_type: PortType,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        run_command(Arc::clone(self), wake_lease, Action::SetPortType(port_type))
    }

    /// Returns `true` while VBUS sourcing is active, or when a write through
    /// [`PortController::write_vbus_source`] to stop or confirm VBUS sourcing off failed.
    /// [`TypecPort`] keeps this true in `Attached.SRC` and false elsewhere, unless a failed cut
    /// left VBUS on, in which case the port is disabled via [`DisableReason::SourceStuck`] until
    /// [`TypecExt::set_enabled`], alerts, or resets can stop it.
    fn is_vbus_source_enabled(&self) -> bool {
        self.status().vbus_source_enabled
    }

    /// Returns `true` while VCONN sourcing is active or a stop write failed.
    fn is_vconn_enabled(&self) -> bool {
        self.status().vconn_enabled
    }

    /// Handles a VBUS over-current or over-voltage fault (TCPCI `FAULT_STATUS`).
    ///
    /// During `AttachWait.SRC` or `Attached.SRC`, stops sourcing VBUS, runs
    /// [`Typec::on_partner_detached`] if attached, and holds the partner in `AttachWait.SRC` until
    /// its CC terminations change (e.g. it is unplugged), keeping the [`PortType`]. Otherwise only
    /// stops VBUS sourcing if it is still enabled. If VBUS sourcing cannot be stopped, the port
    /// disables itself and returns the error.
    fn handle_vbus_fault(
        self: &Arc<Self>,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        run_command(Arc::clone(self), wake_lease, Action::VbusFault)
    }

    /// Handles a VCONN overcurrent fault (`FAULT_STATUS`): stops VCONN sourcing without tearing
    /// down VBUS or the Type-C connection. Clear the hardware `FAULT_STATUS` interrupt bit after
    /// `handle_vconn_fault` stops VCONN so an active fault does not immediately re-latch. If
    /// stopping VCONN fails while enabled, cuts VBUS, detaches, disables the port via
    /// [`DisableReason::SourceStuck`], and returns `Err`.
    fn handle_vconn_fault(
        self: &Arc<Self>,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        run_command(Arc::clone(self), wake_lease, Action::VconnFault)
    }

    /// Handles the loss of the supply VBUS is sourced from (e.g. a charger withdrawing its boost
    /// regulator).
    ///
    /// `Attached.SRC` shall supply VBUS (R2.5 §4.5.2.2.9.1), so during it this stops sourcing
    /// VBUS, starts discharge, runs [`Typec::on_partner_detached`], and holds the partner in
    /// `AttachWait.SRC` (Inspect `partner_held_reason` `supply_lost`): once the supply is back,
    /// [`TypecExt::retry_source_attach`] re-qualifies it. Elsewhere it only stops VBUS sourcing if
    /// it is still enabled. If VBUS sourcing cannot be stopped, the port disables itself and
    /// returns the error.
    fn handle_source_supply_lost(
        self: &Arc<Self>,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        run_command(Arc::clone(self), wake_lease, Action::SourceSupplyLost)
    }

    /// Disables (`false`) or re-enables (`true`) CC terminations; a no-op if already in that
    /// state unless a prior reset or failed `set_enabled(true)` `ROLE_CONTROL` write left
    /// [`Self::is_role_control_synced`] as `false`, or `enabled` is `true` and
    /// [`Self::is_detection_pending`] is `true` (which [`Self::handle_cc_status`],
    /// [`Self::handle_vbus_change`], and [`Self::set_port_type`] also retry automatically while
    /// unattached), or `enabled` is `false` and VBUS/VCONN sourcing is still stuck on.
    ///
    /// Controllers must override [`PortController::write_role_control`] to accept
    /// [`RoleControl::FORCE_OPEN`]; its default rejects non-`STATIC_RD` writes, failing
    /// `set_enabled(false)` and incrementing `disable_failure_count`.
    ///
    /// Disabling runs in order:
    /// 1. Stops VCONN and VBUS sourcing, clears attached controller state (unless cutting fails),
    ///    and writes [`RoleControl::FORCE_OPEN`] (USB Type-C R2.5 §4.5.2.2.1). On `Err`, non-Source
    ///    sessions keep attach configuration cleared for the rest of that session and otherwise stay
    ///    unchanged (unless stopping sourcing failed), while an active Source session bleeds
    ///    residual VBUS, detaches to stop external Source VBUS, and holds a steady Sink in
    ///    `AttachWait.SRC` (or resets an already-disconnecting Source session to `Unattached`)
    ///    until CC changes or disable succeeds.
    /// 2. Arms `write_vbus_discharge(true)` when tearing down `Attached.SRC` if VBUS sourcing
    ///    stopped, and detaches any attached partner via [`Typec::on_partner_detached`]. If cutting
    ///    sourced VBUS or VCONN failed in step 1, disabling continues with
    ///    [`DisableReason::SourceStuck`] so `Rp` is removed from CC and alerts, resets, or
    ///    repeated `set_enabled` retry cutting it.
    /// 3. Closes the sink path unconditionally via `write_vbus_sink(false)` (retrying once on a
    ///    transient error; if both writes fail, `set_enabled(false)` still finishes
    ///    `on_port_disabled` and returns `Err`, retried by a subsequent `set_enabled(false)` or
    ///    VBUS alert), and retries disarming any stuck discharge in non-Source sessions. Because
    ///    TCPCI `COMMAND.DisableSinkVbus` (`0x44`) also discharges VBUS (TCPCI Rev 2.0 Ver 1.3
    ///    Table 4-27), do not disable a port that powers a battery-less system.
    /// 4. Invokes [`Typec::on_port_disabled`].
    ///
    /// Enabling runs in order:
    /// 1. Cuts any boot-unknown or stuck VBUS/VCONN source, returning `Err` and incrementing
    ///    `enable_failure_count` if cutting fails.
    /// 2. Holds CC open for any remaining `tErrorRecovery` (100ms default, 25ms minimum in Table
    ///    4-34, §4.5.2.2.1) with a non-blocking timer while keeping `is_disabled() == true` so
    ///    disable calls, reset recovery (which refreshes the hold), VBUS/CC alerts, and discharge
    ///    timers execute without waiting behind the hold.
    /// 3. Invokes [`Typec::on_port_enabling`] and restores `ROLE_CONTROL` (staying disabled via
    ///    [`Typec::on_port_disabled`] and leaving [`Self::is_role_control_synced`] as `false` on
    ///    `Err`).
    /// 4. Invokes [`Typec::on_unattached`], starts connection detection, and re-samples
    ///    `CC_STATUS`.
    fn set_enabled(
        self: &Arc<Self>,
        enabled: bool,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        run_command(Arc::clone(self), wake_lease, Action::SetEnabled(enabled))
    }

    /// Retries a Source attach whose VBUS could not be sourced, once the supply is available: a
    /// partner held in `AttachWait.SRC` after the failed attach waits for `vSafe0V` again and then
    /// enters `Attached.SRC` (R2.5 §4.5.2.2.8.2). A partner held by
    /// [`TypecExt::handle_source_supply_lost`] is retried the same way. A no-op unless such a
    /// partner is still held.
    fn retry_source_attach(
        self: &Arc<Self>,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        run_command(Arc::clone(self), wake_lease, Action::RetrySourceAttach)
    }

    /// Recovers from a controller register reset (e.g. TCPCI
    /// `FAULT_STATUS.AllRegistersResetToDefault`):
    /// 1. Stops VCONN and VBUS sourcing and detaches any attached partner (including `Attached.SNK`,
    ///    because the reset cleared power-path and CC register state and may have briefly exposed
    ///    power-on terminations).
    /// 2. Invokes [`Typec::on_port_reset`].
    /// 3. If VCONN or VBUS sourcing is still stuck on an enabled port, self-disables with
    ///    [`RoleControl::FORCE_OPEN`] and [`DisableReason::SourceStuck`]; otherwise recovers
    ///    the disabled or enabled port: when disabled, rewrites [`RoleControl::FORCE_OPEN`]
    ///    (retrying once), closes the sink path (retrying once, returning `Err` if role or sink
    ///    recovery fails), updates VBUS discharge (bleeding residual Source/discharging VBUS or
    ///    disarming so partner VBUS is not clamped), and refreshes the `tErrorRecovery` hold. When
    ///    enabled, updates VBUS discharge first, then either enters `ErrorRecovery`
    ///    (`RoleControl::FORCE_OPEN` for `tErrorRecovery` when
    ///    `TypecConfig::with_reset_error_recovery(true)` is configured) or rewrites the
    ///    [`PortType`]'s `ROLE_CONTROL` directly (retrying once, so fixed-`Rd` and bus-powered
    ///    controllers can recover without dropping CC/VBUS), calls [`Typec::on_unattached`], and
    ///    starts connection detection before re-sampling `CC_STATUS`.
    ///
    /// On a `ROLE_CONTROL` write failure, [`Self::is_role_control_synced`] stays `false` so
    /// [`Self::handle_cc_status`] and [`Self::sample_attachable_role`] refuse CC decoding until
    /// an alert, `set_enabled`, or retried `recover_from_reset` re-synchronizes it.
    fn recover_from_reset(
        self: &Arc<Self>,
        wake_lease: Option<zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send + use<Self>
    where
        Self: Sized,
    {
        run_command(Arc::clone(self), wake_lease, Action::RecoverFromReset)
    }

    /// Returns `true` if the port's CC terminations are currently disabled.
    fn is_disabled(&self) -> bool {
        self.status().is_disabled()
    }

    /// Returns `true` unless [`Self::recover_from_reset`] or [`Self::set_enabled`]`(true)` failed
    /// to write `ROLE_CONTROL` and has not yet been re-synchronized by a subsequent write.
    fn is_role_control_synced(&self) -> bool {
        self.status().role_control_synced
    }

    /// Returns `true` if an `Unattached` `ROLE_CONTROL` write or `Look4Connection` failed and
    /// connection detection is still pending retry, or while an enabled port is awaiting
    /// `ROLE_CONTROL` resynchronization after a failed reset or enable (`!is_role_control_synced()`).
    ///
    /// [`Self::handle_cc_status`], [`Self::handle_vbus_change`], [`Self::set_enabled`]`(true)`,
    /// and [`Self::set_port_type`] retry automatically while unattached, and [`TypecPort`]
    /// schedules bounded exponential-backoff timer retries by default
    /// ([`crate::TypecConfig::with_detection_retry`]; 3 attempts: 250ms, 500ms, 1s). If all
    /// automatic attempts exhaust, `is_detection_pending()` remains `true` until a later alert,
    /// attach, or explicit [`Self::set_enabled`]`(true)` / [`Self::set_port_type`] resolves it.
    fn is_detection_pending(&self) -> bool {
        self.status().detection_pending
    }

    /// Read-only hardware query that samples `CC_STATUS` via [`PortController::read_cc_status`] and
    /// returns the instantaneous attachable [`PowerRole`] without mutating [`TypecPort`] state.
    fn sample_attachable_role(&self) -> impl Future<Output = Result<Option<PowerRole>>> + Send {
        async {
            let status = self.status();
            if status.is_disabled() || !status.role_control_synced {
                return Ok(None);
            }
            let read_res = self.read_cc_status().await;
            let (cc_status, role) = {
                let state = self.typec().state.lock();
                if state.machine.is_disabled() || !state.runner.hw.role_sync.is_role_synced() {
                    return Ok(None);
                }
                let cc_status = read_res?;
                (cc_status, state.machine.attachable_role(cc_status))
            };
            if cc_status.looking4connection {
                debug!(
                    "Type-C port is searching for a connection (Looking4Connection); treating as disconnected"
                );
            }
            Ok(role)
        }
    }

    /// Captures an immutable [`TypecStatus`] of the port's current operational state.
    fn status(&self) -> TypecStatus {
        self.typec().state.lock().status()
    }

    /// Records the port's Type-C state and debounce telemetry properties onto `node`.
    fn record_typec_inspect(&self, node: &fuchsia_inspect::Node) {
        let snapshot = self.typec().state.lock().snapshot();
        crate::inspect::record(&snapshot, node);
    }

    /// Returns `true` if a debounce timer or async operation is currently in flight (always
    /// `true` inside [`Typec`] callbacks).
    fn is_busy(&self) -> bool {
        self.status().busy
    }

    /// Returns the [`DebounceDirection`] of an active attach or disconnect debounce, if any
    /// (`None` during a Sink `tRpValueChange` window, while [`Self::is_busy`] is `true`).
    fn active_debounce_direction(&self) -> Option<DebounceDirection> {
        self.status().active_debounce_direction
    }
}

impl<T: Typec> TypecExt for T {}

/// Test-only extension trait providing deterministic idle synchronization on [`Typec`] ports.
pub trait TypecTestExt: Typec {
    /// Waits for any in-flight debounce timer or async operation on this port to complete
    /// (tracking [`TypecExt::is_busy`], including active `vSafe0V` debounce timers; only
    /// `discharge_timeout` and backoff retry timers do not block it).
    fn wait_for_debounce(self: &Arc<Self>) -> impl Future<Output = ()> + Send + use<Self>
    where
        Self: Sized,
    {
        let this = Arc::clone(self);
        async move {
            loop {
                let rx = this.typec().state.lock().register_idle_waiter();
                let Some(rx) = rx else {
                    break;
                };
                // Sender dropped without sending if the port scope closed while waiting.
                let _ = rx.await;
            }
        }
    }
}

impl<T: Typec> TypecTestExt for T {}
