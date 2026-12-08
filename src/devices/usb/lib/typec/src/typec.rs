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
use crate::port::{DebounceDirection, PortType, TypecPort, TypecState};
use anyhow::Result;
use fidl_next_fuchsia_hardware_usb_connector as fconnector;
use log::debug;
use std::future::Future;
use std::sync::Arc;

/// Hardware operations a port controller performs for [`TypecPort`], in USB Type-C terms.
///
/// [`TypecPort`] drives these methods sequentially on the port actor (plus read-only
/// [`TypecExt::sample_attachable_role`]) without holding the port lock. Implementations should
/// retry transient bus errors internally when their transport requires it.
pub trait PortController: Send + Sync + 'static {
    /// Reads the instantaneous CC line state and returns the decoded [`CcStatus`]. May be called
    /// concurrently with actor turns through [`TypecExt::sample_attachable_role`].
    fn read_cc_status(&self) -> impl Future<Output = Result<CcStatus>> + Send;

    /// Reads whether VBUS is at `vSafe0V` (below 0.8 V).
    fn is_vbus_safe0v(&self) -> impl Future<Output = Result<bool>> + Send;

    /// Reads whether VBUS is present for a Sink: `true` once 5 V Default VBUS (`vSafe5V`) is
    /// detected on rise (`AttachWait.SNK -> Attached.SNK`, USB Type-C R2.5 §4.5.2.2.4.2; e.g.
    /// `> 4.0 V` in TCPCI Rev 2.0 Ver 1.3 Table 4-23) and `false` once VBUS falls below
    /// `vSinkDisconnect` (`0.8 V`–`3.67 V`, R2.5 Table 4-3; `< 3.5 V` in TCPCI) for VBUS-loss
    /// disconnect (`Attached.SNK -> Unattached.SNK`, §4.5.2.2.5.2).
    fn is_vbus_present(&self) -> impl Future<Output = Result<bool>> + Send;

    /// Starts or stops applying a load that discharges VBUS toward `vSafe0V`, returning whether
    /// software-controlled discharge is now armed (`Ok(false)` when disarmed or when the hardware
    /// lacks a controllable discharge load, such as TCPCI `DEVICE_CAPABILITIES_1.ForceDischarge =
    /// 0`).
    ///
    /// On TCPCI, implement with `POWER_CONTROL.ForceDischarge` (non-blocking; does not inhibit
    /// `Look4Connection`) rather than `AutoDischargeDisconnect`. Never arm while sourcing
    /// `vSafe5V`. [`TypecPort`] arms discharge on entering `Unattached` or `AttachWait.SRC` (USB
    /// Type-C R2.5 §4.5.2.2.8.1) with residual VBUS above `vSafe0V` (and when disabling or
    /// reset-recovering from an `Attached.SRC` session with residual VBUS), re-arms on a `vSafe0V`
    /// bounce, and disarms on `AttachWait.SNK`, at attach, on [`TypecExt::recover_from_reset`] when
    /// VBUS may belong to a partner, and once `vSafe0V` is debounced (or on
    /// [`TypecPort::with_discharge_timeout`]). On edge-triggered hardware like TCPCI
    /// `POWER_CONTROL.ForceDischarge` (TCPCI Rev 2.0 Ver 1.3 §4.4.5.4.3, §4.4.18.2),
    /// implementations must always produce a `0 -> 1` edge when `armed = true` (clearing the bit
    /// first if already set). [`TypecPort`] caches the last confirmed state (resynchronized through
    /// [`TypecExt::recover_from_reset`] after a controller register reset), so drivers must not
    /// reset controller power-path registers directly.
    fn write_vbus_discharge(&self, _armed: bool) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }

    /// Presents the CC terminations in `role` (TCPCI `ROLE_CONTROL`).
    ///
    /// [`TypecPort`] writes the `Unattached` sub-state's terminations ([`PortType::role_control`]
    /// for `Unattached.SNK`, [`RoleControl::DRP_RP`] for a DRP's `Unattached.SRC`), commits the
    /// resolved terminations with toggling off upon attach (single-pin `Rd/Open` or `Open/Rd` on
    /// standard Sink attach, `Rd/Rd` on `DebugAccessory.SNK`, `Rp/Rp` on Source; TCPCI Rev 2.0
    /// Ver 1.3 Figure 4-24), and forces terminations open while disabled. Defaults to `Ok(())` only
    /// for [`RoleControl::STATIC_RD`] on fixed-`Rd` Sink hardware, returning an error for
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
    /// [`PortType::Drp`] drivers **must** override this method: the default `Ok(())` no-op is
    /// valid only for fixed-role controllers that present static terminations directly without a
    /// start command, and would leave DRP toggling stopped. [`TypecPort`] calls this (retrying
    /// once on error) on entering `Unattached` after presenting its terminations.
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
    /// [`TypecExt::set_enabled`]`(true)` failed to restore `ROLE_CONTROL` and left the port
    /// disabled.
    EnableFailed,
}

/// Board and product policy a driver implements to integrate [`TypecPort`]: the state container
/// and the callbacks the connection state machine invokes on transitions.
///
/// Callbacks run sequentially on the port actor without holding the port lock and should complete
/// in bounded time so queued transitions and Spec response windows (such as `tSinkAdj`) are not
/// delayed. Sync [`TypecExt`] queries (which already reflect the candidate attachment during
/// [`Self::on_partner_attached`], rolling back to `AttachWait` on `Err`) and
/// [`TypecExt::sample_attachable_role`] are safe inside them; awaiting same-port actor commands
/// (`handle_*`, `sync_initial_state`, `refresh_role_control`, `set_enabled`, `recover_from_reset`)
/// or [`TypecExt::wait_for_debounce`] inside a callback (directly or via another task) deadlocks the
/// actor; spawn an independent task if a follow-up command is needed.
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
    /// re-enable, or reset recovery), so implementations must be idempotent.
    fn on_unattached(&self) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked on transitioning to `Attached.SNK`, `DebugAccessory.SNK` (distinguished via
    /// [`TypecExt::accessory`]), or `Attached.SRC`: after `tCCDebounce`, or immediately for a
    /// Source partner already attached with VBUS during [`TypecExt::sync_initial_state`]. For
    /// [`PowerRole::Sink`], read the initial committed `Rp` advertisement via
    /// [`TypecExt::sink_rp_level`]; later changes arrive via [`Self::on_sink_rp_changed`].
    ///
    /// On `Err`, the port holds the partner in `AttachWait` until its CC terminations change
    /// (including across VBUS power cycles while `Rp` stays asserted) and does not call
    /// [`Self::on_partner_detached`], so retry transient bus errors internally and undo any
    /// partial setup before returning `Err` for an unrecoverable fault. For [`PowerRole::Sink`],
    /// the sink path stays open while partner VBUS remains present (closing once VBUS drops or the
    /// partner detaches), so keep a safe hardware input-current ceiling.
    fn on_partner_attached(
        &self,
        _role: PowerRole,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Invoked when the partner Source changes its `Rp` current advertisement (`Default`,
    /// `Rp1_5A`, `Rp3_0A`) after attaching as a Sink (`Attached.SNK`, or `DebugAccessory.SNK`
    /// whose level comes from its `Rp` pair per USB Type-C R2.5 Table B-2), once the new level has
    /// been debounced for `tRpValueChange` (§4.5.2.3, §4.6.2.1). Read the attach-time level via
    /// [`TypecExt::sink_rp_level`] inside [`Self::on_partner_attached`]; because the new level is
    /// already committed when this runs, handle or retry any current-limit update failure
    /// internally.
    fn on_sink_rp_changed(
        &self,
        _rp: RpValue,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked upon completing disconnect debounce and transitioning out of `Attached.*`.
    fn on_partner_detached(
        &self,
        _wake_lease: Option<&zx::EventPair>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Informational notification invoked in `Unattached` (including while disabled) once an armed
    /// VBUS discharge disarms at `vSafe0V` (after [`TypecPort::with_vsafe0v_debounce`], or when
    /// [`TypecPort::with_discharge_timeout`] samples `vSafe0V`).
    ///
    /// Not invoked when `Unattached` is entered already at `vSafe0V`, when
    /// [`PortController::write_vbus_discharge`] reports `Ok(false)` (unsupported), or when the
    /// discharge timeout stops discharge above `vSafe0V`, so do not gate connection detection solely
    /// on this hook.
    fn on_vsafe0v(&self, _wake_lease: Option<&zx::EventPair>) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Invoked once [`TypecPort`] disables its CC terminations: by
    /// [`TypecExt::set_enabled`]`(false)` ([`DisableReason::Requested`]) and if
    /// [`TypecExt::set_enabled`]`(true)` fails to restore `ROLE_CONTROL`
    /// ([`DisableReason::EnableFailed`]), so the driver can quiesce the rest of the port (e.g.
    /// charger detection and data switches).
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

    /// Invoked by [`TypecExt::recover_from_reset`] once any active partner teardown finishes via
    /// [`Self::on_partner_detached`], **before** [`TypecPort`] updates VBUS discharge, closes a
    /// disabled sink path, or rewrites `ROLE_CONTROL` (even while [`TypecExt::is_disabled`] is
    /// `true`). Drivers should restore cleared controller configuration (fault clears, bus enables,
    /// alert masks) without re-enabling peripherals that [`Self::on_port_disabled`] quiesced.
    fn on_port_reset(
        &self,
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
    /// Waits for any in-flight debounce timer or async operation to complete. Intended for
    /// deterministic synchronization in unit tests rather than production driver control flow.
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

    /// Processes a hardware `CC_STATUS` alert interrupt (first retrying any pending
    /// `ROLE_CONTROL` sync or pending `Unattached` connection detection). Returns `Ok(())` without
    /// queueing if the port is currently `Disabled` and `ROLE_CONTROL` is synchronized (including
    /// while [`Self::set_enabled`]`(true)` is queued or waiting in `tErrorRecovery`).
    ///
    /// Checking `is_disabled() && is_role_control_synced()` outside the actor lock is race-free:
    /// actor commands run strictly sequentially, `enable_port` keeps `is_disabled() == true` across
    /// its non-blocking `tErrorRecovery` hold and re-samples `CC_STATUS` unconditionally once
    /// `ROLE_CONTROL` is restored before `set_enabled(true)` resolves, and when
    /// `!is_role_control_synced()` the alert queues normally so the actor retries rewriting
    /// `ROLE_CONTROL` before reading CC.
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
                state.machine.is_disabled() && state.runner.hw.role_sync.is_role_synced()
            };
            if skip {
                return Ok(());
            }
            run_command(this, wake_lease, Action::CcStatus(CcSampleMode::Alert)).await
        }
    }

    /// Processes a hardware VBUS status change interrupt:
    /// - In `AttachWait.SRC`: qualifies Source attach once VBUS drops to 0 V (`vSafe0V`), or
    ///   debounces `vSafe0V` to disarm residual VBUS discharge while `tCCDebounce` or a hold is
    ///   active.
    /// - In `AttachWait.SNK`: qualifies Sink attach once [`PortController::is_vbus_present`]
    ///   reports VBUS, or closes a held Sink's open sink path once VBUS drops.
    /// - In `Attached.SNK` / `DebugAccessory.SNK`: immediately detaches the port if VBUS falls
    ///   below `vSinkDisconnect` (returning any `CC_STATUS` read error after completing the
    ///   detach).
    /// - In `Unattached` or `Disabled`: closes an open `Unattached` sink path preserved on live
    ///   VBUS once VBUS drops (or retries closing an unconfirmed `Disabled` sink path), retries any
    ///   pending `ROLE_CONTROL` sync or `Unattached` connection detection, disarms VBUS discharge
    ///   if live external VBUS arrives in `Unattached` after VBUS was already below `vVBUSPresent`
    ///   (or after a failed disarm), and if residual VBUS discharge is armed at `vSafe0V`, starts a
    ///   [`TypecPort::with_vsafe0v_debounce`] timer that re-verifies `vSafe0V`, stops VBUS
    ///   discharge, and invokes [`Typec::on_vsafe0v`].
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
    /// bootloader-configured terminations are adopted even if [`Self::refresh_role_control`] was not
    /// called beforehand. Commits `Attached.SNK` / `DebugAccessory.SNK` from `Unattached` or a
    /// pending `AttachWait.SNK` without `tCCDebounce` when a VBUS-supplying Source partner is
    /// present (otherwise debouncing `tCCDebounce`); a Sink partner still gets `tCCDebounce`
    /// (R2.5 §4.5.2.2.8.2); with no partner, presents `Unattached` terminations, runs
    /// [`Typec::on_unattached`], and starts connection detection, returning `Err` if presenting
    /// `Unattached` `ROLE_CONTROL` or starting detection fails. Callers should use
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
        self.typec().state.lock().machine.typec_state()
    }

    /// Returns `true` if the port is attached (`Attached.SNK`, `DebugAccessory.SNK`, or
    /// `Attached.SRC`), including an in-flight [`Typec::on_partner_attached`] candidate (rolling
    /// back to `AttachWait` on `Err`).
    fn is_connected(&self) -> bool {
        self.typec_state().is_attached()
    }

    /// Returns the attached [`PowerRole`] if currently in `Attached.SNK`, `DebugAccessory.SNK`, or
    /// `Attached.SRC`.
    fn attached_power_role(&self) -> Option<PowerRole> {
        self.typec_state().power_role()
    }

    /// Resolves the Type-C cable plug [`fconnector::Orientation`], or `None` when unattached,
    /// disabled, or unoriented.
    fn orientation(&self) -> Option<fconnector::Orientation> {
        self.typec().state.lock().machine.orientation()
    }

    /// Returns the active [`Accessory`] mode, or `None` when disabled or not in accessory mode.
    fn accessory(&self) -> Option<Accessory> {
        self.typec().state.lock().machine.accessory()
    }

    /// Returns the `Rp` level the attached Source advertises, as last reported through
    /// [`Typec::on_sink_rp_changed`] or committed at attach; `None` unless attached as a Sink.
    fn sink_rp_level(&self) -> Option<RpValue> {
        self.typec().state.lock().machine.sink_rp_level()
    }

    /// Returns the most recent [`CcStatus`] sample processed by the state machine (`Open` while
    /// disabled).
    fn cc_status(&self) -> CcStatus {
        self.typec().state.lock().machine.visible_cc_status()
    }

    /// Returns the TCPCI [`RoleControl`] [`TypecPort`] last wrote or read (through
    /// [`Self::refresh_role_control`] or a state transition), or `None` before the first write or
    /// read or after a controller register reset (when Inspect `role_control` reports `"unknown"`).
    fn role_control(&self) -> Option<RoleControl> {
        self.typec().state.lock().runner.hw.role_control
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
        self.typec().state.lock().runner.hw.vbus_discharge.is_enabled()
    }

    /// Returns the configured [`PortType`].
    fn port_type(&self) -> PortType {
        self.typec().state.lock().machine.port_type
    }

    /// Disables (`false`) or re-enables (`true`) CC terminations; a no-op if already in that
    /// state unless a prior reset or failed `set_enabled(true)` `ROLE_CONTROL` write left
    /// [`Self::is_role_control_synced`] as `false`, or `enabled` is `true` and
    /// [`Self::is_detection_pending`] is `true` (which [`Self::handle_cc_status`] and
    /// [`Self::handle_vbus_change`] also retry automatically while unattached).
    ///
    /// Controllers must override [`PortController::write_role_control`] to accept
    /// [`RoleControl::FORCE_OPEN`]; its default rejects non-`STATIC_RD` writes, failing
    /// `set_enabled(false)` and incrementing `disable_failure_count`.
    ///
    /// Disabling runs in order:
    /// 1. Writes [`RoleControl::FORCE_OPEN`] first (USB Type-C R2.5 §4.5.2.2.1). On `Err`,
    ///    non-Source states stay unchanged, while an active Source session detaches and holds a
    ///    steady Sink in `AttachWait.SRC` (or resets an already-disconnecting Source session to
    ///    `Unattached`) so `Rp` still on CC cannot re-source VBUS until CC changes or disable
    ///    succeeds.
    /// 2. Detaches any attached partner via [`Typec::on_partner_detached`].
    /// 3. Closes the sink path unconditionally via `write_vbus_sink(false)` (retrying once on a
    ///    transient error; if both writes fail, `set_enabled(false)` still finishes
    ///    `on_port_disabled` and returns `Err`, retried by a subsequent `set_enabled(false)` or
    ///    VBUS alert), then arms `write_vbus_discharge(true)` when tearing down an `Attached.SRC`
    ///    session (or retries disarming a stuck discharge in non-Source sessions). Because TCPCI
    ///    `COMMAND.DisableSinkVbus` (`0x44`) also discharges VBUS (Table 4-27), do not disable a
    ///    port that powers a battery-less system.
    /// 4. Invokes [`Typec::on_port_disabled`].
    ///
    /// Enabling runs in order:
    /// 1. Holds CC open for any remaining `tErrorRecovery` (100ms default, 25ms minimum in Table
    ///    4-34, §4.5.2.2.1) using a non-blocking hold timer while keeping `is_disabled() == true`
    ///    and freeing the actor so [`Self::set_enabled`]`(false)` (which fails the pending enable),
    ///    [`Self::recover_from_reset`] (which refreshes the hold), VBUS alerts, and discharge timers
    ///    run immediately. [`Self::handle_cc_status`] drops immediately when synced.
    /// 2. Invokes [`Typec::on_port_enabling`].
    /// 3. Restores the [`PortType`]'s `ROLE_CONTROL` (staying disabled via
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

    /// Recovers from a controller register reset (e.g. TCPCI
    /// `FAULT_STATUS.AllRegistersResetToDefault`):
    /// 1. Detaches any attached partner (including `Attached.SNK`, because the reset cleared
    ///    power-path and CC register state and may have briefly exposed power-on terminations).
    /// 2. Invokes [`Typec::on_port_reset`].
    /// 3. When disabled, rewrites [`RoleControl::FORCE_OPEN`] (retrying once), closes the sink
    ///    path (retrying once, returning `Err` if role or sink recovery fails), updates VBUS
    ///    discharge (bleeding residual Source/discharging VBUS or disarming so partner VBUS is
    ///    not clamped), and refreshes the `tErrorRecovery` hold.
    /// 4. When enabled, updates VBUS discharge first, then rewrites the [`PortType`]'s
    ///    `ROLE_CONTROL` directly (retrying once, rather than forcing `FORCE_OPEN` +
    ///    `tErrorRecovery`, so fixed-`Rd` controllers can still recover; callers wanting a
    ///    `tErrorRecovery` detach can call `set_enabled(false)` then `set_enabled(true)`), calls
    ///    [`Typec::on_unattached`], and starts connection detection before re-sampling
    ///    `CC_STATUS`.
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
        self.typec().state.lock().machine.is_disabled()
    }

    /// Returns `true` unless [`Self::recover_from_reset`] or [`Self::set_enabled`]`(true)` failed
    /// to write `ROLE_CONTROL` and has not yet been re-synchronized by a subsequent write.
    fn is_role_control_synced(&self) -> bool {
        self.typec().state.lock().runner.hw.role_sync.is_role_synced()
    }

    /// Returns `true` if an `Unattached` `ROLE_CONTROL` write or `Look4Connection` failed and
    /// connection detection is still pending retry, or while an enabled port is awaiting
    /// `ROLE_CONTROL` resynchronization after a failed reset or enable (`!is_role_control_synced()`).
    ///
    /// [`Self::handle_cc_status`], [`Self::handle_vbus_change`], and [`Self::set_enabled`]`(true)`
    /// retry automatically while unattached, and [`TypecPort`] schedules bounded exponential-backoff
    /// timer retries by default ([`crate::TypecPort::with_detection_retry`]; 3 attempts: 250ms,
    /// 500ms, 1s). If all automatic attempts exhaust, `is_detection_pending()` remains `true` until
    /// a later alert, attach, or explicit [`Self::set_enabled`]`(true)` resolves it.
    fn is_detection_pending(&self) -> bool {
        self.typec().state.lock().is_detection_pending()
    }

    /// Read-only hardware query that samples `CC_STATUS` via [`PortController::read_cc_status`] and
    /// returns the instantaneous attachable [`PowerRole`] without mutating [`TypecPort`] state.
    fn sample_attachable_role(&self) -> impl Future<Output = Result<Option<PowerRole>>> + Send {
        async {
            if self.is_disabled() || !self.is_role_control_synced() {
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

    /// Records the port's Type-C state and debounce telemetry properties onto `node`.
    fn record_typec_inspect(&self, node: &fuchsia_inspect::Node) {
        crate::inspect::record(self.typec(), node);
    }

    /// Returns `true` if a debounce timer or async operation is currently in flight.
    fn is_busy(&self) -> bool {
        self.typec().state.lock().is_busy()
    }

    /// Returns the [`DebounceDirection`] of an active attach or disconnect debounce, if any
    /// (`None` during a Sink `tRpValueChange` window, while [`Self::is_busy`] is `true`).
    fn active_debounce_direction(&self) -> Option<DebounceDirection> {
        self.typec().state.lock().active_direction()
    }
}

impl<T: Typec> TypecExt for T {}
