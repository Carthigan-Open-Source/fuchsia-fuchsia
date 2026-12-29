// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! UFS device, link, and PHY power state machine ([`PowerControl`] transitions) and the background
//! [`PowerWorker`] that serializes system suspend and resume commands with the runtime idle
//! transitions.
//!
//! The power state lives in `RequestList`, under the same lock that client IO submission takes.
//! [`PowerControl::lock`] hands out a [`PowerGuard`], the exclusive right to read a stable power
//! state or run a transition. [`PowerWorker`] runs every transition while holding that guard, so
//! transitions never overlap.
//!
//! Each transition carries its numbered step list on its method comment:
//!
//! - `Active -> LinkIdle`: [`PowerGuard::enter_link_idle`].
//! - `LinkIdle -> Active`: [`PowerGuard::exit_link_idle`] (via [`PowerGuard::resume`]).
//! - `Active / LinkIdle -> RuntimeSleep`: [`PowerGuard::enter_runtime_sleep`].
//! - `RuntimeSleep -> Active`: [`PowerGuard::resume`] -> [`PowerGuard::exit_sleep`] +
//!   [`PowerGuard::finish_resume`].
//! - `Active / LinkIdle / RuntimeSleep -> SystemSleep`: [`PowerGuard::suspend`] ->
//!   [`PowerGuard::enter_suspend`] -> [`PowerGuard::enter_sleep`] (or state update from
//!   `RuntimeSleep`).
//! - `Active / LinkIdle / RuntimeSleep -> PowerDown`: [`PowerGuard::suspend`] ->
//!   [`PowerGuard::enter_suspend`] -> [`PowerGuard::enter_power_down`].
//! - System resume (dark-wake arming): [`PowerGuard::arm_demand_wake`] switches `Admission::Wait`
//!   to `Admission::RequestWake` without waking hardware; a dark-wake re-suspend switches back via
//!   [`PowerGuard::suspend`].
//! - `SystemSleep -> Active` (demand wake after system resume): [`PowerGuard::resume`] ->
//!   [`PowerGuard::exit_sleep`] + [`PowerGuard::finish_resume`].
//! - `PowerDown -> Active` (demand wake after system resume), and reset after a failed
//!   transition: [`PowerGuard::resume`] -> [`PowerGuard::reset_hardware`] +
//!   [`PowerGuard::finish_resume`].
//!
//! Failures: transitions do not try to undo individual steps. Suspend waits without a timeout
//! for in-flight transfers to drain, because a data request cannot be aborted while the
//! controller owns its DMA buffers; driver teardown can still abandon that wait before hardware is
//! touched, leaving the driver `Active`. Any other suspend failure (including a cache flush
//! failure) stops the transition where it is, keeps client IO paused, and marks the hardware as
//! needing a reset on the next demand wake. A failed `LinkIdle` entry disables `LinkIdle` and
//! rolls back in place to `Active` (resetting via [`PowerGuard::resume`] only if rollback fails).
//! A failed `RuntimeSleep` entry disables `RuntimeSleep` and resets immediately, while a deferral
//! query error or a `CheckCondition` or `Busy` cache flush error before sleep leaves runtime sleep
//! enabled, reopens client IO, and returns `Active`. If a hardware reset is needed while any
//! regular LU may hold unflushed cached writes, or if reset still fails after
//! [`HARDWARE_RESET_ATTEMPTS`] attempts, resume panics so the system reboots rather than losing
//! cached writes or hanging client IO.

use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::pin;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::Ordering;

use fidl_fuchsia_hardware_ufs as fufs;
use fidl_fuchsia_hardware_ufs_phy as fufs_phy;
use fuchsia_async as fasync;
use fuchsia_inspect::{NumericProperty, Property};
use futures::future::{Either, select};
use futures::lock::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};
use log::{Level, debug, error, info, warn};
use mmio::{Mmio, ReadableRegister};

use crate::UfsError;
use crate::constants::{
    HARDWARE_RESET_ATTEMPTS, HIBERNATE_TIMEOUT, HIGHEST_ACTIVE_ICC_LEVEL, POWER_STEP_STALL_REPEAT,
    POWER_STEP_STALL_WARN, UFS_DEVICE_WLUN,
};
use crate::controller::{RegisterAccess, UfsController};
use crate::device_manager::{ConnectedLanes, DeviceManager, DiscoveredUnit, UfsPowerMode};
use crate::inspect::{LinkState, record_elapsed_us};
use crate::query::{Attribute, Flag};
use crate::registers::HostControllerIdentificationReg;
use crate::scsi::{ScsiOpcode, StartStopPowerCondition};
use crate::transfer_request_processor::TransferRequestProcessor;

/// Mutually exclusive device, link, and PHY power state managed by [`PowerControl`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerState {
    /// Device active, link active or in hardware auto-hibernate, client IO open.
    Active,
    /// PHY clock-gated after auto-hibernate while controller and device stay active.
    LinkIdle,
    /// Runtime device sleep and link hibernate; incoming client IO requests a wake.
    RuntimeSleep,
    /// System suspend in device sleep (`PowerDown` unsupported); client IO waits while suspended
    /// and wakes on demand after resume.
    SystemSleep,
    /// System suspend with controller and rails off; client IO waits while suspended and wakes on
    /// demand after resume.
    PowerDown,
}

impl PowerState {
    /// Returns the device power mode, the `START STOP UNIT` power condition, and the link state
    /// that this state puts the hardware in.
    pub fn device_and_link_states(self) -> (UfsPowerMode, StartStopPowerCondition, LinkState) {
        use StartStopPowerCondition as Condition;
        match self {
            Self::Active => (UfsPowerMode::Active, Condition::Active, LinkState::Active),
            Self::LinkIdle => (UfsPowerMode::Active, Condition::Active, LinkState::Hibernate),
            Self::RuntimeSleep | Self::SystemSleep => {
                (UfsPowerMode::Sleep, Condition::Sleep, LinkState::Hibernate)
            }
            Self::PowerDown => (UfsPowerMode::PowerDown, Condition::PowerDown, LinkState::Off),
        }
    }
}

/// Client IO admission policy carried in [`DevicePowerState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Hardware is active; client IO proceeds immediately.
    Allow,
    /// Hardware is in runtime low power or armed after system resume; client IO parks and
    /// `PowerWorker` wakes it via [`PowerGuard::resume`].
    RequestWake,
    /// System suspend; client IO parks until the next resume.
    Wait,
}
/// The driver's power state, stored in `RequestList`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DevicePowerState {
    pub mode: PowerState,
    pub admission: Admission,
    /// Set when a transition failed part way and left the hardware in an unknown state.
    ///
    /// The failed steps are not undone: client requests stay parked until the next wake or resume
    /// resets the hardware from scratch.
    pub needs_reset: bool,
}

impl DevicePowerState {
    pub const ACTIVE: Self =
        Self { mode: PowerState::Active, admission: Admission::Allow, needs_reset: false };

    /// Returns the settled [`DevicePowerState`] for `mode` and `needs_reset`.
    ///
    /// Armed dark-wake states (`PowerState::SystemSleep | PowerState::PowerDown` with
    /// `Admission::RequestWake`) are not settled states and exist only until the next wake or
    /// suspend.
    fn settled(mode: PowerState, needs_reset: bool) -> Self {
        let admission = if needs_reset {
            Admission::Wait
        } else {
            match mode {
                PowerState::Active => Admission::Allow,
                PowerState::LinkIdle | PowerState::RuntimeSleep => Admission::RequestWake,
                PowerState::SystemSleep | PowerState::PowerDown => Admission::Wait,
            }
        };
        Self { mode, admission, needs_reset }
    }

    pub fn allows_client_io(self) -> bool {
        self.admission == Admission::Allow
    }

    /// Returns whether client IO is parked specifically for system suspend (as opposed to runtime
    /// `needs_reset` recovery or armed dark wake).
    pub fn is_system_suspended(self) -> bool {
        self.admission == Admission::Wait
            && matches!(self.mode, PowerState::SystemSleep | PowerState::PowerDown)
    }
}

/// Whether the PHY driver supports a requested [`fufs_phy::PowerState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhySupport {
    Supported,
    Unsupported,
}

/// Returns whether a hardware reset can fix a failed bring-up or resume attempt.
///
/// A reset cannot fix `InvalidParameter`, `InvalidSlot`, or a PHY error with status `PEER_CLOSED`,
/// `CANCELED`, `INVALID_ARGS`, or `NOT_SUPPORTED`, so these are unrecoverable. A closed PHY channel
/// reports `PEER_CLOSED`; a `PEER_CLOSED` or `CANCELED` status in a PHY reply is treated the same
/// way.
///
/// `PhyError(BAD_STATE)` is recoverable because a controller reset and a new `UfsPhy.Init` (plus
/// the `Active` vote after a failed `Init`) can clear a PHY state mismatch. `CheckCondition` and
/// `Busy` are recoverable because a reset can clear the device state that caused them.
fn is_recoverable_error(err: UfsError) -> bool {
    match err {
        UfsError::Timeout
        | UfsError::UicError { .. }
        | UfsError::PowerModeError { .. }
        | UfsError::IoError
        | UfsError::CheckCondition
        | UfsError::Busy => true,
        UfsError::PhyError(status) => !matches!(
            status,
            zx::Status::PEER_CLOSED
                | zx::Status::CANCELED
                | zx::Status::INVALID_ARGS
                | zx::Status::NOT_SUPPORTED
        ),
        UfsError::InvalidParameter | UfsError::InvalidSlot(_) | UfsError::NotSupported => false,
    }
}

fn with_step<T>(
    step: &'static str,
    result: Result<T, UfsError>,
) -> Result<T, (&'static str, UfsError)> {
    result.map_err(|err| (step, err))
}

/// Platform-specific hooks invoked around power transitions.
pub trait PowerHooks: Send + Sync {
    /// Initializes the PHY after the host controller is enabled and before link startup.
    fn init_phy(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
        async { Ok(()) }
    }

    /// Drops the bus bandwidth vote after the PHY leaves `Active`.
    fn drop_bus_bandwidth(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
        async { Ok(()) }
    }

    /// Restores the bus bandwidth vote before the PHY returns to `Active`.
    fn restore_bus_bandwidth(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
        async { Ok(()) }
    }
}

#[cfg(test)]
impl PowerHooks for () {}

fn is_valid_transition(prev: PowerState, next: PowerState) -> bool {
    !matches!(
        (prev, next),
        (
            PowerState::RuntimeSleep | PowerState::SystemSleep | PowerState::PowerDown,
            PowerState::LinkIdle,
        ) | (PowerState::SystemSleep | PowerState::PowerDown, PowerState::RuntimeSleep)
            | (PowerState::SystemSleep, PowerState::PowerDown)
            | (PowerState::PowerDown, PowerState::SystemSleep)
    )
}

fn log_transition(
    from: PowerState,
    to: PowerState,
    start: zx::MonotonicInstant,
    res: &Result<(), UfsError>,
) {
    let elapsed_us =
        u64::try_from((zx::MonotonicInstant::get() - start).into_micros()).unwrap_or(0);
    match res {
        Ok(()) => debug!(from:?, to:?, elapsed_us; "Power transition complete"),
        Err(err) => error!(from:?, to:?, elapsed_us, err:%; "Power transition failed"),
    }
}

/// Inspect `power_step` value when no external power transition step is pending.
pub const POWER_STEP_IDLE: &str = "idle";

/// Label for an untimed cross-driver call awaited while holding [`PowerControl`].
///
/// Includes inline-crypto keyslot requests because holding [`PowerControl`] blocks subsequent
/// power transitions, so tagging them exposes a hung backend in Inspect `power_step` and stall
/// warnings without introducing a separate mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerStep {
    BusRestore,
    BusDrop,
    PhyActive,
    PhyLinkIdle,
    PhyHibernateSleep,
    PhyPowerDown,
    PhyInit,
    PhyPrePowerModeChange,
    ProgramKeySlot,
    EvictKeySlot,
    RestoreKeys,
}

impl PowerStep {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BusRestore => "bus_restore",
            Self::BusDrop => "bus_drop",
            Self::PhyActive => "phy_active",
            Self::PhyLinkIdle => "phy_link_idle",
            Self::PhyHibernateSleep => "phy_hibernate_sleep",
            Self::PhyPowerDown => "phy_power_down",
            Self::PhyInit => "phy_init",
            Self::PhyPrePowerModeChange => "phy_pre_power_mode_change",
            Self::ProgramKeySlot => "program_key_slot",
            Self::EvictKeySlot => "evict_key_slot",
            Self::RestoreKeys => "restore_keys",
        }
    }
}

impl DeviceManager {
    fn can_power_down(&self) -> bool {
        self.power_down_supported
    }

    /// Awaits an external power step without a timeout, warning at [`POWER_STEP_STALL_WARN`] and
    /// every [`POWER_STEP_STALL_REPEAT`] while keeping Inspect `power_step` updated.
    ///
    /// There is no timeout: a timeout would lead to a hardware reset that makes the same calls. The
    /// warning and `power_step` name the stalled call in logs and snapshots.
    pub async fn run_power_step<F: Future>(&self, step: PowerStep, fut: F) -> F::Output {
        struct IdleOnDrop<'a>(&'a fuchsia_inspect::StringProperty);
        impl Drop for IdleOnDrop<'_> {
            fn drop(&mut self) {
                self.0.set(POWER_STEP_IDLE);
            }
        }
        let prop = &self.inspect().power_step;
        prop.set(step.as_str());
        let _reset = IdleOnDrop(prop);
        let start = fasync::MonotonicInstant::now();
        let mut fut = pin!(fut);
        let mut delay = POWER_STEP_STALL_WARN;
        loop {
            match select(fut.as_mut(), pin!(fasync::Timer::new(delay))).await {
                Either::Left((out, _)) => return out,
                Either::Right(((), _)) => {
                    let waited_s = (fasync::MonotonicInstant::now() - start).into_seconds();
                    warn!(step = step.as_str(), waited_s; "External power step stalled");
                    #[cfg(test)]
                    self.power_step_stall_warning_count.fetch_add(1, Ordering::Relaxed);
                    delay = POWER_STEP_STALL_REPEAT;
                }
            }
        }
    }
}

struct PowerInner<H> {
    manager: DeviceManager,
    hooks: H,
}

/// Guarantees serialized power transitions and power-state access via [`Self::lock`] across the
/// device manager, processor, PHY, and hooks (only bring-up, the power worker, and `stop()` take
/// the lock). Created once at driver bring-up. Dropping it releases the shared driver references.
pub struct PowerControl<M: Mmio, H: PowerHooks> {
    inner: AsyncMutex<PowerInner<H>>,
    pub processor: Arc<TransferRequestProcessor<M>>,
    phy: Option<fufs_phy::UfsPhyProxy>,
}

impl<M: Mmio, H: PowerHooks> PowerControl<M, H> {
    pub fn new(
        manager: DeviceManager,
        processor: Arc<TransferRequestProcessor<M>>,
        phy: Option<fufs_phy::UfsPhyProxy>,
        hooks: H,
    ) -> Self {
        Self { inner: AsyncMutex::new(PowerInner { manager, hooks }), processor, phy }
    }

    pub async fn lock(&self) -> PowerGuard<'_, M, H> {
        PowerGuard {
            inner: self.inner.lock().await,
            processor: &self.processor,
            phy: self.phy.as_ref(),
        }
    }

    /// Acquires [`PowerControl`] in [`PowerState::Active`] with client IO admission open.
    ///
    /// Used by inline encryption updates to wake a suspended controller without holding a client
    /// transaction guard across [`Self::lock`], which would deadlock [`PowerGuard::suspend`].
    ///
    /// 1. Wait for open admission via [`TransferRequestProcessor::wait_for_io_admission`].
    /// 2. Lock `PowerControl`.
    /// 3. Confirm the processor is open, `Active`, and admitting client IO; else drop and retry.
    ///
    /// # Errors
    ///
    /// Returns [`UfsError::IoError`] if the processor closes or stops while waiting.
    pub async fn acquire_active(&self) -> Result<PowerGuard<'_, M, H>, UfsError> {
        loop {
            self.processor.wait_for_io_admission().await?;
            let guard = self.lock().await;
            let state = {
                let reqs = guard.processor.requests();
                reqs.check_open()?;
                reqs.power()
            };
            if state.mode == PowerState::Active && state.allows_client_io() {
                return Ok(guard);
            }
        }
    }
}

/// Guarantees exclusive ownership to run a power transition, rely on a power-state snapshot, or
/// access [`DeviceManager`] through `DerefMut` without overlapping writes. Created by
/// [`PowerControl::lock`]. Dropping it releases the async power mutex so another transition or
/// teardown check can run.
pub struct PowerGuard<'a, M: Mmio, H: PowerHooks> {
    inner: AsyncMutexGuard<'a, PowerInner<H>>,
    pub processor: &'a TransferRequestProcessor<M>,
    phy: Option<&'a fufs_phy::UfsPhyProxy>,
}

impl<M: Mmio, H: PowerHooks> Deref for PowerGuard<'_, M, H> {
    type Target = DeviceManager;

    fn deref(&self) -> &Self::Target {
        &self.inner.manager
    }
}

impl<M: Mmio, H: PowerHooks> DerefMut for PowerGuard<'_, M, H> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner.manager
    }
}

/// Guarantees client IO admission is held at `admission` (`Wait` or `RequestWake`) while
/// held (`PowerGuard::resume` and `exit_link_idle` must not be called through [`DerefMut`]).
/// Created by [`PowerGuard::pause_client_io`]. Dropping it takes the synchronous `request_list`
/// lock to restore settled admission for the recorded power state, which is safe because
/// `IoGuard` lives only on the serialized power-transition path.
struct IoGuard<'g, 'a, M: Mmio, H: PowerHooks> {
    guard: &'g mut PowerGuard<'a, M, H>,
    admission: Admission,
}

impl<'a, M: Mmio, H: PowerHooks> Deref for IoGuard<'_, 'a, M, H> {
    type Target = PowerGuard<'a, M, H>;

    fn deref(&self) -> &Self::Target {
        self.guard
    }
}

impl<'a, M: Mmio, H: PowerHooks> DerefMut for IoGuard<'_, 'a, M, H> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard
    }
}

impl<M: Mmio, H: PowerHooks> Drop for IoGuard<'_, '_, M, H> {
    fn drop(&mut self) {
        if self.guard.processor.is_stop_requested() {
            // Keep parked clients gated during teardown until `close_submissions()` fails them,
            // rather than reopening admission while a stuck slot is still active.
            self.guard.update_power(|cur| DevicePowerState { admission: Admission::Wait, ..cur });
            return;
        }
        self.guard.update_power(|cur| DevicePowerState::settled(cur.mode, cur.needs_reset));
    }
}

impl<M: Mmio, H: PowerHooks> IoGuard<'_, '_, M, H> {
    /// Returns whether every slot is free, no client transaction or slot waiter is live, and no
    /// client is parked on client IO admission requesting a runtime wake.
    fn is_idle(&self) -> bool {
        let reqs = self.guard.processor.requests();
        reqs.is_idle() && !reqs.needs_wake()
    }

    fn is_parked_and_idle(&self) -> bool {
        self.is_idle() && self.guard.is_link_in_auto_hibernate()
    }

    /// Waits until all in-flight client transfers and transactions finish, or returns `IoError` if
    /// driver teardown interrupts the wait.
    async fn drain(&self) -> Result<(), UfsError> {
        self.guard.processor.wait_for_inflight_drain().await
    }

    /// Sends `SYNCHRONIZE CACHE (10)` (UFS 4.0 section 11.3.24) on `ADMIN_SLOT` to every regular LU
    /// that may hold unflushed writes. Runs before `START STOP UNIT`, while this guard keeps
    /// client IO paused and no client request is in flight.
    ///
    /// Sends nothing when all LUs are clean. Advances `clean_gen` for an LU only after
    /// `send_admin_scsi_command` returns `Ok(())`, which means `GOOD` SCSI status.
    ///
    /// Returns `Ok(true)` once every dirty LU is flushed. With `abort_on_activity`, stops before
    /// the next LU when client IO is waiting and returns `Ok(false)`, so a demand wake does not
    /// wait for flushes that the caller is about to abandon. The remaining LUs are then still
    /// dirty and the caller must not enter a low-power state.
    async fn flush_dirty_volatile_cache(
        &mut self,
        abort_on_activity: bool,
    ) -> Result<bool, UfsError> {
        let mut dirty_mask = self.guard.processor.requests().dirty_volatile_cache_mask();
        let cdb = ScsiOpcode::build_synchronize_cache_10_cdb();
        while dirty_mask != 0 {
            if abort_on_activity && !self.is_idle() {
                return Ok(false);
            }
            let lun = dirty_mask.trailing_zeros() as u8;
            dirty_mask &= dirty_mask - 1;
            let start_gen = self.guard.processor.requests().dirty_gen(lun);
            let res = if self.is_admin_slot_timed_out() {
                Err(UfsError::Timeout)
            } else {
                self.guard.processor.send_admin_scsi_command(lun, cdb).await
            };
            if let Err(err) = res {
                error!(lun, err:%; "Failed to flush the volatile write cache");
                self.inspect().cache_flush_failures.add(1);
                return Err(err);
            }
            // Client IO is paused under this guard, so no write is sent after `start_gen` is
            // read. `Ok(())` means the flush completed with `GOOD` status, so it covers every
            // write counted up to `start_gen` on `lun`.
            self.advance_clean_gen(lun, start_gen);
        }
        Ok(true)
    }

    /// Records `mode` and `needs_reset` while keeping client IO admission closed until this guard
    /// drops.
    fn set_state(&mut self, mode: PowerState, needs_reset: bool) {
        self.guard.record_state(DevicePowerState { mode, admission: self.admission, needs_reset });
    }
}

impl<'a, M: Mmio, H: PowerHooks> PowerGuard<'a, M, H> {
    pub fn hooks(&self) -> &H {
        &self.inner.hooks
    }

    #[cfg(test)]
    pub fn hooks_mut(&mut self) -> &mut H {
        &mut self.inner.hooks
    }

    pub fn processor(&self) -> &'a TransferRequestProcessor<M> {
        self.processor
    }

    pub fn controller(&self) -> &'a UfsController<M> {
        self.processor.controller()
    }

    async fn drop_bus_bandwidth(&mut self) -> Result<(), UfsError> {
        let inner = &mut *self.inner;
        inner.manager.run_power_step(PowerStep::BusDrop, inner.hooks.drop_bus_bandwidth()).await
    }

    pub async fn restore_bus_bandwidth(&mut self) -> Result<(), UfsError> {
        let inner = &mut *self.inner;
        inner
            .manager
            .run_power_step(PowerStep::BusRestore, inner.hooks.restore_bus_bandwidth())
            .await
    }

    async fn init_phy(&mut self) -> Result<(), UfsError> {
        let inner = &mut *self.inner;
        inner.manager.run_power_step(PowerStep::PhyInit, inner.hooks.init_phy()).await
    }

    pub fn power(&self) -> DevicePowerState {
        self.processor.requests().power()
    }

    /// Configures hardware auto-hibernate and records `auto_hibernate_timer_us` (`0` when
    /// disabled or unsupported by `CAP.AUTOH8`, so [`Self::link_idle_available`] stays false
    /// without reading `AHIT`, which sleep clears).
    pub fn configure_auto_hibernate(&mut self, timer_us: u32) -> bool {
        let enabled = self.processor.controller().configure_auto_hibernate(timer_us);
        self.auto_hibernate_timer_us = if enabled { timer_us } else { 0 };
        enabled
    }

    /// Whether `LinkIdle` is available for this boot (`phy` present, not latched disabled, and
    /// auto-hibernate configured).
    pub fn link_idle_available(&self) -> bool {
        self.phy.is_some() && !self.link_idle_disabled() && self.auto_hibernate_timer_us != 0
    }

    /// Whether `RuntimeSleep` is available for this boot (not latched disabled).
    pub fn runtime_sleep_available(&self) -> bool {
        !self.runtime_sleep_disabled()
    }

    /// Records the settled [`DevicePowerState`] and updates power-state Inspect properties.
    pub fn set_state(&mut self, mode: PowerState, needs_reset: bool) {
        self.record_state(DevicePowerState::settled(mode, needs_reset));
    }

    fn record_state(&mut self, state: DevicePowerState) {
        self.inner.manager.sync_power_inspect(state.mode);
        self.inspect().needs_reset.set(state.needs_reset);
        let prev = self.update_power(|_| state).mode;
        debug_assert!(
            is_valid_transition(prev, state.mode),
            "invalid power state transition: {prev:?} -> {:?}",
            state.mode
        );
    }

    /// Pauses client IO admission with `admission` and returns an [`IoGuard`] that restores
    /// settled admission on drop.
    fn pause_client_io(&mut self, admission: Admission) -> IoGuard<'_, 'a, M, H> {
        debug_assert_ne!(admission, Admission::Allow);
        self.update_power(|cur| {
            debug_assert!(
                matches!(
                    cur.mode,
                    PowerState::Active | PowerState::LinkIdle | PowerState::RuntimeSleep
                ),
                "pause_client_io called in unexpected power mode {:?}",
                cur.mode
            );
            DevicePowerState { admission, ..cur }
        });
        IoGuard { guard: self, admission }
    }

    /// Arms demand-wake admission during system resume so suspended hardware stays powered down
    /// until client IO arrives.
    ///
    /// A system wake that never reads the disk can then return to suspend without cycling the link
    /// or the power rails. Parked requests switch from [`Admission::Wait`] to
    /// [`Admission::RequestWake`], and the first one triggers [`Self::resume`]. `needs_reset` is
    /// kept, so a suspend before any request still resets at the next wake.
    ///
    /// Returns whether admission was switched, so the caller can time the wait for the first IO.
    pub fn arm_demand_wake(&mut self) -> bool {
        let mut armed = false;
        self.update_power(|cur| {
            if cur.is_system_suspended() {
                armed = true;
                DevicePowerState { admission: Admission::RequestWake, ..cur }
            } else {
                cur
            }
        });
        armed
    }

    /// Requests a power state on the attached PHY, if any, and counts failures in
    /// `link_vote_error_count`.
    ///
    /// Succeeds as [`PhySupport::Supported`] when no PHY is present, and as
    /// [`PhySupport::Unsupported`] when the PHY reports `NOT_SUPPORTED` / `UnsupportedMethod`.
    pub async fn set_phy_power_state(
        &self,
        state: fufs_phy::PowerState,
        step: PowerStep,
    ) -> Result<PhySupport, UfsError> {
        let Some(phy) = self.phy else {
            return Ok(PhySupport::Supported);
        };
        match crate::map_phy_result(
            self.inner.manager.run_power_step(step, phy.set_power_state(state)).await,
        ) {
            Ok(()) => Ok(PhySupport::Supported),
            Err(UfsError::PhyError(zx::Status::NOT_SUPPORTED)) => Ok(PhySupport::Unsupported),
            Err(err) => {
                warn!(target_state:? = state, err:%; "PHY power state change failed");
                self.inspect().link_vote_error_count.add(1);
                Err(err)
            }
        }
    }

    /// Prepares the device and controller for a low-power state while the link is active.
    ///
    /// 1. Fail if the admin slot is quarantined, since `START STOP UNIT` needs it.
    /// 2. Clear active idle WriteBooster flush (`fWBBufferFlushEn`) so background flash migration
    ///    does not block low-power entry or draw sleep current.
    /// 3. Clear `fBackgroundOpsEn` while query commands can still run.
    /// 4. Disable hardware auto-hibernate, and wait for UIC command readiness so any in-flight
    ///    auto-hibernate transition settles.
    async fn prepare_low_power_entry(&mut self) -> Result<(), UfsError> {
        if self.is_admin_slot_timed_out() {
            warn!("Cannot suspend while the admin command slot is quarantined");
            return Err(UfsError::Timeout);
        }
        let processor = self.processor;
        // The WriteBooster buffer uses non-volatile single-level cell (SLC) flash rather than
        // volatile RAM (UFS 4.0 section 13.4.18.1), and `UFS-PowerDown` completes pending work
        // before power off (sections 7.4.1.8 and 13.4.5). Clear active idle flushing so
        // SLC-to-triple-level cell (TLC) migration does not block entry or draw sleep current.
        // The driver owns `fWBBufferFlushEn`, as it owns `fBackgroundOpsEn`: runtime sleep updates
        // it on demand and resume does not restore it, so a client's change holds only until the
        // driver next manages the flag.
        // TODO(https://fxbug.dev/579366582): Reject raw client writes once mediated WriteBooster
        // lands.
        if self.flags.wb_flush_enabled() {
            let lun = self.write_booster_buffer_lun;
            if let Err(e) =
                self.inner.manager.clear_flag_at_index(processor, Flag::WbBufferFlushEn, lun).await
            {
                warn!(lun, err:% = e; "Failed to stop idle WriteBooster flush before suspend");
            } else {
                self.inner.manager.flags.set(fufs::FlagType::WriteBoosterBufferFlushEn, false);
            }
        }
        if let Err(e) =
            self.inner.manager.clear_flag_at_index(processor, Flag::BackgroundOpsEn, 0).await
        {
            warn!(err:% = e; "Failed to disable background operations before sleep");
        } else {
            self.inner.manager.flags.set(fufs::FlagType::BackgroundOpsEn, false);
        }
        // TODO(https://fxbug.dev/588008151): Exit auto-hibernate explicitly before clearing AHIT if
        // a controller needs it; matches the C++ driver today.
        processor.controller().disable_auto_hibernate();
        processor.controller().wait_uic_command_ready(HIBERNATE_TIMEOUT).await
    }

    /// Moves hardware from `Active` into `RuntimeSleep` or `SystemSleep` with client IO already
    /// paused.
    ///
    /// 1. Stop WriteBooster flush, background operations, and hardware auto-hibernate.
    /// 2. Put the device in `Sleep` (`START STOP UNIT`) while the link is still active.
    /// 3. Put the link in hibernate (`DME_HIBERNATE_ENTER`) before gating PHY clocks.
    /// 4. Block controller register access, because the PHY contract forbids it in
    ///    `HibernateSleep`, then put the PHY in `HibernateSleep` and drop bus bandwidth.
    ///
    /// Stops at the first failure.
    async fn enter_sleep(&mut self) -> Result<(), UfsError> {
        debug_assert_eq!(
            self.processor.requests().dirty_volatile_cache_mask(),
            0,
            "dirty volatile cache must be flushed before enter_sleep"
        );
        self.prepare_low_power_entry().await?;
        self.send_start_stop_unit(StartStopPowerCondition::Sleep).await?;
        self.processor.controller().hibernate_enter(HIBERNATE_TIMEOUT).await?;
        self.block_register_access();
        let _ = self
            .set_phy_power_state(fufs_phy::PowerState::HibernateSleep, PowerStep::PhyHibernateSleep)
            .await?;
        self.drop_bus_bandwidth().await
    }

    /// Moves hardware from `Active` into `PowerDown` with client IO already paused.
    ///
    /// 1. Stop WriteBooster flush, background operations, and hardware auto-hibernate.
    /// 2. Put the device in `PowerDown` (`START STOP UNIT`).
    /// 3. Put the link in hibernate (`DME_HIBERNATE_ENTER`).
    /// 4. Stop the transfer list and disable the host controller (`HCE = 0`), then set the PHY to
    ///    `PowerDown` and drop bus bandwidth.
    ///
    /// Stops at the first failure so PHY power and bus votes are never cut before the device
    /// confirms `PowerDown` and the host controller stops (`HCE = 0`).
    async fn enter_power_down(&mut self) -> Result<(), UfsError> {
        debug_assert_eq!(
            self.processor.requests().dirty_volatile_cache_mask(),
            0,
            "dirty volatile cache must be flushed before enter_power_down"
        );
        self.prepare_low_power_entry().await?;
        self.send_start_stop_unit(StartStopPowerCondition::PowerDown).await?;
        self.processor.controller().hibernate_enter(HIBERNATE_TIMEOUT).await?;
        self.stop_for_power_down().await?;
        // Drop the bus vote even if the PHY call fails, so a failed suspend does not keep it.
        let phy_res = self
            .set_phy_power_state(fufs_phy::PowerState::PowerDown, PowerStep::PhyPowerDown)
            .await
            .map(|_| ());
        let bus_res = self.drop_bus_bandwidth().await;
        phy_res.and(bus_res)
    }

    /// Sends `START STOP UNIT` with `power_condition` to the UFS Device Well-Known LUN (`0xD0`) on
    /// the admin slot, bypassing client IO admission.
    async fn send_start_stop_unit(
        &self,
        power_condition: StartStopPowerCondition,
    ) -> Result<(), UfsError> {
        let cdb = ScsiOpcode::build_start_stop_unit_cdb(power_condition);
        self.processor.send_admin_scsi_command(UFS_DEVICE_WLUN, cdb).await
    }

    /// Clears post-reset Unit Attention conditions on the device well-known LUN (`0xD0`) and all
    /// bound LUNs.
    ///
    /// # Errors
    ///
    /// Fails only if `UFS_DEVICE_WLUN` stays not ready; non-timeout failures on bound LUNs are
    /// logged and left for the first client command to report. A timeout quarantines the admin
    /// slot; `finish_resume` then returns `Timeout`, which fails the resume attempt.
    async fn clear_unit_attentions(&self) -> Result<(), UfsError> {
        self.processor.send_admin_test_unit_ready(UFS_DEVICE_WLUN).await?;
        for &lun in &self.bound_luns {
            // Best effort for non-timeout errors: if a bound LU is still not ready here, its first
            // command reports the condition without a reset. A timeout quarantines the admin slot,
            // and `finish_resume` then fails the resume attempt.
            if let Err(e) = self.processor.send_admin_test_unit_ready(lun).await {
                warn!(lun, err:% = e; "Logical unit not ready after resume");
            }
        }
        Ok(())
    }

    /// Restores `fPowerOnWPEn` if it was enabled before a reset and is currently cleared.
    ///
    /// Power-on and hardware reset clear `fPowerOnWPEn`, leaving `bLUWriteProtect = 01h` units
    /// writable (UFS 4.0 section 12.3.2). Read first and set only when 0, because the host may
    /// write this flag once per power cycle or hardware reset (Table 14.25).
    async fn restore_power_on_wp_en(&self) -> Result<(), UfsError> {
        let mgr = &self.inner.manager;
        if mgr.flags.power_on_wp_enabled()
            && !mgr.read_flag(self.processor, Flag::PowerOnWpEn).await?
        {
            mgr.set_flag(self.processor, Flag::PowerOnWpEn).await?;
        }
        Ok(())
    }

    /// Restores link and device configuration after `fDeviceInit` on `PowerDown` exit.
    ///
    /// 1. Restore `fPowerOnWPEn` if enabled before reset and currently cleared.
    /// 2. Set the reference clock (`bRefClkFreq`) before switching link gears.
    /// 3. Re-apply link timing quirks, switch the link to high-speed mode, and restore the
    ///    active current limit (`bActiveICCLevel`).
    /// 4. Re-enable WriteBooster and hibernate flush if previously active (disabling WriteBooster
    ///    if restoring either flag fails).
    pub async fn restore_config(&mut self) -> Result<(), UfsError> {
        // Client IO is still parked until `finish_resume`.
        self.restore_power_on_wp_en().await?;
        let processor = self.processor;
        let phy = self.phy;
        let mgr = &mut self.inner.manager;
        mgr.init_reference_clock(processor).await;
        // Re-apply volatile PA_TActivate / PA_Hibern8Time overrides lost across PowerDown reset
        // and link startup; boot-only Inspect version reads are not repeated here.
        if mgr.needs_unipro_timing_quirks() {
            mgr.apply_unipro_timing_quirks(processor).await;
        }
        mgr.init_uic_power_mode(processor, phy).await?;
        mgr.write_attribute(processor, Attribute::ActiveIccLevel, 0, HIGHEST_ACTIVE_ICC_LEVEL)
            .await?;
        if mgr.flags.wb_enabled() {
            let lun = mgr.write_booster_buffer_lun;
            if let Err(e) = mgr.set_flag_at_index(processor, Flag::WriteBoosterEn, lun).await {
                warn!(lun, err:% = e; "Failed to re-enable WriteBooster on wake");
                mgr.disable_write_booster(processor).await;
                return Ok(());
            }
            if mgr.flags.wb_flush_hibernate_requested() {
                if let Err(e) =
                    mgr.set_flag_at_index(processor, Flag::WbBufferFlushDuringHibernate, lun).await
                {
                    warn!(lun, err:% = e; "Failed to restore WriteBooster hibernate flush on wake");
                    mgr.disable_write_booster(processor).await;
                    return Ok(());
                }
                mgr.flags.set(fufs::FlagType::WriteBoosterBufferFlushHibernate, true);
            }
        }
        Ok(())
    }

    /// Stops the host controller (`HCE = 0`) when a suspend fails.
    ///
    /// The framework cannot veto system suspend, so otherwise the controller would stay enabled
    /// across suspend with interrupts unmasked and an admin command possibly still in flight.
    /// PHY power and bus votes stay up: the device has not confirmed `Sleep` or `PowerDown`, so
    /// cutting its supply could lose cached data, and the next demand wake resets the hardware.
    /// Skipped once register access is blocked (PHY `LinkIdle` or `HibernateSleep`) or the
    /// controller is already off, since `IE` is then masked and the registers may be unclocked.
    async fn stop_after_failed_suspend(&mut self) {
        if !self.register_access().is_reachable() {
            return;
        }
        if let Err(e) = self.stop_for_power_down().await {
            warn!(err:% = e; "Failed to stop host controller after failed suspend");
        }
    }

    /// Pauses client IO, waits for active transfers to drain, wakes from any runtime low-power
    /// state, flushes dirty regular LUs, and drives the hardware into `target`.
    async fn enter_suspend(
        &mut self,
        from: PowerState,
        target: PowerState,
    ) -> Result<(), UfsError> {
        let mut paused = self.pause_client_io(Admission::Wait);
        if from == PowerState::Active {
            // Nothing has changed yet, so a shutdown request can abandon the drain here:
            // `stop()` then runs its own bounded `drain_inflight` and `quiesce()`.
            paused.drain().await?;
        }
        let res = async {
            // Wake to `Active` first so every source state shares one flush and entry sequence.
            match from {
                PowerState::LinkIdle => {
                    paused.wake_phy_from_link_idle().await?;
                    paused.set_state(PowerState::Active, false);
                }
                PowerState::RuntimeSleep => {
                    paused.exit_sleep().await.inspect_err(|e| paused.disable_runtime_sleep(e))?;
                    paused.set_state(PowerState::Active, false);
                }
                PowerState::Active | PowerState::SystemSleep | PowerState::PowerDown => {}
            }
            // Client IO stays parked until resume, so the flush covers every dirty LU.
            paused.flush_dirty_volatile_cache(false).await?;
            if target == PowerState::PowerDown {
                paused.enter_power_down().await
            } else {
                paused.enter_sleep().await
            }
        }
        .await;
        if res.is_err() {
            paused.stop_after_failed_suspend().await;
        }
        paused.set_state(target, res.is_err());
        res
    }

    /// Suspends into [`PowerState::PowerDown`] (if supported) or [`PowerState::SystemSleep`].
    ///
    /// No-op when already suspended.
    ///
    /// # Errors
    ///
    /// Returns `IoError` without changing hardware state if driver teardown interrupts the
    /// in-flight drain before hardware is touched (leaving the driver `Active`). On any other
    /// error (including a dirty-cache flush failure), records the target state with client IO
    /// paused, marks the hardware for a reset on the next demand wake, stops the host controller if
    /// it is still reachable, and returns the error.
    pub async fn suspend(&mut self) -> Result<(), UfsError> {
        let state = self.power();
        // A failed suspend leaves `needs_reset` set in `SystemSleep` or `PowerDown` until a
        // client's demand wake resets the hardware, so a suspend after a dark wake can see it.
        // Runtime failures reset at once or panic, so no other mode carries it.
        debug_assert!(
            !state.needs_reset
                || matches!(state.mode, PowerState::SystemSleep | PowerState::PowerDown),
            "suspend called with needs_reset in unexpected mode {:?}",
            state.mode
        );
        let start = zx::MonotonicInstant::get();
        let from = state.mode;
        let target =
            if self.can_power_down() { PowerState::PowerDown } else { PowerState::SystemSleep };
        let res = match from {
            PowerState::SystemSleep | PowerState::PowerDown => {
                // Dark-wake re-suspend: switch demand-wake admission back to parked while keeping
                // `needs_reset` so the next client wake resets instead of calling `exit_sleep`.
                self.set_state(from, state.needs_reset);
                return Ok(());
            }
            PowerState::RuntimeSleep if target == PowerState::SystemSleep => {
                // Device is already in `Sleep`, link in Hibernate, and PHY in `HibernateSleep`.
                self.set_state(PowerState::SystemSleep, false);
                Ok(())
            }
            PowerState::Active | PowerState::LinkIdle | PowerState::RuntimeSleep => {
                self.enter_suspend(from, target).await
            }
        };
        log_transition(from, target, start, &res);
        match res {
            Ok(()) => record_elapsed_us(&self.inspect().suspend_latency_us, start),
            Err(_) => {
                self.inspect().suspend_failures.add(1);
            }
        }
        res
    }

    /// Wakes the PHY, link, and device from a clean `SystemSleep` or `RuntimeSleep`.
    ///
    /// 1. Restore the bus bandwidth vote.
    /// 2. Set the PHY to `Active`, then allow controller register access again.
    /// 3. Exit link hibernate (`DME_HIBERNATE_EXIT`).
    /// 4. Return the device to `Active` (`START STOP UNIT`).
    ///
    /// Stops at the first failure; [`Self::resume`] then resets the hardware.
    async fn exit_sleep(&mut self) -> Result<(), UfsError> {
        self.restore_bus_bandwidth().await?;
        let _ =
            self.set_phy_power_state(fufs_phy::PowerState::Active, PowerStep::PhyActive).await?;
        self.allow_register_access();
        self.processor.controller().hibernate_exit(HIBERNATE_TIMEOUT).await?;
        self.send_start_stop_unit(StartStopPowerCondition::Active).await
    }

    /// Resets and enables the host controller, initializes the PHY, starts the UniPro link,
    /// initializes the transfer list and interrupts, verifies transport (`NOP OUT`), runs
    /// `fDeviceInit`, and wakes the device to `Active` (`START STOP UNIT`) outside QEMU.
    ///
    /// Shared by [`Self::reset_hardware`] and [`Self::bring_up_initial`].
    async fn reset_link_and_init_device(&mut self) -> Result<(), (&'static str, UfsError)> {
        with_step("Host controller enable", self.reset_and_enable().await)?;
        if let Err(err) = self.init_phy().await {
            // Per `UfsPhy.Init`, a failed `Init` may leave the PHY in `PowerDown` (UFSHCI power
            // domains and clocks off). Vote `Active` before stopping the controller or retrying
            // `Init`; if that vote fails, mark the controller unreachable without touching MMIO so
            // `stop_for_power_down` / `quiesce` quarantine descriptor buffers.
            if let Err(wake_err) =
                self.set_phy_power_state(fufs_phy::PowerState::Active, PowerStep::PhyActive).await
            {
                warn!(
                    err:% = wake_err;
                    "PHY Active recovery after failed Init failed; marking controller unreachable"
                );
                self.mark_unreachable_unquiesced();
            }
            return Err(("UFS PHY init", err));
        }
        with_step("Enable inline crypto", self.ensure_cgen_enabled())?;
        with_step("UFS link startup", self.link_startup().await)?;
        with_step("Transfer list init", self.reinit_after_power_down())?;
        with_step("NOP OUT", self.processor.send_nop_out().await)?;
        with_step("fDeviceInit", self.inner.manager.device_init(self.processor).await)?;
        if !self.inner.manager.quirks.qemu {
            // Skipped on QEMU, where the driver assumes the device is `Active` and uses no
            // power modes (`HostQuirks::qemu`).
            //
            // On real hardware a `bInitPowerMode = 00h` device is in `UFS-Sleep` after power-on,
            // hardware reset, or host UniPro warm reset (`HCE = 0 -> 1`) (UFS 4.0 sections
            // 7.1.5-7.1.6, Table 7.2, Table 14.4). In `UFS-Sleep` the only SCSI commands the device
            // accepts are `START STOP UNIT` and `REQUEST SENSE` on the Device well known LU (Table
            // 7.4), and a Query Request for anything other than `bCurrentPowerMode` may fail
            // (section 7.4.1.10.11). Per Table 7.5, `START STOP UNIT` (`Active`) returns `GOOD` in
            // `UFS-Sleep` and `Active`, and `NOT READY` in `Pre-Sleep`. `send_admin_scsi_command`
            // retries `NOT READY` up to `SCSI_RETRIES` times.
            with_step(
                "START STOP UNIT",
                self.send_start_stop_unit(StartStopPowerCondition::Active).await,
            )?;
        }
        Ok(())
    }

    /// Brings the host controller, PHY, link, and device up from scratch.
    ///
    /// Runs on resume from `PowerDown`, and whenever a failed transition left the hardware in an
    /// unknown state.
    /// 1. Restore bus bandwidth, block register access if currently `Reachable`, request PHY
    ///    `Active` power, unblock register access, and stop the transfer list and host controller
    ///    if they are still running.
    /// 2. Reset and enable the host controller, initialize the PHY, and start the link.
    /// 3. Verify transport (`NOP OUT`) and run `fDeviceInit`.
    /// 4. Put the device in `Active` (`START STOP UNIT`), restore link/device settings, clear
    ///    post-reset Unit Attentions, and restore active inline encryption keyslots.
    async fn reset_hardware(&mut self) -> Result<(), UfsError> {
        debug_assert_eq!(
            self.processor.requests().dirty_volatile_cache_mask(),
            0,
            "hardware reset while the volatile write cache may hold unflushed writes"
        );
        self.restore_bus_bandwidth().await?;
        // A failed PHY transition forbids UFSHCI MMIO until a later `Active` vote succeeds, so
        // mask interrupts and block registers while clocks are still on if entering from
        // `Reachable` (for example after `exit_sleep` failed past its `Active` vote).
        if self.register_access().is_reachable() {
            self.block_register_access();
        }
        let _ =
            self.set_phy_power_state(fufs_phy::PowerState::Active, PowerStep::PhyActive).await?;
        self.allow_register_access_for_reset();
        if !self.register_access().is_off() {
            self.stop_for_power_down().await?;
        }
        self.inner.manager.flags.clear_volatile_for_power_down();
        let bring_up = async {
            self.reset_link_and_init_device().await?;
            with_step("Restore config", self.restore_config().await)?;
            with_step("Clear unit attentions", self.clear_unit_attentions().await)?;
            if !self.inner.manager.crypto_slots.is_empty() {
                with_step("Restore inline crypto keys", self.restore_keys().await)?;
                let slots: Vec<(u8, u32)> = self
                    .inner
                    .manager
                    .crypto_slots
                    .iter()
                    .map(|(&slot, &data_unit_size)| (slot, data_unit_size))
                    .collect();
                for (slot, data_unit_size) in slots {
                    with_step(
                        "Restore inline crypto cfg",
                        self.write_crypto_cfg(slot, data_unit_size),
                    )?;
                }
            }
            Ok(())
        }
        .await;
        if let Err((step, err)) = bring_up {
            warn!(step, err:%; "UFS hardware reset step failed");
            // Leave the host controller disabled (`HCE = 0`, `Off` / `OffUnconfirmed`) so it does
            // not sit enabled with an unconfigured link or device.
            let _ = self.stop_for_power_down().await;
            return Err(err);
        }
        Ok(())
    }

    /// Runs one initial bring-up attempt up to and including the connected-lane query.
    ///
    /// Returns `Ok(Some(lanes))` outside QEMU so [`Self::bring_up_initial`] can decide whether a
    /// degraded link triggers its single reset retry before touching the PHY or power-mode
    /// attributes, and `Ok(None)` on QEMU.
    async fn bring_up_link_and_descriptors(
        &mut self,
    ) -> Result<Option<ConnectedLanes>, (&'static str, UfsError)> {
        self.reset_link_and_init_device().await?;
        let manufacturer_id = self.processor.controller().with_mmio(|mmio| {
            u16::try_from(HostControllerIdentificationReg::read(mmio).manufacturer_id())
                .unwrap_or(0)
        });
        self.inner.manager.quirks =
            self.inner.manager.quirks.with_host_manufacturer_id(manufacturer_id);

        // Record `fPowerOnWPEn` so `restore_config` can set it again after a hardware reset
        // clears it. If attempt 1 saw it enabled before retrying, restore it through the same path
        // used by `restore_config`.
        // TODO(https://fxbug.dev/586599452): On boards whose PHY resets the device at bring-up,
        // the flag reads 0 here, so there is nothing to restore later. The same holds when
        // attempt 1 fails before this read and the retry power-cycles the device or the PHY
        // resets it again. Decide who sets it after bring-up.
        if self.inner.manager.flags.power_on_wp_enabled() {
            with_step("fPowerOnWPEn", self.restore_power_on_wp_en().await)?;
        } else {
            let wp_en = with_step(
                "fPowerOnWPEn",
                self.inner.manager.read_flag(self.processor, Flag::PowerOnWpEn).await,
            )?;
            self.inner.manager.flags.set(fufs::FlagType::PowerOnWpEn, wp_en);
        }
        self.inner.manager.init_reference_clock(self.processor).await;
        // Read Device and Geometry descriptors first so `wManufacturerID` is loaded before
        // `init_unipro_attributes` applies device-specific timing quirks.
        with_step("Descriptor read", self.inner.manager.read_descriptors(self.processor).await)?;
        if self.inner.manager.quirks.qemu {
            Ok(None)
        } else {
            with_step(
                "UniPro attributes",
                self.inner.manager.init_unipro_attributes(self.processor).await,
            )?;
            let lanes = with_step(
                "Connected lanes",
                self.inner.manager.query_connected_lanes(self.processor).await,
            )?;
            Ok(Some(lanes))
        }
    }

    /// Runs the rest of one initial bring-up attempt: switches to high-speed active mode outside
    /// QEMU using `lanes`, then discovers Unit Descriptors.
    async fn finish_initial_bring_up_attempt(
        &mut self,
        lanes: Option<ConnectedLanes>,
    ) -> Result<Vec<DiscoveredUnit>, (&'static str, UfsError)> {
        if let Some(lanes) = lanes {
            with_step(
                "UIC power mode",
                self.inner
                    .manager
                    .init_uic_power_mode_with_lanes(self.processor, self.phy, lanes)
                    .await,
            )?;
            with_step(
                "UFS power mode",
                self.inner.manager.init_ufs_power_mode(self.processor).await,
            )?;
        }
        with_step(
            "Unit descriptors",
            self.inner.manager.discover_unit_descriptors(self.processor).await,
        )
    }

    /// Votes PHY `PowerDown` between reset attempts when `HCE = 0` is confirmed and the PHY
    /// supports it, so the next attempt power-cycles the device.
    ///
    /// Returns whether the `PowerDown` vote was issued. Without this vote the device might never
    /// lose power: the failed attempt may have stopped early in `Init`, and on some PHYs `Init`
    /// does not cycle rails that are already on.
    async fn power_down_phy_between_attempts(&self) -> bool {
        if self.register_access() == RegisterAccess::Off && self.power_down_supported {
            let _ = self
                .set_phy_power_state(fufs_phy::PowerState::PowerDown, PowerStep::PhyPowerDown)
                .await;
            true
        } else {
            false
        }
    }

    /// Brings up the PHY, host controller, link, and device interface during driver start, with at
    /// most one hardware reset retry, returning the discovered Unit Descriptors.
    ///
    /// Runs before block devices register (no client IO yet). The caller must mark the controller
    /// `Off` with [`Self::mark_off`] before calling this method:
    ///
    /// 1. Vote PHY `Active` power before touching any UFSHCI register, because the PHY driver owns
    ///    the controller's power domain and clocks. If the PHY fails to power up, return the error
    ///    without touching MMIO (register access stays `Off`).
    /// 2. Run attempt 1: reset and enable the host controller first (PHY setup sends DME
    ///    commands), initialize the PHY, start the link, initialize the transfer list and
    ///    interrupts, verify transport (`NOP OUT`), run `fDeviceInit`, send `START STOP UNIT`
    ///    (`Active`) outside QEMU, detect `HCMID` quirks, capture `fPowerOnWPEn`, set
    ///    `bRefClkFreq`, read Device and Geometry descriptors, apply UniPro quirks, and query
    ///    connected lanes outside QEMU.
    /// 3. If attempt 1 sees degraded lanes, skip the high-speed switch and reset once. Otherwise
    ///    switch to high-speed active mode outside QEMU and discover Unit Descriptors; return
    ///    `Ok(units)` on success.
    /// 4. If attempt 1 returns an unrecoverable error ([`is_recoverable_error`] is false), log the
    ///    failure, stop the controller, and return the error without incrementing
    ///    `bring_up_retries`.
    /// 5. If attempt 1 fails with a recoverable error or degraded lanes, stop the controller
    ///    (`HCE = 0`), power-cycle the PHY (`PowerDown` then `Active`) if `power_down_supported`,
    ///    increment `bring_up_retries`, and run attempt 2 (accepting degraded lanes with a warning
    ///    and restoring `fPowerOnWPEn` if attempt 1 saw it enabled).
    /// 6. If the stop or the retry PHY `Active` vote fails, log the failure and return its error
    ///    (`OffUnconfirmed` on stop timeout; `Off` with MMIO untouched on PHY `Active` failure).
    ///    If attempt 2 fails, log the failure, stop the controller (`HCE = 0`, or `OffUnconfirmed`
    ///    if the stop fails), and return the error.
    pub async fn bring_up_initial(&mut self) -> Result<Vec<DiscoveredUnit>, UfsError> {
        debug_assert_eq!(
            self.processor.requests().dirty_volatile_cache_mask(),
            0,
            "initial bring-up must start with a clean volatile write cache"
        );
        if let Err(err) =
            self.set_phy_power_state(fufs_phy::PowerState::Active, PowerStep::PhyActive).await
        {
            error!(step = "PHY Active", err:%; "UFS bring-up step failed");
            return Err(err);
        }

        let attempt1 = async {
            let lanes = self.bring_up_link_and_descriptors().await?;
            if let Some(lanes) = lanes
                && lanes.degraded
            {
                warn!(
                    connected_tx = lanes.tx,
                    connected_rx = lanes.rx,
                    local_avail_tx:? = lanes.local_avail_tx,
                    local_avail_rx:? = lanes.local_avail_rx,
                    peer_avail_rx:? = lanes.peer_avail_rx,
                    peer_avail_tx:? = lanes.peer_avail_tx;
                    "Connected lanes below available on initial bring-up; resetting once"
                );
                return Ok(None);
            }
            self.finish_initial_bring_up_attempt(lanes).await.map(Some)
        }
        .await;

        match attempt1 {
            Ok(Some(units)) => return Ok(units),
            Ok(None) => {}
            Err((step, err))
                if !is_recoverable_error(err)
                    || self.register_access() == RegisterAccess::OffUnconfirmed =>
            {
                // `OffUnconfirmed` (failed `Init` recovery or a stuck `HCE = 0` wait) cannot be
                // retried; `stop_for_power_down` returns the latched error without touching MMIO.
                error!(step, err:%; "UFS bring-up step failed");
                let _ = self.stop_for_power_down().await;
                return Err(err);
            }
            Err((step, err)) => {
                warn!(step, err:%; "Initial UFS bring-up failed; resetting the hardware once");
            }
        }

        if let Err(err) = self.stop_for_power_down().await {
            error!(step = "Controller stop before retry", err:%; "UFS bring-up step failed");
            return Err(err);
        }
        if self.power_down_phy_between_attempts().await
            && let Err(err) =
                self.set_phy_power_state(fufs_phy::PowerState::Active, PowerStep::PhyActive).await
        {
            error!(step = "PHY Active", err:%; "UFS bring-up step failed");
            return Err(err);
        }
        self.inspect().bring_up_retries.add(1);
        self.inner.manager.reset_power_mode_logged();

        let attempt2 = async {
            let lanes = self.bring_up_link_and_descriptors().await?;
            self.finish_initial_bring_up_attempt(lanes).await
        }
        .await;

        match attempt2 {
            Ok(units) => {
                info!("UFS bring-up succeeded on retry");
                Ok(units)
            }
            Err((step, err)) => {
                error!(step, err:%; "UFS bring-up step failed");
                let _ = self.stop_for_power_down().await;
                Err(err)
            }
        }
    }

    /// Finishes returning to `Active` after the device and link are awake.
    ///
    /// Re-enables background operations and hardware auto-hibernate before opening client IO
    /// admission. The driver owns `fBackgroundOpsEn` across suspend and runtime sleep, so it sets
    /// the flag unconditionally: a client's change through a flag query holds only until the next
    /// suspend or runtime sleep.
    ///
    /// # Errors
    ///
    /// Returns [`UfsError::Timeout`] without opening client IO if the admin slot is quarantined
    /// after a timed-out admin command, so the caller retries a full hardware reset to reclaim it.
    // TODO(https://fxbug.dev/42075643): Handle the URGENT_BKOPS exception event
    // (UFS 4.0 section 13.4.4).
    async fn finish_resume(&mut self) -> Result<(), UfsError> {
        let processor = self.processor;
        match self.inner.manager.set_flag(processor, Flag::BackgroundOpsEn).await {
            Ok(()) => self.inner.manager.flags.set(fufs::FlagType::BackgroundOpsEn, true),
            Err(e) => warn!(err:% = e; "Failed to re-enable background operations on wake"),
        }
        if self.is_admin_slot_timed_out() {
            error!("Admin slot timed out during resume; failing this resume attempt");
            return Err(UfsError::Timeout);
        }
        let _ = processor.controller().configure_auto_hibernate(self.auto_hibernate_timer_us);
        self.set_state(PowerState::Active, false);
        Ok(())
    }

    /// Stops DMA so the caller can panic safely when a regular LU may hold unflushed writes.
    ///
    /// Returns `None` if every LU is clean. Otherwise logs the error, stops the controller
    /// (`HCE = 0`) if registers are reachable without waking parked client IO, and returns
    /// `Some(dirty_mask)`.
    async fn prepare_dirty_cache_panic(&mut self, state: DevicePowerState) -> Option<u32> {
        let dirty_mask = self.processor.requests().dirty_volatile_cache_mask();
        if dirty_mask == 0 {
            return None;
        }
        error!(
            state:?,
            dirty_lun_mask = dirty_mask;
            "Refusing UFS hardware reset: volatile write cache may hold unflushed writes"
        );
        // Stop DMA only when registers are reachable. Never touch MMIO with clock off (`Blocked`)
        // or wake parked client IO ahead of the panic.
        if self.register_access().is_reachable() {
            // Ignore any disable error because the caller panics next.
            let _: Result<(), UfsError> = self.stop_for_power_down().await;
        }
        Some(dirty_mask)
    }

    /// Panics instead of resetting the hardware when any regular LU may hold unflushed writes in
    /// the volatile write cache (UFS 4.0 section 13.5).
    ///
    /// A host controller or PHY reset can discard the volatile write cache. If client IO resumed
    /// after such a reset, a later `SYNCHRONIZE CACHE` would return success although the cached
    /// writes were lost. The panic makes `driver_manager` reboot the system, so filesystems replay
    /// from their last durable flush.
    async fn panic_if_volatile_cache_dirty(&mut self, state: DevicePowerState) {
        if let Some(dirty_mask) = self.prepare_dirty_cache_panic(state).await {
            panic!(
                "Refusing UFS hardware reset from {state:?}: volatile write cache may hold \
                 unflushed writes (lun_mask={dirty_mask:#x})"
            );
        }
    }

    /// Runs [`Self::reset_hardware`] and then [`Self::finish_resume`] for [`Self::try_resume`], up
    /// to [`HARDWARE_RESET_ATTEMPTS`] times.
    ///
    /// Stops immediately when `HCE = 0` cannot be confirmed (`RegisterAccess::OffUnconfirmed`) or
    /// when [`is_recoverable_error`] returns false. Between attempts, votes PHY `PowerDown` if
    /// `Off` is confirmed and the PHY supports it, so the next attempt power-cycles the device.
    /// Parked client IO is not woken.
    async fn reset_hardware_for_resume(
        &mut self,
        state: DevicePowerState,
    ) -> Result<(), (u32, UfsError)> {
        self.panic_if_volatile_cache_dirty(state).await;
        for attempt in 1..=HARDWARE_RESET_ATTEMPTS {
            let err = if let Err(err) = self.reset_hardware().await {
                err
            } else if let Err(err) = self.finish_resume().await {
                let _ = self.stop_for_power_down().await;
                err
            } else {
                if attempt > 1 {
                    info!(
                        failed_attempts = attempt - 1;
                        "UFS resume succeeded after retrying the hardware reset"
                    );
                }
                return Ok(());
            };
            self.inspect().reset_failures.add(1);
            let unconfirmed = self.register_access() == RegisterAccess::OffUnconfirmed;
            if attempt < HARDWARE_RESET_ATTEMPTS && !unconfirmed && is_recoverable_error(err) {
                warn!(
                    attempt,
                    max_attempts = HARDWARE_RESET_ATTEMPTS,
                    err:%;
                    "UFS hardware reset failed during resume; retrying"
                );
                // The `PowerDown` vote cannot lose cached data because
                // `panic_if_volatile_cache_dirty` ran first, so no logical unit with unflushed
                // writes reaches it.
                let _ = self.power_down_phy_between_attempts().await;
                continue;
            }
            return Err((attempt, err));
        }
        unreachable!()
    }

    async fn try_resume(&mut self) -> Result<(), (DevicePowerState, u32, UfsError)> {
        let state = self.power();
        if state.mode == PowerState::Active {
            return Ok(());
        }
        // A clean `LinkIdle` only parked the PHY: the link and device are still awake, so there
        // is nothing for `finish_resume` to restore.
        if state.mode == PowerState::LinkIdle && !state.needs_reset {
            match self.exit_link_idle().await {
                Ok(()) => return Ok(()),
                Err(e) => warn!(err:% = e; "Wake from LinkIdle failed; resetting the hardware"),
            }
        }
        let start = zx::MonotonicInstant::get();
        let mut woke = false;
        if matches!(state.mode, PowerState::SystemSleep | PowerState::RuntimeSleep)
            && !state.needs_reset
        {
            match self.exit_sleep().await {
                Ok(()) => woke = true,
                Err(e) => {
                    if state.mode == PowerState::RuntimeSleep {
                        self.disable_runtime_sleep(e);
                    }
                    warn!(err:% = e; "Wake from sleep failed; resetting the hardware");
                }
            }
        }
        if woke && let Err(err) = self.finish_resume().await {
            if state.mode == PowerState::RuntimeSleep {
                self.disable_runtime_sleep(err);
            }
            // Refuse the reset before stopping the controller: if the stop cannot confirm
            // `HCE = 0`, this path returns without reaching `reset_hardware_for_resume`.
            self.panic_if_volatile_cache_dirty(state).await;
            let _ = self.stop_for_power_down().await;
            if self.register_access() == RegisterAccess::OffUnconfirmed {
                self.inspect().reset_failures.add(1);
                return Err((state, 1, err));
            }
            woke = false;
        }
        if !woke {
            self.reset_hardware_for_resume(state)
                .await
                .map_err(|(attempt, err)| (state, attempt, err))?;
        }
        let hist = if state.mode == PowerState::RuntimeSleep {
            &self.inspect().runtime_sleep_wake_latency_us
        } else {
            &self.inspect().wake_latency_us
        };
        record_elapsed_us(hist, start);
        log_transition(state.mode, PowerState::Active, start, &Ok(()));
        Ok(())
    }

    /// Resumes from [`PowerState::SystemSleep`] or [`PowerState::PowerDown`] on demand wake,
    /// wakes [`PowerState::RuntimeSleep`] or [`PowerState::LinkIdle`], or recovers any failed
    /// low-power entry back to [`PowerState::Active`].
    ///
    /// Wakes a cleanly suspended `SystemSleep`, `RuntimeSleep`, or `LinkIdle` directly, and
    /// resets the hardware from scratch for `PowerDown`, after an earlier failure, or if the
    /// direct wake or `finish_resume` fails. Makes up to [`HARDWARE_RESET_ATTEMPTS`] reset
    /// attempts. No-op when already `Active`.
    ///
    /// # Panics
    ///
    /// Panics before attempting a hardware reset if any regular LU may hold unflushed writes in
    /// its volatile write cache (stopping the controller first if registers are reachable), or if
    /// `reset_hardware` or `finish_resume` still fails after [`HARDWARE_RESET_ATTEMPTS`]
    /// attempts, or earlier if `HCE = 0` cannot be confirmed or the error is unrecoverable, so
    /// `driver_manager` reboots the system. Failing client IO instead would leave the filesystem
    /// read-only without recovering the link, and parked IO is caught only by the storage stall
    /// watchdog, which is off in `user` builds. The panic can fire with the controller still
    /// enabled when the bus or PHY vote in `reset_hardware` fails after a failed sleep exit
    /// (interrupts are masked on the PHY failure path); no client transfer is in flight then.
    pub async fn resume(&mut self) {
        if let Err((state, attempt, err)) = self.try_resume().await {
            panic!(
                "UFS hardware reset failed during resume from {state:?} after \
                 {attempt} attempt(s): {err}"
            );
        }
    }

    /// Returns whether runtime `Sleep` must wait for a WriteBooster flush or urgent background
    /// operations.
    async fn should_defer_runtime_sleep(&mut self) -> Result<bool, UfsError> {
        let processor = self.processor;
        if self.inner.manager.update_write_booster_flush(processor).await? {
            return Ok(true);
        }
        self.inner.manager.check_urgent_background_ops(processor).await
    }

    /// Parks the PHY in `LinkIdle` if auto-hibernate has settled and all slots are idle.
    ///
    /// Called by `PowerWorker` after `link_idle_timeout`. Checks auto-hibernate synchronously
    /// instead of waiting, because PHY clocks can be gated only while the link is hibernated:
    ///
    /// 1. Return `Ok(())` unchanged if `LinkIdle` is unavailable, `needs_reset` is set, mode is
    ///    not [`PowerState::Active`], or auto-hibernate is off.
    /// 2. Pause client IO with [`Admission::RequestWake`]. If any slot is busy, auto-hibernate has
    ///    not settled, or `HCS.UCRDY` is clear, reopen IO and return `Ok(())`.
    /// 3. Block register access (forbidden in `LinkIdle`) and request PHY `LinkIdle`.
    /// 4. Handle the PHY response:
    ///    - `Supported`: record [`PowerState::LinkIdle`]; IO stays parked until demand wake.
    ///    - `Unsupported`: restore registers, disable `LinkIdle` without resetting via
    ///      [`DeviceManager::disable_link_idle`], reopen IO, and return `Ok(())`.
    ///    - `Err(e)`: disable `LinkIdle` until reboot and request PHY `Active` to roll back in
    ///      place, preserving dirty volatile write cache (UFS 4.0 section 13.5). On rollback
    ///      success, restore registers and reopen IO. If rollback fails, mark `LinkIdle` with
    ///      `needs_reset` and run [`Self::resume`].
    pub async fn enter_link_idle(&mut self) -> Result<(), UfsError> {
        let state = self.power();
        if !self.link_idle_available()
            || state.needs_reset
            || state.mode != PowerState::Active
            || !self.is_auto_hibernate_active()
        {
            return Ok(());
        }

        let start = zx::MonotonicInstant::get();
        let mut paused = self.pause_client_io(Admission::RequestWake);
        // Check `HCS.UCRDY` synchronously instead of waiting: a stalled AH8 transition would hold
        // `PowerGuard` and keep client IO paused across the full timeout.
        if !paused.is_parked_and_idle() || !paused.is_uic_command_ready() {
            return Ok(());
        }

        // The link is already hibernated by auto-hibernate before the PHY `LinkIdle` vote.
        // PHY contract forbids UFSHCI MMIO access in `LinkIdle`. Note `is_link_in_auto_hibernate`
        // cannot be read once register access is blocked.
        let vote_start = zx::MonotonicInstant::get();
        paused.block_register_access();
        match paused
            .set_phy_power_state(fufs_phy::PowerState::LinkIdle, PowerStep::PhyLinkIdle)
            .await
        {
            Ok(PhySupport::Unsupported) => {
                paused.allow_register_access();
                paused.disable_link_idle(Level::Info, "PHY does not support LinkIdle");
                Ok(())
            }
            Err(e) => {
                // Per `UfsPhy.SetPowerState` error semantics, the error does not tell whether the
                // PHY rolled back or was left in a lower-power state, so the caller must request
                // `Active` before accessing UFSHCI registers. Roll back in place to preserve
                // volatile write cache (UFS 4.0 section 13.5).
                log_transition(PowerState::Active, PowerState::LinkIdle, start, &Err(e));
                paused.disable_link_idle(Level::Error, e);
                match paused
                    .set_phy_power_state(fufs_phy::PowerState::Active, PowerStep::PhyActive)
                    .await
                {
                    Ok(_) => {
                        paused.allow_register_access();
                    }
                    Err(wake_err) => {
                        warn!(
                            err:% = wake_err;
                            "PHY Active rollback after failed LinkIdle failed; resetting hardware"
                        );
                        paused.set_state(PowerState::LinkIdle, true);
                        drop(paused);
                        self.resume().await;
                    }
                }
                Err(e)
            }
            Ok(PhySupport::Supported) => {
                // TODO(https://fxbug.dev/588007813): Also drop the interconnect bandwidth vote
                // during `LinkIdle` and restore it on wake.
                paused.set_state(PowerState::LinkIdle, false);
                paused.inspect().link_idle_count.add(1);
                record_elapsed_us(&paused.inspect().link_idle_latency_us, vote_start);
                log_transition(PowerState::Active, PowerState::LinkIdle, start, &Ok(()));
                Ok(())
            }
        }
    }

    async fn wake_phy_from_link_idle(&mut self) -> Result<(), UfsError> {
        let vote_start = zx::MonotonicInstant::get();
        if let Err(e) =
            self.set_phy_power_state(fufs_phy::PowerState::Active, PowerStep::PhyActive).await
        {
            self.disable_link_idle(Level::Error, e);
            return Err(e);
        }
        self.allow_register_access();
        record_elapsed_us(&self.inspect().link_active_latency_us, vote_start);
        Ok(())
    }

    /// Wakes the PHY from `LinkIdle` to `Active` and reopens client IO, staying in `LinkIdle` on
    /// error.
    ///
    /// Called only through [`Self::resume`], which resets the hardware on failure.
    async fn exit_link_idle(&mut self) -> Result<(), UfsError> {
        debug_assert_eq!(self.power().mode, PowerState::LinkIdle);
        let start = zx::MonotonicInstant::get();
        let res = self.wake_phy_from_link_idle().await;
        if res.is_ok() {
            self.set_state(PowerState::Active, false);
        }
        log_transition(PowerState::LinkIdle, PowerState::Active, start, &res);
        res
    }

    /// Places the device and link into runtime `Sleep` (`START STOP UNIT(Sleep)` plus link
    /// Hibernate) once idle, unless deferred for WriteBooster flush or urgent background ops.
    ///
    /// Returns `Ok(())` when `RuntimeSleep` is entered, deferred, or inapplicable. A sleep-entry
    /// failure latches `runtime_sleep_disabled` (as does a failed `RuntimeSleep` exit in
    /// [`Self::resume`] or [`Self::enter_suspend`]), whereas a failed wake from `LinkIdle`
    /// latches `link_idle_disabled` in [`Self::wake_phy_from_link_idle`]; all three reset through
    /// [`Self::resume`] at once.
    ///
    /// Also returns `Ok(())` and stays `Active` when client IO arrives before the device sleeps;
    /// the cache flush then stops before the next dirty LU.
    ///
    /// # Errors
    ///
    /// A deferral query error, or a `CheckCondition` or `Busy` cache flush error, occurs before the
    /// driver changes hardware state: it returns `Err(e)` and stays `Active` with client IO open.
    ///
    /// # Panics
    ///
    /// Any other flush error (such as `Timeout` or `IoError`) falls back to [`Self::resume`] while
    /// at least one regular LU is still dirty, which panics instead of resetting the hardware.
    pub async fn enter_runtime_sleep(&mut self) -> Result<(), UfsError> {
        let state = self.power();
        let mut from = state.mode;
        if !self.runtime_sleep_available()
            || state.needs_reset
            || !matches!(from, PowerState::Active | PowerState::LinkIdle)
        {
            return Ok(());
        }

        let start = zx::MonotonicInstant::get();
        let mut log_start = start;
        let mut paused = self.pause_client_io(Admission::RequestWake);
        if !paused.is_idle() {
            return Ok(());
        }
        let (failed_mode, e) = 'fail: {
            if from == PowerState::LinkIdle {
                if let Err(e) = paused.wake_phy_from_link_idle().await {
                    break 'fail (PowerState::LinkIdle, e);
                }
                // Hardware PHY clocks are now active while `IoGuard` keeps `RequestWake` closed.
                paused.set_state(PowerState::Active, false);
                log_transition(PowerState::LinkIdle, PowerState::Active, log_start, &Ok(()));
                from = PowerState::Active;
                log_start = zx::MonotonicInstant::get();
                if !paused.is_idle() {
                    return Ok(());
                }
            }
            match paused.should_defer_runtime_sleep().await {
                Ok(true) => return Ok(()),
                Ok(false) if !paused.is_idle() => return Ok(()),
                Err(e) => {
                    log_transition(from, PowerState::RuntimeSleep, log_start, &Err(e));
                    return Err(e);
                }
                Ok(false) => {}
            }
            match paused.flush_dirty_volatile_cache(true).await {
                // Client IO arrived before or during the flush: stay `Active` and let it run.
                Ok(false) => return Ok(()),
                Ok(true) if !paused.is_idle() => return Ok(()),
                Ok(true) => {}
                // `CheckCondition` and `Busy` carry a SCSI status, so the device answered and the
                // controller is healthy: stay `Active` and keep the cached writes.
                Err(e @ (UfsError::CheckCondition | UfsError::Busy)) => {
                    log_transition(from, PowerState::RuntimeSleep, log_start, &Err(e));
                    return Err(e);
                }
                Err(e) => break 'fail (PowerState::RuntimeSleep, e),
            }

            match paused.enter_sleep().await {
                Ok(()) => {
                    paused.set_state(PowerState::RuntimeSleep, false);
                    paused.inspect().runtime_sleep_count.add(1);
                    record_elapsed_us(&paused.inspect().runtime_sleep_enter_latency_us, start);
                    log_transition(from, PowerState::RuntimeSleep, log_start, &Ok(()));
                    return Ok(());
                }
                Err(e) => (PowerState::RuntimeSleep, e),
            }
        };
        log_transition(from, PowerState::RuntimeSleep, log_start, &Err(e));
        if failed_mode == PowerState::RuntimeSleep {
            // Latch runtime sleep off so a failing sleep entry is not retried; a LinkIdle wake
            // failure already latched `link_idle_disabled` in `wake_phy_from_link_idle`.
            paused.disable_runtime_sleep(e);
        }
        // Reset now so a half-parked link or device does not stay behind closed admission.
        paused.set_state(failed_mode, true);
        drop(paused);
        self.resume().await;
        Err(e)
    }
}

#[cfg(test)]
pub mod tests {
    use std::collections::VecDeque;
    use std::pin::{Pin, pin};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc as sync_mpsc;
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread;

    use diagnostics_assertions::assert_data_tree;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_hardware_inlineencryption as finlineencryption;
    use fidl_fuchsia_hardware_ufs as fufs;
    use fuchsia_async as fasync;
    use fuchsia_inspect::{self as inspect, reader as inspect_reader};
    use fuchsia_sync::Mutex;
    use futures::channel::oneshot;
    use futures::{TryStreamExt, poll};
    use mmio::{Mmio, Register, WritableRegister};
    use zerocopy::IntoBytes;

    use super::*;
    use crate::DriverMmio;
    use crate::constants::{
        AUTO_HIBERNATE_TIMER_US, LINK_STARTUP_ATTEMPTS, PA_ACTIVERXDATALANES, PA_ACTIVETXDATALANES,
        PA_AVAILRXDATALANES, PA_AVAILTXDATALANES, PA_CONNECTEDRXDATALANES, PA_CONNECTEDTXDATALANES,
        PA_MAXRXHSGEAR, PA_PWRMODE, RPMB_LUN, SCSI_RETRIES, START_STOP_POWER_CONDITION_SHIFT,
    };
    use crate::power_worker::tests::spawn_test_power_worker_with_timeouts;
    use crate::query::{QueryOpcode, RefClkFreq};
    use crate::quirks::HostQuirks;
    use crate::registers::{
        AutoHibernateIdleTimerReg, CapabilityReg, HostControllerEnableReg, HostControllerStatusReg,
        InterruptEnableReg, InterruptStatusReg, PowerModeStatus, UicCommandArgument1Reg,
        UicCommandArgument3Reg, UtrListRunStopReg,
    };
    use crate::request_list::{DataDirection, OverallCommandStatus, SlotState};
    use crate::scsi::{ScsiOpcode, ScsiStatus, SenseKey, StartStopPowerCondition};
    use crate::testing::fake_ufs::{
        CAP_AUTO_HIBERNATE_SUPPORT, FakeMmio, FakeUtp, HCS_ACTIVE_LINK, HCS_DEVICE_PRESENT,
        HCS_UIC_COMMAND_READY, complete_uic_command, hcs_power_mode_status, map_vmo, uic_hardware,
        uic_opcode, wait_until,
    };
    use crate::testing::{
        ADMIN_SLOT, MMIO_SIZE, OCS_SUCCESS, PAGE_SIZE, answer_admin_query, answer_admin_query_val,
        answer_admin_sync_cache, answer_admin_sync_cache_with, answer_link_startup_and_nop_out,
        answer_reinit_through_tur, answer_runtime_sleep_entry, answer_sleep_resume,
        answer_start_stop_unit, answer_start_stop_unit_with, answer_system_suspend, answer_uic,
        check_condition, complete_power_down_reinit, create_test_processor,
        create_test_processor_with_power_domain, create_unstarted_test_processor, delivered,
        expire_deadline, fake_phy, fake_phy_on_set_power, fake_phy_with_set_power, fake_utp,
        io_callback, reject_admin_query, scsi_response, slot_state, ufs_histogram_samples,
        wait_async, wait_for_any_doorbell,
    };
    use crate::transfer_request_processor::{ClientTransactionGuard, DataTransfer};
    use crate::uic::UicCommandOpcode;
    use crate::upiu::CommandUpiu;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PowerEvent {
        InitPhy,
        DropBandwidth,
        RestoreBandwidth,
        PhyState(fufs_phy::PowerState),
    }

    #[derive(Default)]
    pub struct TestPowerHooks {
        events: Arc<Mutex<Vec<PowerEvent>>>,
        init_phy_called: bool,
        init_phy_calls: Arc<AtomicUsize>,
        /// Results of successive `init_phy` calls; `Ok` once empty.
        init_phy_results: VecDeque<Result<(), UfsError>>,
        /// Optional callback invoked with the 1-based call count inside `init_phy`.
        on_init_phy: Option<Arc<dyn Fn(usize) + Send + Sync>>,
        drop_bandwidth_called: bool,
        drop_bandwidth_err: Option<UfsError>,
        restore_bandwidth_called: bool,
        /// Results of successive `restore_bus_bandwidth` calls; `Ok` once empty.
        restore_bandwidth_results: VecDeque<Result<(), UfsError>>,
    }

    impl TestPowerHooks {
        fn reset_calls(&mut self) {
            self.init_phy_called = false;
            self.drop_bandwidth_called = false;
            self.restore_bandwidth_called = false;
        }
    }

    impl PowerHooks for TestPowerHooks {
        fn init_phy(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
            let call = self.init_phy_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let hook = self.on_init_phy.clone();
            let res = self.init_phy_results.pop_front().unwrap_or(Ok(()));
            self.init_phy_called = true;
            self.events.lock().push(PowerEvent::InitPhy);
            async move {
                if let Some(hook) = hook {
                    hook(call);
                }
                res
            }
        }

        fn drop_bus_bandwidth(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
            async {
                self.drop_bandwidth_called = true;
                self.events.lock().push(PowerEvent::DropBandwidth);
                match self.drop_bandwidth_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
        }

        fn restore_bus_bandwidth(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
            async {
                self.restore_bandwidth_called = true;
                self.events.lock().push(PowerEvent::RestoreBandwidth);
                self.restore_bandwidth_results.pop_front().unwrap_or(Ok(()))
            }
        }
    }

    #[fuchsia::test]
    async fn test_sleep_suspend_and_resume_ordering() {
        let phy_powered = Arc::new(AtomicBool::new(true));
        let (mmio_vmo, processor) =
            create_test_processor_with_power_domain(Arc::clone(&phy_powered));
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let events = Arc::new(Mutex::new(Vec::<PowerEvent>::new()));
        let events_for_phy = Arc::clone(&events);
        let phy_powered_for_phy = Arc::clone(&phy_powered);
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_task = fasync::Task::spawn(async move {
            while let Some(req) = phy_stream.try_next().await.unwrap() {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        events_for_phy.lock().push(PowerEvent::PhyState(state));
                        phy_powered_for_phy
                            .store(state == fufs_phy::PowerState::Active, Ordering::Release);
                        responder.send(Ok(())).unwrap();
                    }
                    other => panic!("Unexpected UfsPhy request: {other:?}"),
                }
            }
        });

        let hardware = thread::spawn(move || {
            // 0. ClearFlag(WbBufferFlushEn) on admin slot before ClearFlag(BackgroundOpsEn) and
            //    START STOP UNIT.
            assert!(utp.wait_for_doorbell(ADMIN_SLOT), "ClearFlag(WbBufferFlushEn) not issued");
            let query: crate::query::QueryUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(query.opcode, QueryOpcode::ClearFlag as u8);
            assert_eq!(query.idn, Flag::WbBufferFlushEn as u8);
            assert_eq!(query.index, 1);
            let mut resp = query;
            resp.header.trans_type = crate::upiu::UpiuTransactionCode::QueryResponse as u8;
            utp.complete(ADMIN_SLOT, resp.as_bytes(), OCS_SUCCESS);

            // 1. ClearFlag(BackgroundOpsEn) on admin slot.
            answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);

            // 2. START STOP UNIT (Sleep) to the Device W-LUN, before DME_HIBERNATE_ENTER.
            let ssu_slot = wait_for_any_doorbell(&utp);
            assert_eq!(
                uic_opcode(&uic_regs),
                0,
                "DME_HIBERNATE_ENTER issued before START STOP UNIT"
            );
            let cmd: CommandUpiu = utp.request(ssu_slot);
            assert_eq!(cmd.header.lun, UFS_DEVICE_WLUN);
            assert_eq!(cmd.cdb[0], ScsiOpcode::StartStopUnit as u8);
            assert_eq!(
                cmd.cdb[4] >> START_STOP_POWER_CONDITION_SHIFT,
                StartStopPowerCondition::Sleep as u8
            );
            utp.complete(ssu_slot, scsi_response(ssu_slot, 0).as_bytes(), OCS_SUCCESS);

            // 3. DME_HIBERNATE_ENTER.
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateEnter as u32),
                "DME_HIBERNATE_ENTER not issued"
            );
            complete_uic_command(&mut uic_regs, 0, 0, |is: &mut InterruptStatusReg| {
                is.set_uic_hibernate_enter_status(true);
            });

            // 4. Resume: DME_HIBERNATE_EXIT before START STOP UNIT (Active).
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateExit as u32),
                "DME_HIBERNATE_EXIT not issued"
            );
            assert_eq!(utp.doorbell(), 0, "START STOP UNIT issued before DME_HIBERNATE_EXIT");
            complete_uic_command(&mut uic_regs, 0, 0, |is: &mut InterruptStatusReg| {
                is.set_uic_hibernate_exit_status(true);
            });

            // 5. START STOP UNIT (Active) + SetFlag(BackgroundOpsEn).
            answer_start_stop_unit(&mut utp, StartStopPowerCondition::Active);
            answer_admin_query(&mut utp, QueryOpcode::SetFlag, Flag::BackgroundOpsEn as u8);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        mgr.power_down_supported = false;
        mgr.flags.set(fufs::FlagType::WriteBoosterEn, true);
        mgr.flags.set(fufs::FlagType::WriteBoosterBufferFlushEn, true);
        mgr.write_booster_buffer_lun = 1;

        let hooks = TestPowerHooks { events: Arc::clone(&events), ..Default::default() };
        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks);
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));
        assert!(p.hooks().drop_bandwidth_called);
        assert!(!p.hooks().restore_bandwidth_called);
        assert!(!p.flags.wb_flush_enabled());
        assert_eq!(p.power().mode, PowerState::SystemSleep);
        assert!(!p.power().allows_client_io());
        assert_eq!(
            &*events.lock(),
            &[
                PowerEvent::PhyState(fufs_phy::PowerState::HibernateSleep),
                PowerEvent::DropBandwidth,
            ]
        );
        assert_data_tree!(inspector, root: {
            ufs: contains { controller: contains { LinkState: LinkState::Hibernate as u64 } }
        });
        // The PHY contract forbids register access in HibernateSleep, so interrupts are masked
        // and the interrupt thread is parked until `allow_register_access`. Inspect `AHIT` and
        // `IE` via `raw_regs` so `FakeMmio::unpowered_accesses()` strictly checks driver accesses.
        assert_eq!(p.register_access(), RegisterAccess::Blocked);
        let raw_regs = map_vmo(&mmio_vmo, MMIO_SIZE);
        assert_eq!(AutoHibernateIdleTimerReg::read(&raw_regs).0, 0);
        assert_eq!(InterruptEnableReg::read(&raw_regs).0, 0);
        assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);

        p.hooks_mut().reset_calls();
        p.resume().await;
        assert!(p.hooks().restore_bandwidth_called);
        assert!(!p.hooks().init_phy_called);
        assert!(!p.hooks().drop_bandwidth_called);
        assert_eq!(p.power().mode, PowerState::Active);
        assert!(p.power().allows_client_io());
        assert_eq!(p.register_access(), RegisterAccess::Reachable);
        assert_eq!(processor.controller().with_mmio(|m| m.unpowered_accesses()), 0);
        assert_ne!(processor.controller().with_mmio(|mmio| InterruptEnableReg::read(mmio).0), 0);
        assert_data_tree!(inspector, root: {
            ufs: contains { controller: contains { LinkState: LinkState::Active as u64 } }
        });
        assert_ne!(
            processor
                .controller()
                .with_mmio_unchecked(|mmio| AutoHibernateIdleTimerReg::read(mmio).0),
            0
        );
        assert_eq!(
            &*events.lock(),
            &[
                PowerEvent::PhyState(fufs_phy::PowerState::HibernateSleep),
                PowerEvent::DropBandwidth,
                PowerEvent::RestoreBandwidth,
                PowerEvent::PhyState(fufs_phy::PowerState::Active),
            ]
        );
        inspector.root().record(ufs_node);
        let hierarchy = inspect_reader::read(&inspector).await.unwrap();
        assert_eq!(ufs_histogram_samples(&hierarchy, "wake_latency_us"), 1);

        drop(p);
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_power_down_suspend_records_power_down_on_post_suspend_error() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.set_hce_stuck(true);
        });
        processor.controller().set_hce_timeout(zx::MonotonicDuration::from_millis(5));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            // 1. First suspend: HCE stays stuck at 1.
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            // 2. Resume resets the hardware once HCE is unstuck.
            complete_power_down_reinit(&mut utp, &mut uic_regs);
            // 3. Second suspend: HCE clears to 0, then dropping the bus vote fails.
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;

        // 1. When clearing `HCE` times out (`HCE == 1`), `enter_power_down` must not cut PHY power
        //    or bus votes (`ufs_phy.fidl` requires `HCE = 0` before `POWER_DOWN`), while still
        //    recording `PowerDown` and marking the hardware for reset.
        assert_eq!(p.suspend().await, Err(UfsError::Timeout));
        assert!(phy_calls.lock().is_empty());
        assert!(!p.hooks().drop_bandwidth_called);
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::PowerDown,
                admission: Admission::Wait,
                needs_reset: true,
            }
        );
        assert_eq!(p.register_access(), RegisterAccess::OffUnconfirmed);

        processor.controller().with_mmio_unchecked(|mmio| mmio.set_hce_stuck(false));
        p.hooks_mut().reset_calls();
        p.resume().await;
        assert_eq!(p.power().mode, PowerState::Active);

        // 2. Simulate the bus vote failing to drop after the controller is disabled and the PHY
        //    is in `PowerDown`; `PowerDown` must still be recorded and marked for a reset, so
        //    resume performs a full re-init.
        p.hooks_mut().reset_calls();
        p.hooks_mut().drop_bandwidth_err = Some(UfsError::IoError);
        let res = p.suspend().await;
        assert!(p.hooks().drop_bandwidth_called);
        assert_eq!(res, Err(UfsError::IoError));
        assert_eq!(
            &*phy_calls.lock(),
            &[fufs_phy::PowerState::Active, fufs_phy::PowerState::PowerDown]
        );
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::PowerDown,
                admission: Admission::Wait,
                needs_reset: true,
            }
        );
        assert_eq!(p.register_access(), RegisterAccess::Off);
        hardware.join().unwrap();

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_power_state_drives_client_io_admission() {
        let (_mmio_vmo, processor) = create_test_processor();
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            None,
            (),
        );
        let mut p = power.lock().await;
        assert!(p.power().allows_client_io());
        assert_eq!(p.power().admission, Admission::Allow);

        {
            let paused = p.pause_client_io(Admission::Wait);
            assert_eq!(paused.power().mode, PowerState::Active);
            assert!(!paused.power().allows_client_io());
            assert_eq!(paused.power().admission, Admission::Wait);
        }
        assert!(p.power().allows_client_io());

        for runtime in [PowerState::LinkIdle, PowerState::RuntimeSleep] {
            p.set_state(runtime, false);
            assert!(!p.power().allows_client_io());
            assert_eq!(p.power().admission, Admission::RequestWake);
            p.set_state(PowerState::Active, false);
        }

        p.set_state(PowerState::SystemSleep, false);
        assert!(!p.power().allows_client_io());
        assert_eq!(p.power().admission, Admission::Wait);
        assert_eq!(p.power().mode, PowerState::SystemSleep);
        assert!(p.arm_demand_wake());
        assert!(!p.arm_demand_wake());
        assert_eq!(p.power().admission, Admission::RequestWake);
        assert_eq!(p.power().mode, PowerState::SystemSleep);
        p.set_state(PowerState::Active, false);
        assert!(p.power().allows_client_io());
    }

    #[fuchsia::test]
    async fn test_failed_sleep_exit_falls_back_to_reset() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);

            // Resume: DME_HIBERNATE_EXIT fails with a UIC error, so `resume` resets the hardware
            // from scratch in the same call.
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateExit as u32),
                "DME_HIBERNATE_EXIT not issued"
            );
            complete_uic_command(&mut uic_regs, 1, 0, |is: &mut InterruptStatusReg| {
                is.set_uic_hibernate_exit_status(true);
            });
            complete_power_down_reinit(&mut utp, &mut uic_regs);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        processor.controller().record_inspect(&ufs_node);
        processor.record_inspect(&ufs_node);
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::SystemSleep);

        p.hooks_mut().reset_calls();
        p.resume().await;
        hardware.join().unwrap();
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(p.hooks().restore_bandwidth_called);
        assert!(p.hooks().init_phy_called);
        assert!(!p.hooks().drop_bandwidth_called);
        // The failed wake and the reset each set the PHY to `Active`.
        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::HibernateSleep,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::Active,
            ]
        );
        inspector.root().record(ufs_node);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                auto_hibern8_error_count: 1u64,
                power_suspended: false,
            }
        });

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_failed_suspend_resets_hardware_on_resume() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);

        let hardware = thread::spawn(move || {
            // 1. SystemSleep attempt where DME_HIBERNATE_ENTER fails.
            answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
            answer_start_stop_unit(&mut utp, StartStopPowerCondition::Sleep);
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateEnter as u32),
                "DME_HIBERNATE_ENTER not issued"
            );
            complete_uic_command(&mut uic_regs, 1, 0, |is: &mut InterruptStatusReg| {
                is.set_uic_hibernate_enter_status(true);
            });

            // 2. Resume resets the hardware from scratch; it starts with link startup, not
            //    DME_HIBERNATE_EXIT.
            complete_power_down_reinit(&mut utp, &mut uic_regs);

            // 3. PowerDown attempt where dropping the bus vote fails.
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        let power = PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
        let mut p = power.lock().await;

        // 1. A failed step stops the suspend without undoing earlier steps, keeps client IO paused,
        //    and marks the hardware for a reset; a repeated `suspend()` returns `Ok(())`.
        assert!(p.suspend().await.is_err());
        assert_eq!(p.suspend().await, Ok(()));
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::Wait,
                needs_reset: true,
            }
        );
        // The framework still suspends, so the controller is stopped (`HCE = 0`) while PHY power
        // and bus votes stay up for the device, which never confirmed `Sleep`.
        assert_eq!(p.register_access(), RegisterAccess::Off);
        assert!(!processor.controller().with_mmio_unchecked(|mmio| {
            HostControllerEnableReg::read(mmio).host_controller_enable()
        }));
        assert!(!p.hooks().drop_bandwidth_called);
        assert!(!p.power().allows_client_io());

        // 2. Resume resets the hardware instead of waking it from sleep.
        p.hooks_mut().reset_calls();
        p.resume().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(p.hooks().init_phy_called);

        // 3. A failed PowerDown power-off also marks the hardware for a reset.
        p.power_down_supported = true;
        p.hooks_mut().reset_calls();
        p.hooks_mut().drop_bandwidth_err = Some(UfsError::IoError);
        assert_eq!(p.suspend().await, Err(UfsError::IoError));
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::PowerDown,
                admission: Admission::Wait,
                needs_reset: true,
            }
        );

        inspector.root().record(ufs_node);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                suspend_failures: 2u64,
            }
        });

        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_failed_sleep_entry_after_phy_sleep_leaves_registers_untouched() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
            complete_power_down_reinit(&mut utp, &mut uic_regs);
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = false;

        // 1. Dropping bus bandwidth fails after the PHY entered `HibernateSleep`: the controller
        //    registers may be unclocked, so suspend must not try to stop the controller.
        let hooks =
            TestPowerHooks { drop_bandwidth_err: Some(UfsError::IoError), ..Default::default() };
        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks);
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Err(UfsError::IoError));
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::Wait,
                needs_reset: true,
            }
        );
        assert_eq!(p.register_access(), RegisterAccess::Blocked);
        assert!(processor.controller().with_mmio_unchecked(|mmio| {
            HostControllerEnableReg::read(mmio).host_controller_enable()
        }));
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::HibernateSleep]);

        // 2. Resume wakes the PHY, then stops and resets the controller from scratch.
        p.hooks_mut().reset_calls();
        p.resume().await;
        assert_eq!(p.power().mode, PowerState::Active);
        assert!(!p.power().needs_reset);
        assert!(p.hooks().init_phy_called);
        hardware.join().unwrap();

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_reset_stops_controller_when_device_init_is_rejected() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            answer_link_startup_and_nop_out(&mut utp, &mut uic_regs);
            reject_admin_query(&mut utp, QueryOpcode::SetFlag, Flag::DeviceInit as u8);
            assert_eq!(utp.doorbell(), 0);
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));
        assert_eq!(p.reset_hardware().await, Err(UfsError::IoError));
        hardware.join().unwrap();
        assert_eq!(p.register_access(), RegisterAccess::Off);

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    #[should_panic(expected = "UFS hardware reset failed during resume from DevicePowerState { \
                    mode: SystemSleep, admission: Wait, needs_reset: false } \
                    after 3 attempt(s): UFS I/O error")]
    async fn test_sleep_resume_panics_when_fallback_reset_fails() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);

        let _hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateExit as u32),
                "DME_HIBERNATE_EXIT not issued"
            );
            complete_uic_command(&mut uic_regs, 1, 0, |is: &mut InterruptStatusReg| {
                is.set_uic_hibernate_exit_status(true);
            });
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = false;
        let power = PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));

        p.hooks_mut().reset_calls();
        p.hooks_mut().restore_bandwidth_results =
            [Ok(()), Err(UfsError::IoError), Err(UfsError::IoError), Err(UfsError::IoError)].into();
        p.resume().await;
    }

    #[fuchsia::test]
    async fn test_stuck_scheduled_or_timeout_slot_blocks_suspend() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            let mut rsr = UtrListRunStopReg::from_raw(0);
            rsr.set_value(true);
            rsr.write(mmio);
        });
        processor.set_timeout(zx::MonotonicDuration::from_millis(5));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, 0);

        // 1. Ring data slot 0 and expire its stall deadline: slot 0 stays `Scheduled` (data slots
        //    are never aborted on elapsed time), and system suspend keeps waiting instead of
        //    giving up on a software timer, with new client IO still parked.
        let (completion, mut rx) = io_callback();
        processor.submit_io(0, ScsiOpcode::build_test_unit_ready_cdb(), None, completion);
        assert!(utp.wait_for_doorbell(0));
        expire_deadline(&processor, 0);
        processor.handle_expired_slots().await;
        assert_eq!(processor.request_list().lock().slot(0).unwrap().state, SlotState::Scheduled);
        assert_eq!(processor.data_timeout_logs(), 1);

        let mgr = DeviceManager::new(HostQuirks::default());
        let power = PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
        let mut p = power.lock().await;

        {
            let mut suspend_fut = pin!(p.suspend());
            assert_eq!(poll!(&mut suspend_fut), Poll::Pending);
            fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(20)))
                .await;
            assert_eq!(poll!(&mut suspend_fut), Poll::Pending);
            assert_eq!(processor.requests().power().admission, Admission::Wait);
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Free);
        }
        assert_eq!(p.power().mode, PowerState::Active);
        assert!(p.power().allows_client_io());

        utp.complete(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
        assert_eq!(delivered(&mut rx), Ok(()));

        // 2. Ring the admin slot with `UTRLDBR[31]` stuck at `1` and expire it -> transitions to
        //    `SlotState::Timeout`; system suspend then fails.
        let mut nop_fut = Box::pin(processor.send_nop_out());
        assert_eq!(poll!(&mut nop_fut), Poll::Pending);
        expire_deadline(&processor, ADMIN_SLOT);
        processor.handle_expired_slots().await;
        assert_eq!(nop_fut.await, Err(UfsError::Timeout));
        assert_eq!(
            processor.request_list().lock().slot(ADMIN_SLOT).unwrap().state,
            SlotState::Timeout
        );

        // START STOP UNIT needs the admin slot, so suspend fails and marks the hardware for a
        // reset on resume.
        assert_eq!(p.suspend().await, Err(UfsError::Timeout));
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::Wait,
                needs_reset: true,
            }
        );
        assert_eq!(p.register_access(), RegisterAccess::Off);
        assert_eq!(processor.busy_slot_count(), 0);
    }

    #[fuchsia::test]
    async fn test_suspend_hung_start_stop_unit_resets_hardware_on_resume() {
        for power_down_supported in [false, true] {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);

            let (ssu_rung_tx, ssu_rung_rx) = oneshot::channel();
            let (resume_tx, resume_rx) = sync_mpsc::channel();
            let hardware = thread::spawn(move || {
                answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
                assert!(utp.wait_for_doorbell(ADMIN_SLOT));
                let cmd: CommandUpiu = utp.request(ADMIN_SLOT);
                assert_eq!(cmd.header.lun, UFS_DEVICE_WLUN);
                assert_eq!(cmd.cdb[0], ScsiOpcode::StartStopUnit as u8);
                ssu_rung_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
                utp.clear_doorbell(ADMIN_SLOT);
                complete_power_down_reinit(&mut utp, &mut uic_regs);
            });

            let scope = fasync::Scope::new();
            let inspector = inspect::Inspector::default();
            let ufs_node = inspector.root().create_child("ufs");
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.auto_hibernate_timer_us = AUTO_HIBERNATE_TIMER_US;
            mgr.init_inspect(&ufs_node);
            mgr.power_down_supported = power_down_supported;
            inspector.root().record(ufs_node);

            let power =
                PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
            let mut p = power.lock().await;
            let suspend_res = {
                let mut suspend_fut = pin!(p.suspend());
                let mut ssu_rung_rx = pin!(ssu_rung_rx);
                loop {
                    let _ = poll!(&mut suspend_fut);
                    if poll!(&mut ssu_rung_rx).is_ready() {
                        break;
                    }
                    fasync::Timer::new(zx::MonotonicInstant::after(
                        zx::MonotonicDuration::from_millis(1),
                    ))
                    .await;
                }
                assert!(
                    wait_async(|| {
                        crate::testing::slot_state(&processor, ADMIN_SLOT) == SlotState::Scheduled
                    })
                    .await
                );
                expire_deadline(&processor, ADMIN_SLOT);
                let expire_processor = Arc::clone(&processor);
                scope.spawn(async move {
                    expire_processor.handle_expired_slots().await;
                });
                suspend_fut.await
            };

            // The suspend stops at the hung command: no link hibernate, no power-off, and the
            // hardware is marked for a reset with client IO paused.
            assert_eq!(suspend_res, Err(UfsError::Timeout));
            assert_eq!(processor.controller().with_mmio_unchecked(|mmio| mmio.utrlclr_writes()), 0);
            assert!(!p.hooks().drop_bandwidth_called);
            assert_data_tree!(inspector, root: {
                ufs: contains {
                    power_suspended: true,
                    suspend_failures: 1u64,
                }
            });
            let target =
                if power_down_supported { PowerState::PowerDown } else { PowerState::SystemSleep };
            assert_eq!(
                p.power(),
                DevicePowerState { mode: target, admission: Admission::Wait, needs_reset: true }
            );
            assert_eq!(p.register_access(), RegisterAccess::Off);
            assert_eq!(crate::testing::slot_state(&processor, ADMIN_SLOT), SlotState::Free);

            // Resume resets the controller, link, and device from scratch.
            resume_tx.send(()).unwrap();
            p.hooks_mut().reset_calls();
            p.resume().await;
            assert_eq!(p.power().mode, PowerState::Active);
            assert!(p.power().allows_client_io());
            assert_eq!(crate::testing::slot_state(&processor, ADMIN_SLOT), SlotState::Free);

            let _ = p.quiesce().await;
            scope.cancel().await;
            hardware.join().unwrap();
        }
    }

    #[fuchsia::test]
    async fn test_suspend_waits_for_overdue_data_slot_before_entering_power_down() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
        });

        let (completion, mut rx) = io_callback();
        let write_vmo = Arc::new(zx::Vmo::create(PAGE_SIZE).unwrap());
        processor.submit_io(
            0,
            ScsiOpcode::build_write_10_cdb(0, 1),
            Some(DataTransfer::write(write_vmo, 0, PAGE_SIZE as u32)),
            completion,
        );
        assert!(utp.wait_for_doorbell(0));
        expire_deadline(&processor, 0);
        processor.handle_expired_slots().await;
        assert_eq!(processor.data_timeout_logs(), 1);

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        mgr.power_down_supported = true;
        inspector.root().record(ufs_node);

        let power = PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
        let mut p = power.lock().await;
        {
            let mut suspend_fut = pin!(p.suspend());
            assert_eq!(poll!(&mut suspend_fut), Poll::Pending);
            fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(20)))
                .await;
            assert_eq!(poll!(&mut suspend_fut), Poll::Pending);
            assert_eq!(processor.requests().power().admission, Admission::Wait);
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Free);

            // Once the overdue data slot finishes, the drain completes, and suspend flushes dirty
            // LUN 0 and enters `PowerDown`.
            utp.complete(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
            let hardware = thread::spawn(move || {
                answer_admin_sync_cache(&mut utp, 0);
                answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            });
            assert_eq!(suspend_fut.await, Ok(()));
            hardware.join().unwrap();
        }
        assert_eq!(delivered(&mut rx), Ok(()));
        assert_eq!(p.power().mode, PowerState::PowerDown);
        assert!(!p.power().needs_reset);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                power_suspended: true,
                suspend_failures: 0u64,
            }
        });

        let _ = p.quiesce().await;
    }

    #[fuchsia::test]
    async fn test_admin_slot_timeout_fails_suspend_and_resume_resets_hardware() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);

        // Put the admin slot into SlotState::Timeout while all data slots 0..30 are Free.
        let mut nop = Box::pin(processor.send_nop_out());
        assert!(poll!(nop.as_mut()).is_pending());
        expire_deadline(&processor, ADMIN_SLOT);
        processor.handle_expired_slots().await;
        assert_eq!(nop.await, Err(UfsError::Timeout));
        assert_eq!(crate::testing::slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.auto_hibernate_timer_us = AUTO_HIBERNATE_TIMER_US;
        let power = PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
        let mut p = power.lock().await;
        assert!(p.is_admin_slot_timed_out());

        // START STOP UNIT needs the admin slot, so suspend fails before clearing AHIT and marks
        // the hardware for a reset.
        assert_eq!(p.suspend().await, Err(UfsError::Timeout));
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::Wait,
                needs_reset: true,
            }
        );
        assert_ne!(
            processor
                .controller()
                .with_mmio_unchecked(|mmio| AutoHibernateIdleTimerReg::read(mmio).0),
            0
        );

        // Resume disables the controller, which reclaims the admin slot, and resets from scratch.
        utp.clear_doorbell(ADMIN_SLOT);
        let hardware = thread::spawn(move || complete_power_down_reinit(&mut utp, &mut uic_regs));
        p.resume().await;
        hardware.join().unwrap();
        assert_eq!(p.power().mode, PowerState::Active);
        assert!(p.power().allows_client_io());
        assert_eq!(crate::testing::slot_state(&processor, ADMIN_SLOT), SlotState::Free);
        assert!(!p.is_admin_slot_timed_out());
    }

    #[fuchsia::test]
    async fn test_power_down_reset_propagates_restore_config_failure_and_stops_controller() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            answer_link_startup_and_nop_out(&mut utp, &mut uic_regs);
            answer_admin_query(&mut utp, QueryOpcode::SetFlag, Flag::DeviceInit as u8);
            answer_admin_query(&mut utp, QueryOpcode::ReadFlag, Flag::DeviceInit as u8);
            answer_start_stop_unit(&mut utp, StartStopPowerCondition::Active);
            answer_admin_query_val(
                &mut utp,
                QueryOpcode::ReadAttribute,
                Attribute::RefClkFreq as u8,
                RefClkFreq::Freq38_4MHz as u32,
            );
            assert!(wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeGet as u32));
            complete_uic_command(&mut uic_regs, 1, 0, |_| {});
            assert_eq!(utp.doorbell(), 0);
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));
        let res = p.reset_hardware().await;
        hardware.join().unwrap();
        assert_eq!(
            res,
            Err(UfsError::UicError { opcode: UicCommandOpcode::DmeGet as u8, code: 1 })
        );
        assert_eq!(p.register_access(), RegisterAccess::Off);

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_power_down_resume_retries_when_hs_switch_fails() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            // Attempt 1: reject the `PA_PWRMode` `DME_SET` with BUSY (0x09) so `restore_config`
            // fails attempt 1 inside `resume()`.
            answer_link_startup_and_nop_out(&mut utp, &mut uic_regs);
            answer_admin_query(&mut utp, QueryOpcode::SetFlag, Flag::DeviceInit as u8);
            answer_admin_query(&mut utp, QueryOpcode::ReadFlag, Flag::DeviceInit as u8);
            answer_start_stop_unit(&mut utp, StartStopPowerCondition::Active);
            answer_admin_query_val(
                &mut utp,
                QueryOpcode::ReadAttribute,
                Attribute::RefClkFreq as u8,
                RefClkFreq::Freq38_4MHz as u32,
            );
            loop {
                assert!(
                    wait_until(|| uic_opcode(&uic_regs) != 0),
                    "UIC command not issued on reset attempt 1"
                );
                let opcode = uic_opcode(&uic_regs);
                let attr = UicCommandArgument1Reg::read(&uic_regs).mib_attribute() as u16;
                let is_pwr_mode = opcode == UicCommandOpcode::DmeSet as u32 && attr == PA_PWRMODE;
                let value = match attr {
                    PA_AVAILTXDATALANES
                    | PA_AVAILRXDATALANES
                    | PA_CONNECTEDTXDATALANES
                    | PA_CONNECTEDRXDATALANES => 2,
                    PA_MAXRXHSGEAR => 4,
                    _ => 0,
                };
                let code = if is_pwr_mode { 0x09 } else { 0 };
                complete_uic_command(&mut uic_regs, code, value, |_| {});
                if is_pwr_mode {
                    break;
                }
            }
            // Attempt 2: full reset from `DME_LINKSTARTUP` succeeds in HS-G4.
            complete_power_down_reinit(&mut utp, &mut uic_regs);
            assert_eq!(utp.doorbell(), 0);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        mgr.power_down_supported = true;
        inspector.root().record(ufs_node);

        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));
        p.resume().await;
        hardware.join().unwrap();

        assert_eq!(p.power().mode, PowerState::Active);
        assert!(p.power().allows_client_io());
        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::PowerDown,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::PowerDown,
                fufs_phy::PowerState::Active,
            ]
        );
        assert_data_tree!(inspector, root: {
            ufs: contains {
                reset_failures: 1u64,
                needs_reset: false,
                controller: contains {
                    unipro: contains {
                        PA_TxGear: 4u64,
                        PA_RxGear: 4u64,
                    },
                },
            }
        });

        drop(p);
        drop(power);
        phy_task.await;
    }

    fn power_step_inspect(
        exec: &mut fasync::TestExecutor,
        inspector: &inspect::Inspector,
    ) -> String {
        let mut read_fut = pin!(inspect_reader::read(inspector));
        let Poll::Ready(Ok(hierarchy)) = exec.run_until_stalled(&mut read_fut) else {
            panic!("Inspect read stalled unexpectedly");
        };
        hierarchy
            .get_child("ufs")
            .and_then(|ufs| ufs.get_property("power_step"))
            .and_then(|prop| prop.string())
            .expect("missing root/ufs/power_step")
            .to_string()
    }

    #[fuchsia::test]
    fn test_run_power_step_inspect_and_stall_warnings() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let t0 = fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get());
        exec.set_fake_time(t0);

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let warnings = &mgr.power_step_stall_warning_count;

        assert_eq!(power_step_inspect(&mut exec, &inspector), POWER_STEP_IDLE);

        let (tx, rx) = oneshot::channel::<i32>();
        let mut fut = pin!(mgr.run_power_step(PowerStep::PhyActive, rx));
        assert!(exec.run_until_stalled(&mut fut).is_pending());
        assert_eq!(power_step_inspect(&mut exec, &inspector), "phy_active");
        assert_eq!(warnings.load(Ordering::Acquire), 0);

        exec.set_fake_time(
            t0 + (POWER_STEP_STALL_WARN - zx::MonotonicDuration::from_millis(1)).into(),
        );
        assert!(!exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut fut).is_pending());
        assert_eq!(warnings.load(Ordering::Acquire), 0);

        exec.set_fake_time(t0 + POWER_STEP_STALL_WARN.into());
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut fut).is_pending());
        assert_eq!(warnings.load(Ordering::Acquire), 1);

        exec.set_fake_time(t0 + (POWER_STEP_STALL_WARN + POWER_STEP_STALL_REPEAT).into());
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut fut).is_pending());
        assert_eq!(warnings.load(Ordering::Acquire), 2);
        assert_eq!(power_step_inspect(&mut exec, &inspector), "phy_active");

        tx.send(42).unwrap();
        assert_eq!(exec.run_until_stalled(&mut fut), Poll::Ready(Ok(42)));
        assert_eq!(power_step_inspect(&mut exec, &inspector), POWER_STEP_IDLE);

        // Dropping a pending step still resets Inspect `power_step` to `idle`.
        {
            let mut dropped =
                pin!(mgr.run_power_step(PowerStep::BusDrop, std::future::pending::<()>()));
            assert!(exec.run_until_stalled(&mut dropped).is_pending());
            assert_eq!(power_step_inspect(&mut exec, &inspector), "bus_drop");
        }
        assert_eq!(power_step_inspect(&mut exec, &inspector), POWER_STEP_IDLE);
        assert_eq!(fasync::TestExecutor::next_timer(), None);
    }

    #[fuchsia::test]
    fn test_power_down_stall_reports_power_step() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let t0 = fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get());
        exec.set_fake_time(t0);

        let phy_powered = Arc::new(AtomicBool::new(true));
        let (mmio_vmo, processor) =
            create_test_processor_with_power_domain(Arc::clone(&phy_powered));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);

        let (phy_tx, phy_rx) = oneshot::channel::<Result<(), i32>>();
        let phy_gate = Arc::new(Mutex::new(Some(phy_rx)));
        let phy_gate_srv = Arc::clone(&phy_gate);
        let phy_powered_srv = Arc::clone(&phy_powered);
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let _phy_task = fasync::Task::local(async move {
            while let Some(req) = phy_stream.try_next().await.unwrap() {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        let rx = phy_gate_srv.lock().take().unwrap();
                        let res = rx.await.unwrap();
                        if res.is_ok() {
                            phy_powered_srv
                                .store(state == fufs_phy::PowerState::Active, Ordering::Release);
                        }
                        let _ = responder.send(res);
                    }
                    other => panic!("Unexpected UfsPhy request: {other:?}"),
                }
            }
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let warnings = Arc::clone(&mgr.power_step_stall_warning_count);

        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let Poll::Ready(mut p) = exec.run_until_stalled(&mut pin!(power.lock())) else {
            panic!("uncontended power lock stalled");
        };

        let mut fut = pin!(p.suspend());
        let mut uic_completed = false;
        loop {
            if exec.run_until_stalled(&mut fut).is_ready() {
                panic!("expected PowerDown suspend to stall on UfsPhy");
            }
            if utp.doorbell() != 0 {
                let mut resp: crate::query::QueryUpiu = utp.request(ADMIN_SLOT);
                if resp.header.trans_type == crate::upiu::UpiuTransactionCode::QueryRequest as u8 {
                    resp.header.trans_type = crate::upiu::UpiuTransactionCode::QueryResponse as u8;
                    utp.complete(ADMIN_SLOT, resp.as_bytes(), OCS_SUCCESS);
                } else {
                    utp.complete(
                        ADMIN_SLOT,
                        scsi_response(resp.header.task_tag, 0).as_bytes(),
                        OCS_SUCCESS,
                    );
                }
                continue;
            }
            if !uic_completed && uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateEnter as u32
            {
                uic_completed = true;
                complete_uic_command(&mut uic_regs, 0, 0, |is| {
                    is.set_uic_command_completion_status(true);
                    is.set_uic_hibernate_enter_status(true);
                });
                if let Some(next) = fasync::TestExecutor::next_timer() {
                    exec.set_fake_time(next);
                    assert!(exec.wake_expired_timers());
                }
                continue;
            }
            break;
        }

        assert!(exec.run_until_stalled(&mut fut).is_pending());
        assert_eq!(power_step_inspect(&mut exec, &inspector), "phy_power_down");

        exec.set_fake_time(fasync::MonotonicInstant::now() + POWER_STEP_STALL_WARN.into());
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut fut).is_pending());
        assert_eq!(warnings.load(Ordering::Acquire), 1);

        phy_tx.send(Ok(())).unwrap();
        assert_eq!(exec.run_until_stalled(&mut fut), Poll::Ready(Ok(())));
        assert_eq!(power_step_inspect(&mut exec, &inspector), POWER_STEP_IDLE);
        assert!(!phy_powered.load(Ordering::Acquire));
        assert_eq!(fasync::TestExecutor::next_timer(), None);
    }

    #[fuchsia::test]
    async fn test_suspend_transitions_from_runtime_sleep_to_system_or_power_down() {
        // 1. PowerDown unsupported: RuntimeSleep upgrades to SystemSleep without hardware IO.
        {
            let (mmio_vmo, processor) = create_test_processor();
            processor
                .controller()
                .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
            processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
            let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

            let hardware = thread::spawn(move || {
                answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
                answer_sleep_resume(&mut utp, &mut uic_regs);
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_down_supported = false;
            let power = PowerControl::new(
                mgr,
                Arc::clone(&processor),
                Some(phy_proxy),
                TestPowerHooks::default(),
            );
            let mut p = power.lock().await;
            assert_eq!(p.enter_runtime_sleep().await, Ok(()));
            assert_eq!(p.power().mode, PowerState::RuntimeSleep);
            assert_eq!(p.suspend().await, Ok(()));
            assert_eq!(p.power().mode, PowerState::SystemSleep);
            assert_eq!(p.power().admission, Admission::Wait);
            assert!(!p.hooks().restore_bandwidth_called);

            p.resume().await;
            assert_eq!(p.power().mode, PowerState::Active);
            drop(p);
            drop(power);
            phy_task.await;
            hardware.join().unwrap();
        }

        // 2. PowerDown supported: RuntimeSleep wakes link, sends `START STOP UNIT` (`PowerDown`),
        //    and powers off.
        {
            let (mmio_vmo, processor) = create_test_processor();
            processor
                .controller()
                .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
            processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
            let (phy_proxy, phy_calls, suspend_state, phy_task) =
                fake_phy_recording_suspend_state(Arc::clone(&processor));

            let hardware = thread::spawn(move || {
                answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
                answer_uic(&mut uic_regs, UicCommandOpcode::DmeHibernateExit, |is| {
                    is.set_uic_hibernate_exit_status(true);
                });
                answer_start_stop_unit(&mut utp, StartStopPowerCondition::Active);
                answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
                answer_start_stop_unit(&mut utp, StartStopPowerCondition::PowerDown);
                answer_uic(&mut uic_regs, UicCommandOpcode::DmeHibernateEnter, |is| {
                    is.set_uic_hibernate_enter_status(true);
                });
                complete_power_down_reinit(&mut utp, &mut uic_regs);
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_down_supported = true;
            let power = PowerControl::new(
                mgr,
                Arc::clone(&processor),
                Some(phy_proxy),
                TestPowerHooks::default(),
            );
            let mut p = power.lock().await;
            assert_eq!(p.enter_runtime_sleep().await, Ok(()));
            assert_eq!(p.power().mode, PowerState::RuntimeSleep);
            assert_eq!(p.suspend().await, Ok(()));
            assert_eq!(
                *suspend_state.lock(),
                Some(DevicePowerState {
                    mode: PowerState::Active,
                    admission: Admission::Wait,
                    needs_reset: false,
                })
            );
            assert_eq!(p.power().mode, PowerState::PowerDown);
            assert!(p.register_access().is_off());

            p.resume().await;
            assert_eq!(p.power().mode, PowerState::Active);
            assert_eq!(
                &*phy_calls.lock(),
                &[
                    fufs_phy::PowerState::HibernateSleep,
                    fufs_phy::PowerState::Active,
                    fufs_phy::PowerState::PowerDown,
                    fufs_phy::PowerState::Active,
                ]
            );
            drop(p);
            drop(power);
            phy_task.await;
            hardware.join().unwrap();
        }
    }

    fn fake_phy_recording_suspend_state<M: Mmio + Send + Sync + 'static>(
        processor: Arc<TransferRequestProcessor<M>>,
    ) -> (
        fufs_phy::UfsPhyProxy,
        Arc<Mutex<Vec<fufs_phy::PowerState>>>,
        Arc<Mutex<Option<DevicePowerState>>>,
        fasync::Task<()>,
    ) {
        let suspend_state = Arc::new(Mutex::new(None));
        let suspend_state_clone = Arc::clone(&suspend_state);
        let (phy_proxy, phy_calls, phy_task) = fake_phy_on_set_power(0, move |state| {
            if matches!(
                state,
                fufs_phy::PowerState::HibernateSleep | fufs_phy::PowerState::PowerDown
            ) {
                *suspend_state_clone.lock() = Some(processor.requests().power());
            }
        });
        (phy_proxy, phy_calls, suspend_state, phy_task)
    }

    #[fuchsia::test]
    async fn test_suspend_transitions_from_link_idle_to_system_or_power_down() {
        // 1. PowerDown unsupported: LinkIdle wakes PHY to Active (with Admission::Wait) before
        //    entering SystemSleep, then resumes to Active.
        {
            let (mmio_vmo, processor) = create_test_processor();
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
            });
            processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, 0);
            let (phy_proxy, phy_calls, suspend_state, phy_task) =
                fake_phy_recording_suspend_state(Arc::clone(&processor));

            let hardware = thread::spawn(move || {
                answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
                answer_sleep_resume(&mut utp, &mut uic_regs);
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_down_supported = false;
            let power = PowerControl::new(
                mgr,
                Arc::clone(&processor),
                Some(phy_proxy),
                TestPowerHooks::default(),
            );
            let mut p = power.lock().await;
            assert_eq!(p.enter_link_idle().await, Ok(()));
            assert_eq!(p.power().mode, PowerState::LinkIdle);
            assert_eq!(p.suspend().await, Ok(()));
            assert_eq!(
                *suspend_state.lock(),
                Some(DevicePowerState {
                    mode: PowerState::Active,
                    admission: Admission::Wait,
                    needs_reset: false,
                })
            );
            assert_eq!(
                p.power(),
                DevicePowerState {
                    mode: PowerState::SystemSleep,
                    admission: Admission::Wait,
                    needs_reset: false,
                }
            );

            p.resume().await;
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert_eq!(
                &*phy_calls.lock(),
                &[
                    fufs_phy::PowerState::LinkIdle,
                    fufs_phy::PowerState::Active,
                    fufs_phy::PowerState::HibernateSleep,
                    fufs_phy::PowerState::Active,
                ]
            );
            drop(p);
            drop(power);
            phy_task.await;
            hardware.join().unwrap();
        }

        // 2. PowerDown supported: LinkIdle wakes PHY to Active (with Admission::Wait) before
        //    entering PowerDown, then resets on resume.
        {
            let (mmio_vmo, processor) = create_test_processor();
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
            });
            processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, 0);
            let (phy_proxy, phy_calls, suspend_state, phy_task) =
                fake_phy_recording_suspend_state(Arc::clone(&processor));

            let hardware = thread::spawn(move || {
                answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
                complete_reinit_after_ah8(&mut utp, &mut uic_regs);
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_down_supported = true;
            let power = PowerControl::new(
                mgr,
                Arc::clone(&processor),
                Some(phy_proxy),
                TestPowerHooks::default(),
            );
            let mut p = power.lock().await;
            assert_eq!(p.enter_link_idle().await, Ok(()));
            assert_eq!(p.power().mode, PowerState::LinkIdle);
            assert_eq!(p.suspend().await, Ok(()));
            assert_eq!(
                *suspend_state.lock(),
                Some(DevicePowerState {
                    mode: PowerState::Active,
                    admission: Admission::Wait,
                    needs_reset: false,
                })
            );
            assert_eq!(
                p.power(),
                DevicePowerState {
                    mode: PowerState::PowerDown,
                    admission: Admission::Wait,
                    needs_reset: false,
                }
            );
            assert!(p.register_access().is_off());

            p.resume().await;
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert_eq!(
                &*phy_calls.lock(),
                &[
                    fufs_phy::PowerState::LinkIdle,
                    fufs_phy::PowerState::Active,
                    fufs_phy::PowerState::PowerDown,
                    fufs_phy::PowerState::Active,
                ]
            );
            drop(p);
            drop(power);
            phy_task.await;
            hardware.join().unwrap();
        }

        // 3. Failed `SetPowerState(Active)` inside `wake_phy_from_link_idle()`: leaves
        //    `RegisterAccess::Blocked` untouched, skips MMIO in `stop_after_failed_suspend()`,
        //    marks `needs_reset`, and recovers via `reset_hardware()` on resume.
        {
            let phy_powered = Arc::new(AtomicBool::new(true));
            let (mmio_vmo, processor) =
                create_test_processor_with_power_domain(Arc::clone(&phy_powered));
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
            });
            processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, 0);
            let phy_powered_task = Arc::clone(&phy_powered);
            let (phy_proxy, phy_calls, phy_task) = fake_phy_on_set_power(1, move |state| {
                phy_powered_task.store(state == fufs_phy::PowerState::Active, Ordering::Release);
            });

            let hardware = thread::spawn(move || {
                complete_reinit_after_ah8(&mut utp, &mut uic_regs);
            });

            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                Some(phy_proxy),
                TestPowerHooks::default(),
            );
            let mut p = power.lock().await;
            assert_eq!(p.enter_link_idle().await, Ok(()));
            assert_eq!(p.power().mode, PowerState::LinkIdle);
            assert_eq!(p.suspend().await, Err(UfsError::PhyError(zx::Status::IO)));
            assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            assert_eq!(p.register_access(), RegisterAccess::Blocked);
            assert_eq!(
                p.power(),
                DevicePowerState {
                    mode: PowerState::SystemSleep,
                    admission: Admission::Wait,
                    needs_reset: true,
                }
            );

            p.resume().await;
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert_eq!(p.register_access(), RegisterAccess::Reachable);
            assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            assert_eq!(
                &*phy_calls.lock(),
                &[
                    fufs_phy::PowerState::LinkIdle,
                    fufs_phy::PowerState::Active,
                    fufs_phy::PowerState::Active,
                ]
            );
            drop(p);
            drop(power);
            phy_task.await;
            hardware.join().unwrap();
        }
    }

    #[fuchsia::test]
    async fn test_enter_link_idle_skips_when_hcs_not_in_ah8() {
        let (mmio_vmo, processor) = create_test_processor();
        let _uic_regs = uic_hardware(&mmio_vmo, HCS_ACTIVE_LINK);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        );
        let mut p = power.lock().await;
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::Active);
        assert!(p.power().allows_client_io());
        assert!(phy_calls.lock().is_empty());

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    fn test_enter_link_idle_skips_immediately_when_ucrdy_clear() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (mmio_vmo, processor) = create_test_processor();
        let mut uic_regs = uic_hardware(&mmio_vmo, 0);
        // Clear `HCS.UCRDY` while keeping the link in auto-hibernate (`!HCS.DP && !HCS.UTRLRDY`).
        uic_regs.store32(HostControllerStatusReg::OFFSET, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_calls = Arc::new(Mutex::new(Vec::new()));
        let phy_calls_task = Arc::clone(&phy_calls);
        let _phy_task = fasync::Task::local(async move {
            while let Some(fufs_phy::UfsPhyRequest::SetPowerState { state, responder }) =
                phy_stream.try_next().await.unwrap()
            {
                phy_calls_task.lock().push(state);
                let _ = responder.send(Ok(()));
            }
        });

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        );
        let Poll::Ready(mut p) = exec.run_until_stalled(&mut pin!(power.lock())) else {
            panic!("uncontended power lock stalled");
        };
        assert_eq!(exec.run_until_stalled(&mut pin!(p.enter_link_idle())), Poll::Ready(Ok(())));
        assert_eq!(fasync::TestExecutor::next_timer(), None);
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(phy_calls.lock().is_empty());
    }

    #[fuchsia::test]
    async fn test_enter_and_exit_link_idle() {
        let (mmio_vmo, processor) = create_test_processor();
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), ());
        let mut p = power.lock().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::LinkIdle,
                admission: Admission::RequestWake,
                needs_reset: false,
            }
        );
        // PHY contract forbids UFSHCI MMIO accesses while in LinkIdle.
        assert!(!p.register_access().is_reachable());
        // Calling enter_link_idle again while already in LinkIdle is a no-op.
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::LinkIdle);
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::LinkIdle]);

        p.resume().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(p.register_access().is_reachable());
        assert_eq!(
            &*phy_calls.lock(),
            &[fufs_phy::PowerState::LinkIdle, fufs_phy::PowerState::Active]
        );
        inspector.root().record(ufs_node);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                link_idle: false,
                link_idle_count: 1u64,
                link_vote_error_count: 0u64,
            }
        });
        let hierarchy = inspect_reader::read(&inspector).await.unwrap();
        assert_eq!(ufs_histogram_samples(&hierarchy, "link_idle_latency_us"), 1);
        assert_eq!(ufs_histogram_samples(&hierarchy, "link_active_latency_us"), 1);

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_admin_slot_timeout_skips_link_idle_and_sleep_without_mmio() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let mut nop = Box::pin(processor.send_nop_out());
        assert!(poll!(nop.as_mut()).is_pending());
        expire_deadline(&processor, ADMIN_SLOT);
        processor.handle_expired_slots().await;
        assert_eq!(nop.await, Err(UfsError::Timeout));
        assert_eq!(crate::testing::slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);

        // A timed-out admin slot keeps the processor busy so LinkIdle is skipped.
        assert!(!processor.requests().is_idle());
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power(), DevicePowerState::ACTIVE);

        // enter_runtime_sleep also skips without polling MMIO.
        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(phy_calls.lock().is_empty());

        utp.clear_doorbell(ADMIN_SLOT);
        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_enter_and_exit_runtime_sleep_records_latency_histograms() {
        let (mmio_vmo, processor) = create_test_processor();
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            answer_sleep_resume(&mut utp, &mut uic_regs);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::RuntimeSleep,
                admission: Admission::RequestWake,
                needs_reset: false,
            }
        );
        assert_data_tree!(inspector, root: {
            ufs: contains {
                runtime_sleeping: true,
                runtime_sleep_count: 1u64,
            }
        });

        p.resume().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert_eq!(
            &*phy_calls.lock(),
            &[fufs_phy::PowerState::HibernateSleep, fufs_phy::PowerState::Active]
        );
        assert_data_tree!(inspector, root: {
            ufs: contains {
                runtime_sleeping: false,
                runtime_sleep_count: 1u64,
            }
        });

        let hierarchy = inspect_reader::read(&inspector).await.unwrap();
        assert_eq!(ufs_histogram_samples(&hierarchy, "runtime_sleep_enter_latency_us"), 1);
        assert_eq!(ufs_histogram_samples(&hierarchy, "runtime_sleep_wake_latency_us"), 1);
        assert_eq!(ufs_histogram_samples(&hierarchy, "wake_latency_us"), 0);

        drop(p);
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_enter_link_idle_commits_with_client_parked_during_phy_call() {
        let (mmio_vmo, processor) = create_test_processor();
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);

        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_calls = Arc::new(Mutex::new(Vec::new()));
        let phy_calls_task = Arc::clone(&phy_calls);
        let processor_for_phy = Arc::clone(&processor);
        let phy_task = fasync::Task::spawn(async move {
            let mut client = None;
            while let Some(fufs_phy::UfsPhyRequest::SetPowerState { state, responder }) =
                phy_stream.try_next().await.unwrap()
            {
                phy_calls_task.lock().push(state);
                if state == fufs_phy::PowerState::LinkIdle {
                    // A client parks on paused client IO admission while the PHY
                    // SetPowerState(LinkIdle) FIDL call is in flight.
                    let mut waiter = Box::pin(processor_for_phy.begin_client_transaction());
                    assert!(poll!(waiter.as_mut()).is_pending());
                    client = Some(waiter);
                }
                let _ = responder.send(Ok(()));
            }
            drop(client);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        processor.record_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), ());
        let mut p = power.lock().await;
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::LinkIdle);
        assert!(!p.power().allows_client_io());
        assert!(p.processor.requests().needs_wake());
        assert_data_tree!(inspector, root: {
            ufs: contains {
                link_idle: true,
                link_idle_count: 1u64,
                wake_needed: true,
            }
        });
        p.resume().await;
        assert_eq!(p.power().mode, PowerState::Active);
        assert!(p.power().allows_client_io());
        assert_eq!(
            &*phy_calls.lock(),
            &[fufs_phy::PowerState::LinkIdle, fufs_phy::PowerState::Active]
        );
        assert_data_tree!(inspector, root: {
            ufs: contains {
                link_idle: false,
                link_idle_count: 1u64,
                wake_needed: false,
            }
        });

        drop(p);
        drop(power);
        phy_task.await;
    }

    pub fn complete_reinit_after_ah8(utp: &mut FakeUtp, uic_regs: &mut crate::DriverMmio) {
        assert!(
            wait_until(|| uic_opcode(uic_regs) == UicCommandOpcode::DmeLinkStartup as u32),
            "DmeLinkStartup not issued"
        );
        let hcs = uic_regs.load32(HostControllerStatusReg::OFFSET)
            | hcs_power_mode_status(PowerModeStatus::PowerLocal)
            | HCS_DEVICE_PRESENT;
        uic_regs.store32(HostControllerStatusReg::OFFSET, hcs);
        complete_power_down_reinit(utp, uic_regs);
    }

    pub fn fake_failing_link_idle_phy(
        phy_powered: Arc<AtomicBool>,
        fail_active: usize,
    ) -> (fufs_phy::UfsPhyProxy, Arc<Mutex<Vec<fufs_phy::PowerState>>>, fasync::Task<()>) {
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_calls = Arc::new(Mutex::new(Vec::new()));
        let phy_calls_task = Arc::clone(&phy_calls);
        let phy_task = fasync::Task::spawn(async move {
            let mut active_failures_left = fail_active;
            while let Some(req) = phy_stream.try_next().await.unwrap() {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        phy_calls_task.lock().push(state);
                        match state {
                            fufs_phy::PowerState::LinkIdle => {
                                phy_powered.store(false, Ordering::Release);
                                let _ = responder.send(Err(zx::Status::IO.into_raw()));
                            }
                            fufs_phy::PowerState::Active if active_failures_left > 0 => {
                                // Keep clocks gated when the Active vote fails.
                                active_failures_left -= 1;
                                let _ = responder.send(Err(zx::Status::IO.into_raw()));
                            }
                            _ => {
                                phy_powered.store(
                                    state == fufs_phy::PowerState::Active,
                                    Ordering::Release,
                                );
                                let _ = responder.send(Ok(()));
                            }
                        }
                    }
                    fufs_phy::UfsPhyRequest::Init { responder, .. } => {
                        let _ = responder.send(Ok(()));
                    }
                    fufs_phy::UfsPhyRequest::PrePowerModeChange { responder } => {
                        let _ = responder.send(Ok(()));
                    }
                    other => panic!("Unexpected UfsPhy request: {other:?}"),
                }
            }
        });
        (phy_proxy, phy_calls, phy_task)
    }

    #[fuchsia::test]
    async fn test_failed_link_idle_exit_falls_back_to_reset() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let mut uic_regs = uic_hardware(&mmio_vmo, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(1);

        let hardware = thread::spawn(move || {
            complete_reinit_after_ah8(&mut utp, &mut uic_regs);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::LinkIdle);
        p.resume().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(p.register_access().is_reachable());
        assert!(p.link_idle_disabled());
        assert!(!p.link_idle_available());
        assert!(!p.runtime_sleep_disabled());
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::LinkIdle,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::Active,
            ]
        );
        inspector.root().record(ufs_node);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                link_idle: false,
                link_idle_disabled: true,
                runtime_sleep_disabled: false,
                link_vote_error_count: 1u64,
            }
        });

        drop(p);
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_failed_link_idle_wake_in_runtime_sleep_disables_link_idle_not_sleep() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let mut uic_regs = uic_hardware(&mmio_vmo, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(1);

        let hardware = thread::spawn(move || {
            complete_reinit_after_ah8(&mut utp, &mut uic_regs);
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            answer_sleep_resume(&mut utp, &mut uic_regs);
        });

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::LinkIdle);
        assert_eq!(p.enter_runtime_sleep().await, Err(UfsError::PhyError(zx::Status::IO)));
        assert!(p.link_idle_disabled());
        assert!(!p.link_idle_available());
        assert!(!p.runtime_sleep_disabled());
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::RuntimeSleep);
        p.resume().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);

        drop(p);
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    #[should_panic(expected = "UFS hardware reset failed during resume from DevicePowerState { \
                    mode: LinkIdle, admission: RequestWake, needs_reset: false } \
                    after 3 attempt(s): UFS PHY error: IO")]
    async fn test_link_idle_resume_panics_when_fallback_reset_fails() {
        let (mmio_vmo, processor) = create_test_processor();
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let (phy_proxy, _phy_calls, _phy_task) = fake_phy(1 + HARDWARE_RESET_ATTEMPTS as usize);

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::LinkIdle);
        p.resume().await;
    }

    #[fuchsia::test]
    async fn test_failed_runtime_sleep_entry_resets_and_serves_client_io() {
        let (mmio_vmo, processor) = create_test_processor();
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_admin_query_val(
                &mut utp,
                QueryOpcode::ReadAttribute,
                Attribute::BackgroundOpStatus as u8,
                0,
            );
            answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
            answer_start_stop_unit(&mut utp, StartStopPowerCondition::Sleep);
            // Fail DME_HIBERNATE_ENTER during runtime sleep entry.
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateEnter as u32),
                "DME_HIBERNATE_ENTER not issued"
            );
            complete_uic_command(&mut uic_regs, 1, 0, |_| {});
            // `enter_runtime_sleep` resets immediately via `resume()`.
            complete_power_down_reinit(&mut utp, &mut uic_regs);
            // Subsequent client IO proceeds without parking.
            let slot = wait_for_any_doorbell(&utp);
            utp.complete(slot, scsi_response(slot, 0).as_bytes(), OCS_SUCCESS);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let power = Arc::new(PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        ));
        {
            let mut p = power.lock().await;
            assert_eq!(
                p.enter_runtime_sleep().await,
                Err(UfsError::UicError {
                    opcode: UicCommandOpcode::DmeHibernateEnter as u8,
                    code: 1,
                })
            );
            assert!(p.runtime_sleep_disabled());
            assert_data_tree!(inspector, root: {
                ufs: contains {
                    link_idle_disabled: false,
                    runtime_sleep_disabled: true,
                }
            });
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert_eq!(
                processor
                    .begin_client_transaction()
                    .await
                    .unwrap()
                    .send_scsi_command(0, ScsiOpcode::build_test_unit_ready_cdb(), None)
                    .await,
                Ok(())
            );
            // Latched off: subsequent runtime sleep attempts (direct or via PowerWorker) skip
            // without issuing `START STOP UNIT` (`Sleep`).
            assert!(!p.runtime_sleep_available());
            assert_eq!(p.enter_runtime_sleep().await, Ok(()));
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
        }
        hardware.join().unwrap();

        let scope = fasync::Scope::new();
        let worker = spawn_test_power_worker_with_timeouts(
            &scope,
            Arc::clone(&power),
            zx::MonotonicDuration::from_millis(5),
            zx::MonotonicDuration::from_millis(5),
        );
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(30)))
            .await;
        assert_eq!(power.lock().await.power(), DevicePowerState::ACTIVE);
        assert_eq!(
            processor.controller().with_mmio(|m| crate::registers::UtrListDoorBellReg::read(m).0),
            0
        );

        worker.shutdown().await;
        scope.cancel().await;
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_failed_runtime_sleep_exit_disables_runtime_sleep_only() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            // 1. Enter `SystemSleep` cleanly, then fail `DME_HIBERNATE_EXIT` on resume; `resume()`
            //    resets hardware without disabling runtime sleep.
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateExit as u32),
                "SystemSleep DME_HIBERNATE_EXIT not issued"
            );
            complete_uic_command(&mut uic_regs, 1, 0, |is: &mut InterruptStatusReg| {
                is.set_uic_hibernate_exit_status(true);
            });
            complete_power_down_reinit(&mut utp, &mut uic_regs);

            // 2. Enter `RuntimeSleep` cleanly, then fail `DME_HIBERNATE_EXIT` on wake; `resume()`
            //    must latch `runtime_sleep_disabled` before resetting the hardware so future idle
            //    periods do not loop on `reset_hardware`.
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateExit as u32),
                "RuntimeSleep DME_HIBERNATE_EXIT not issued"
            );
            complete_uic_command(&mut uic_regs, 1, 0, |is: &mut InterruptStatusReg| {
                is.set_uic_hibernate_exit_status(true);
            });
            complete_power_down_reinit(&mut utp, &mut uic_regs);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;

        assert_eq!(p.suspend().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::SystemSleep);
        p.resume().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(!p.runtime_sleep_disabled());
        assert_data_tree!(inspector, root: {
            ufs: contains {
                link_idle_disabled: false,
                runtime_sleep_disabled: false,
            }
        });

        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::RuntimeSleep);
        p.resume().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(p.runtime_sleep_disabled());
        assert!(!p.runtime_sleep_available());
        assert_data_tree!(inspector, root: {
            ufs: contains {
                link_idle_disabled: false,
                runtime_sleep_disabled: true,
            }
        });
        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        assert_eq!(p.power(), DevicePowerState::ACTIVE);

        hardware.join().unwrap();
        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    fn test_link_idle_reports_power_step() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get()));

        let (mmio_vmo, processor) = create_test_processor();
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);

        let (phy_tx, phy_rx) = oneshot::channel::<Result<(), i32>>();
        let phy_gate = Arc::new(Mutex::new(Some(phy_rx)));
        let phy_gate_srv = Arc::clone(&phy_gate);
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let _phy_task = fasync::Task::local(async move {
            while let Some(req) = phy_stream.try_next().await.unwrap() {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        assert_eq!(state, fufs_phy::PowerState::LinkIdle);
                        let rx = phy_gate_srv.lock().take().unwrap();
                        let _ = responder.send(rx.await.unwrap());
                    }
                    other => panic!("Unexpected UfsPhy request: {other:?}"),
                }
            }
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let warnings = Arc::clone(&mgr.power_step_stall_warning_count);

        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), ());
        let Poll::Ready(mut p) = exec.run_until_stalled(&mut pin!(power.lock())) else {
            panic!("uncontended power lock stalled");
        };

        let mut fut = pin!(p.enter_link_idle());
        assert!(exec.run_until_stalled(&mut fut).is_pending());
        assert_eq!(power_step_inspect(&mut exec, &inspector), "phy_link_idle");

        exec.set_fake_time(fasync::MonotonicInstant::now() + POWER_STEP_STALL_WARN.into());
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut fut).is_pending());
        assert_eq!(warnings.load(Ordering::Acquire), 1);

        phy_tx.send(Ok(())).unwrap();
        assert_eq!(exec.run_until_stalled(&mut fut), Poll::Ready(Ok(())));
        assert_eq!(processor.requests().power().mode, PowerState::LinkIdle);
        assert_eq!(power_step_inspect(&mut exec, &inspector), POWER_STEP_IDLE);
        assert_eq!(fasync::TestExecutor::next_timer(), None);
    }

    #[fuchsia::test]
    async fn test_link_idle_unavailable_without_cap_autoh8() {
        // 1. PHY-equipped controller without `CAP.AUTOH8`: `configure_auto_hibernate()` clears
        //    `auto_hibernate_timer_us = 0`, so `link_idle_available()` is false immediately.
        let (mmio_vmo, processor) = create_test_processor();
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        );
        {
            let mut p = power.lock().await;
            assert!(!p.configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US));
            assert_eq!(p.auto_hibernate_timer_us, 0);
            assert!(!p.link_idle_available());
            assert_eq!(p.enter_link_idle().await, Ok(()));
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert!(phy_calls.lock().is_empty());
        }
        drop(power);
        phy_task.await;

        // 2. With `CAP.AUTOH8` supported, `link_idle_available()` stays true across
        //    `enter_runtime_sleep()` (which clears `AHIT`) and `resume()` restores `AHIT`.
        let (mmio_vmo, processor) = create_test_processor();
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);
        let hardware = thread::spawn(move || {
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            answer_sleep_resume(&mut utp, &mut uic_regs);
        });
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        );
        {
            let mut p = power.lock().await;
            assert!(p.configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US));
            assert_eq!(p.auto_hibernate_timer_us, AUTO_HIBERNATE_TIMER_US);
            assert!(p.link_idle_available());

            assert_eq!(p.enter_runtime_sleep().await, Ok(()));
            assert_eq!(p.power().mode, PowerState::RuntimeSleep);
            assert!(!p.is_auto_hibernate_active());
            assert!(p.link_idle_available());

            p.resume().await;
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert!(p.link_idle_available());
            assert_ne!(
                processor.controller().with_mmio(|mmio| AutoHibernateIdleTimerReg::read(mmio).0),
                0
            );
        }
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_suspend_from_runtime_sleep_to_power_down_latches_disable_on_exit_sleep_failure() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            // Fail `DME_HIBERNATE_EXIT` inside `exit_sleep()` during `RuntimeSleep -> PowerDown`.
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateExit as u32),
                "DME_HIBERNATE_EXIT not issued during RuntimeSleep -> PowerDown suspend"
            );
            complete_uic_command(&mut uic_regs, 1, 0, |is: &mut InterruptStatusReg| {
                is.set_uic_hibernate_exit_status(true);
            });
            complete_power_down_reinit(&mut utp, &mut uic_regs);
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::RuntimeSleep);

        assert_eq!(
            p.suspend().await,
            Err(UfsError::UicError { opcode: UicCommandOpcode::DmeHibernateExit as u8, code: 1 })
        );
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::PowerDown,
                admission: Admission::Wait,
                needs_reset: true,
            }
        );
        assert!(p.runtime_sleep_disabled());

        p.resume().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(p.runtime_sleep_disabled());
        assert!(!p.runtime_sleep_available());
        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        assert_eq!(p.power(), DevicePowerState::ACTIVE);

        drop(p);
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    struct CountingWake(AtomicBool);
    impl Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[fuchsia::test]
    async fn test_resume_exhausts_retries_without_waking_parked_io() {
        struct FailingInitHooks {
            init_calls: Arc<AtomicUsize>,
        }
        impl PowerHooks for FailingInitHooks {
            async fn init_phy(&mut self) -> Result<(), UfsError> {
                self.init_calls.fetch_add(1, Ordering::SeqCst);
                Err(UfsError::IoError)
            }
        }

        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        mgr.power_down_supported = true;
        inspector.root().record(ufs_node);

        let init_calls = Arc::new(AtomicUsize::new(0));
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            FailingInitHooks { init_calls: Arc::clone(&init_calls) },
        );
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));
        hardware.join().unwrap();

        let (sync_completion, mut sync_rx) = io_callback();
        let blocked_io = {
            let processor = Arc::clone(&processor);
            thread::spawn(move || {
                processor.submit_io(
                    0,
                    ScsiOpcode::build_test_unit_ready_cdb(),
                    None,
                    sync_completion,
                );
            })
        };
        assert!(wait_until(|| processor.requests().blocked_on_admission() == 1));

        let async_woken = Arc::new(CountingWake(AtomicBool::new(false)));
        let async_waker = std::task::Waker::from(Arc::clone(&async_woken));
        let mut async_cx = std::task::Context::from_waker(&async_waker);
        let mut async_waiter = Box::pin(processor.begin_client_transaction());
        assert!(async_waiter.as_mut().poll(&mut async_cx).is_pending());
        assert_eq!(processor.requests().blocked_on_admission(), 2);

        assert_eq!(
            p.try_resume().await,
            Err((
                DevicePowerState {
                    mode: PowerState::PowerDown,
                    admission: Admission::Wait,
                    needs_reset: false,
                },
                HARDWARE_RESET_ATTEMPTS,
                UfsError::IoError,
            ))
        );

        assert_eq!(init_calls.load(Ordering::SeqCst), HARDWARE_RESET_ATTEMPTS as usize);
        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::PowerDown,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::PowerDown,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::PowerDown,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::Active,
            ]
        );
        assert_eq!(p.register_access(), RegisterAccess::Off);
        // Parked client submitters must stay blocked until the panic kills the driver host so
        // they cannot race ahead of the panic and fail writes with `ZX_ERR_IO`.
        assert!(!async_woken.0.load(Ordering::SeqCst));
        assert_eq!(processor.requests().blocked_on_admission(), 2);
        assert!(matches!(sync_rx.try_recv(), Ok(None)));
        assert_data_tree!(inspector, root: {
            ufs: contains {
                reset_failures: u64::from(HARDWARE_RESET_ATTEMPTS),
            }
        });

        // Unblock the parked OS thread so it exits cleanly before joining.
        assert_eq!(p.quiesce().await, Ok(()));
        assert!(async_woken.0.load(Ordering::SeqCst));
        blocked_io.join().unwrap();
        assert!(matches!(
            sync_rx.try_recv(),
            Ok(Some(crate::transfer_request_processor::ScsiOutcome::Fail(UfsError::IoError)))
        ));
        drop(async_waiter);

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_resume_aborts_immediately_on_off_unconfirmed() {
        struct StuckHceInitHooks {
            processor: Arc<TransferRequestProcessor<crate::testing::fake_ufs::FakeMmio>>,
            init_calls: Arc<AtomicUsize>,
        }
        impl PowerHooks for StuckHceInitHooks {
            async fn init_phy(&mut self) -> Result<(), UfsError> {
                self.init_calls.fetch_add(1, Ordering::SeqCst);
                self.processor.controller().with_mmio_unchecked(|mmio| mmio.set_hce_stuck(true));
                Err(UfsError::IoError)
            }
        }

        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        processor.controller().set_hce_timeout(zx::MonotonicDuration::from_millis(5));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        mgr.power_down_supported = true;
        inspector.root().record(ufs_node);

        let init_calls = Arc::new(AtomicUsize::new(0));
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            StuckHceInitHooks {
                processor: Arc::clone(&processor),
                init_calls: Arc::clone(&init_calls),
            },
        );
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));
        hardware.join().unwrap();

        assert_eq!(
            p.try_resume().await,
            Err((
                DevicePowerState {
                    mode: PowerState::PowerDown,
                    admission: Admission::Wait,
                    needs_reset: false,
                },
                1,
                UfsError::IoError,
            ))
        );

        assert_eq!(init_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::PowerDown,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::Active,
            ]
        );
        assert_eq!(p.register_access(), RegisterAccess::OffUnconfirmed);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                reset_failures: 1u64,
            }
        });

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    #[should_panic(expected = "Refusing UFS hardware reset")]
    async fn test_dirty_cache_refusal_precedes_unconfirmed_stop_after_failed_finish_resume() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs_local = HCS_UIC_COMMAND_READY
            | HCS_DEVICE_PRESENT
            | hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs_local);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
        });
        processor.controller().set_hce_timeout(zx::MonotonicDuration::from_millis(5));
        complete_non_fua_write(&processor, &mut utp, 0, false);

        let hardware = thread::spawn(move || {
            // `exit_sleep()` succeeds. Leave `finish_resume`'s `fBackgroundOpsEn` query
            // unanswered so the test can expire and quarantine `ADMIN_SLOT`.
            answer_uic(&mut uic_regs, UicCommandOpcode::DmeHibernateExit, |is| {
                is.set_uic_hibernate_exit_status(true);
            });
            answer_start_stop_unit(&mut utp, StartStopPowerCondition::Active);
            assert!(utp.wait_for_doorbell(ADMIN_SLOT));
            let query: crate::query::QueryUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(query.opcode, QueryOpcode::SetFlag as u8);
            assert_eq!(query.idn, Flag::BackgroundOpsEn as u8);
        });

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            None,
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        // Model a dirty LU that is asleep with `needs_reset` clear.
        p.set_state(PowerState::RuntimeSleep, false);
        p.block_register_access();
        let mut resume_fut = Box::pin(p.resume());
        while !hardware.is_finished() {
            assert!(poll!(resume_fut.as_mut()).is_pending());
            fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(1)))
                .await;
        }
        hardware.join().unwrap();
        // `HCE` stays set, so the controller stop after the failed `finish_resume` cannot be
        // confirmed. The resume must still end in the dirty-cache refusal, not in the
        // reset-failure panic.
        processor.controller().with_mmio_unchecked(|mmio| mmio.set_hce_stuck(true));
        expire_deadline(&processor, ADMIN_SLOT);
        processor.handle_expired_slots().await;
        resume_fut.await;
    }

    #[fuchsia::test]
    async fn test_resume_blocks_registers_before_active_vote_from_reachable() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);

        // Allow `exit_sleep`'s first `Active` vote so registers become `Reachable`, then fail
        // every fallback `reset_hardware` `Active` vote.
        let (phy_proxy, mut stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_task = fasync::Task::local(async move {
            let mut active_calls = 0usize;
            while let Ok(Some(req)) = stream.try_next().await {
                if let fufs_phy::UfsPhyRequest::SetPowerState { state, responder } = req {
                    let res = if state == fufs_phy::PowerState::Active {
                        active_calls += 1;
                        if active_calls == 1 { Ok(()) } else { Err(zx::Status::IO.into_raw()) }
                    } else {
                        Ok(())
                    };
                    let _ = responder.send(res);
                }
            }
        });

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateExit as u32),
                "DME_HIBERNATE_EXIT not issued"
            );
            complete_uic_command(&mut uic_regs, 1, 0, |is: &mut InterruptStatusReg| {
                is.set_uic_hibernate_exit_status(true);
            });
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = false;
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));

        assert_eq!(
            p.try_resume().await,
            Err((
                DevicePowerState {
                    mode: PowerState::SystemSleep,
                    admission: Admission::Wait,
                    needs_reset: false,
                },
                HARDWARE_RESET_ATTEMPTS,
                UfsError::PhyError(zx::Status::IO),
            ))
        );

        hardware.join().unwrap();
        assert_eq!(p.register_access(), RegisterAccess::Blocked);
        assert_eq!(
            processor.controller().with_mmio_unchecked(|mmio| InterruptEnableReg::read(mmio).0),
            0
        );

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_enter_link_idle_unsupported_keeps_interrupts_enabled_and_latches_disable() {
        let (mmio_vmo, processor) = create_test_processor();
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);

        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_calls = Arc::new(Mutex::new(Vec::new()));
        let phy_calls_task = Arc::clone(&phy_calls);
        let phy_task = fasync::Task::spawn(async move {
            while let Some(fufs_phy::UfsPhyRequest::SetPowerState { state, responder }) =
                phy_stream.try_next().await.unwrap()
            {
                phy_calls_task.lock().push(state);
                let _ = responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
            }
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), ());
        {
            let mut p = power.lock().await;
            p.enable_interrupts();
            let ie_before = processor.controller().with_mmio(|m| InterruptEnableReg::read(m).0);
            assert_ne!(ie_before, 0);

            assert_eq!(p.enter_link_idle().await, Ok(()));
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert!(p.register_access().is_reachable());
            assert_eq!(
                processor.controller().with_mmio(|m| InterruptEnableReg::read(m).0),
                ie_before
            );
            assert!(p.link_idle_disabled());
            assert!(!p.link_idle_available());
            assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::LinkIdle]);
        }
        assert_data_tree!(inspector, root: {
            ufs: contains {
                link_idle: false,
                link_idle_disabled: true,
                runtime_sleep_disabled: false,
                link_vote_error_count: 0u64,
            }
        });
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_failed_link_idle_vote_rolls_back_in_place_without_reset() {
        let phy_powered = Arc::new(AtomicBool::new(true));
        let (mmio_vmo, processor) =
            create_test_processor_with_power_domain(Arc::clone(&phy_powered));
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let (phy_proxy, phy_calls, phy_task) =
            fake_failing_link_idle_phy(Arc::clone(&phy_powered), 0);

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        {
            let mut p = power.lock().await;
            p.enable_interrupts();
            let ie_before = processor.controller().with_mmio(|m| InterruptEnableReg::read(m).0);
            assert_eq!(p.enter_link_idle().await, Err(UfsError::PhyError(zx::Status::IO)));
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert!(p.register_access().is_reachable());
            assert_eq!(
                processor.controller().with_mmio(|m| InterruptEnableReg::read(m).0),
                ie_before
            );
            assert!(p.link_idle_disabled());
            assert!(!p.link_idle_available());
            assert!(!p.runtime_sleep_disabled());
            assert!(!p.hooks().init_phy_called);
            assert_eq!(p.enter_link_idle().await, Ok(()));
            assert_eq!(
                &*phy_calls.lock(),
                &[fufs_phy::PowerState::LinkIdle, fufs_phy::PowerState::Active]
            );
            assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        }
        assert_data_tree!(inspector, root: {
            ufs: contains {
                link_idle: false,
                link_idle_disabled: true,
                runtime_sleep_disabled: false,
                link_vote_error_count: 1u64,
            }
        });
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_failed_link_idle_vote_resets_when_phy_active_rollback_fails() {
        let phy_powered = Arc::new(AtomicBool::new(true));
        let (mmio_vmo, processor) =
            create_test_processor_with_power_domain(Arc::clone(&phy_powered));
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let mut uic_regs = uic_hardware(&mmio_vmo, 0);
        let (phy_proxy, phy_calls, phy_task) =
            fake_failing_link_idle_phy(Arc::clone(&phy_powered), 1);

        let hardware = thread::spawn(move || {
            complete_reinit_after_ah8(&mut utp, &mut uic_regs);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        {
            let mut p = power.lock().await;
            assert_eq!(p.enter_link_idle().await, Err(UfsError::PhyError(zx::Status::IO)));
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert!(p.register_access().is_reachable());
            assert!(p.link_idle_disabled());
            assert!(!p.link_idle_available());
            assert!(p.hooks().init_phy_called);
            assert_eq!(
                &*phy_calls.lock(),
                &[
                    fufs_phy::PowerState::LinkIdle,
                    fufs_phy::PowerState::Active,
                    fufs_phy::PowerState::Active,
                ]
            );
            assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        }
        assert_data_tree!(inspector, root: {
            ufs: contains {
                link_idle: false,
                link_idle_disabled: true,
                runtime_sleep_disabled: false,
                link_vote_error_count: 2u64,
            }
        });
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    fn answer_uic_power_mode_attempt(uic_regs: &mut DriverMmio, peer_gear: u32) {
        loop {
            assert!(wait_until(|| uic_opcode(uic_regs) != 0), "UIC power-mode command not issued");
            let opcode = uic_opcode(uic_regs);
            let attr = UicCommandArgument1Reg::read(uic_regs).mib_attribute() as u16;
            let value = match attr {
                PA_AVAILTXDATALANES
                | PA_AVAILRXDATALANES
                | PA_CONNECTEDTXDATALANES
                | PA_CONNECTEDRXDATALANES => 2,
                PA_MAXRXHSGEAR => {
                    if opcode == UicCommandOpcode::DmePeerGet as u32 {
                        peer_gear
                    } else {
                        4
                    }
                }
                _ => 0,
            };
            let is_pwr_mode = opcode == UicCommandOpcode::DmeSet as u32 && attr == PA_PWRMODE;
            complete_uic_command(uic_regs, 0, value, |is| {
                if is_pwr_mode {
                    is.set_uic_power_mode_status(true);
                }
            });
            if is_pwr_mode {
                break;
            }
        }
    }

    fn answer_reset_hardware_with_peer_gear(
        utp: &mut FakeUtp,
        uic_regs: &mut DriverMmio,
        peer_gear: u32,
    ) {
        answer_link_startup_and_nop_out(utp, uic_regs);
        answer_admin_query(utp, QueryOpcode::SetFlag, Flag::DeviceInit as u8);
        answer_admin_query(utp, QueryOpcode::ReadFlag, Flag::DeviceInit as u8);
        answer_start_stop_unit(utp, StartStopPowerCondition::Active);
        answer_admin_query_val(
            utp,
            QueryOpcode::ReadAttribute,
            Attribute::RefClkFreq as u8,
            RefClkFreq::Freq38_4MHz as u32,
        );
        answer_uic_power_mode_attempt(uic_regs, peer_gear);
        answer_admin_query(utp, QueryOpcode::WriteAttribute, Attribute::ActiveIccLevel as u8);
        crate::testing::answer_tur(utp, crate::constants::UFS_DEVICE_WLUN);
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum BringUpFailStep {
        LinkStartupNoDevice,
        NopOut,
        NopOutTimeout,
        DeviceInit,
        DeviceInitTimeout,
        StartStopCheckCondition,
        ReadDescriptors,
        InvalidGeometryMaxLu,
        UniProAttributes,
        PowerModeDmeSet,
        PowerModeUpmcrs,
        UnitDescriptorTimeout,
        UnitDescriptorMalformed,
    }

    #[derive(Clone, Copy)]
    pub struct FakeBringUpLink {
        pub avail_tx: u32,
        pub avail_rx: u32,
        pub conn_tx: u32,
        pub conn_rx: u32,
        pub fail_step: Option<BringUpFailStep>,
        pub power_on_wp_en: bool,
        pub manufacturer_id: u16,
    }

    impl FakeBringUpLink {
        pub fn healthy() -> Self {
            Self {
                avail_tx: 2,
                avail_rx: 2,
                conn_tx: 2,
                conn_rx: 2,
                fail_step: None,
                power_on_wp_en: false,
                manufacturer_id: 0,
            }
        }
    }

    pub struct BringUpTrace {
        pub uic_regs: DriverMmio,
        pub link_startups: usize,
        pub attempt_cmds: Vec<(usize, u32, u16, u32)>,
        pub nop_out_attempts: Vec<usize>,
        pub command_attempts: Vec<usize>,
        pub wp_en_sets: Vec<usize>,
    }

    /// Expires `ADMIN_SLOT` immediately and wakes `run_io_timeout_task` without shortening
    /// timeouts for healthy commands in the same test.
    fn expire_admin_slot(processor: &TransferRequestProcessor<crate::testing::fake_ufs::FakeMmio>) {
        processor.request_list().lock().slot_mut(ADMIN_SLOT).unwrap().deadline =
            Some(zx::MonotonicInstant::get() - zx::MonotonicDuration::from_seconds(1));
        processor.set_timeout(processor.command_timeout());
    }

    /// Drives full UTP + UIC initial bring-up and an optional reset retry until `done` is set.
    ///
    /// Derives the current attempt from `init_phy_calls`, so a failure as early as `UfsPhy.Init`
    /// or `DME_LINKSTARTUP` still moves the fake on to `attempts[1]` for the retry.
    pub fn spawn_bring_up_hardware(
        utp: FakeUtp,
        uic_regs: DriverMmio,
        attempts: [FakeBringUpLink; 2],
        init_phy_calls: Arc<AtomicUsize>,
        done: Arc<AtomicBool>,
    ) -> thread::JoinHandle<BringUpTrace> {
        spawn_bring_up_hardware_with_expire(utp, uic_regs, attempts, init_phy_calls, done, None)
    }

    fn spawn_bring_up_hardware_with_expire(
        mut utp: FakeUtp,
        mut uic_regs: DriverMmio,
        attempts: [FakeBringUpLink; 2],
        init_phy_calls: Arc<AtomicUsize>,
        done: Arc<AtomicBool>,
        expire_processor: Option<Arc<TransferRequestProcessor<crate::testing::fake_ufs::FakeMmio>>>,
    ) -> thread::JoinHandle<BringUpTrace> {
        use crate::constants::{
            LU_ENABLED, MAX_NUMBER_LU_8, PA_GRANULARITY, PA_HIBERN8TIME, PA_REMOTEVERINFO,
            PA_TACTIVATE,
        };
        use crate::descriptors::{
            DescriptorType, DeviceDescriptor, GeometryDescriptor, UnitDescriptor,
        };
        use crate::query::QueryUpiu;
        use crate::upiu::UpiuTransactionCode;
        use zerocopy::byteorder::big_endian::{U16, U32, U64};

        thread::spawn(move || {
            let mut attempt_idx = 0usize;
            let mut link_startups = 0usize;
            let mut attempt_cmds = Vec::new();
            let mut nop_out_attempts = Vec::new();
            let mut command_attempts = Vec::new();
            let mut wp_en_sets = Vec::new();
            let mut timed_out_slot_attempt = None;
            let sync_attempt =
                |utp: &mut FakeUtp,
                 attempt_idx: &mut usize,
                 timed_out_slot_attempt: &mut Option<usize>| {
                    let next_attempt = init_phy_calls
                        .load(Ordering::SeqCst)
                        .saturating_sub(1)
                        .min(attempts.len() - 1);
                    if next_attempt != *attempt_idx {
                        *attempt_idx = next_attempt;
                        // Controller reset (`HCE = 0 -> 1`) clears `UTRLDBR` before link startup.
                        utp.clear_doorbell(ADMIN_SLOT);
                        *timed_out_slot_attempt = None;
                    }
                };
            loop {
                sync_attempt(&mut utp, &mut attempt_idx, &mut timed_out_slot_attempt);
                let mut handled = false;
                if (utp.doorbell() & (1 << ADMIN_SLOT)) != 0
                    && timed_out_slot_attempt != Some(attempt_idx)
                {
                    handled = true;
                    let cfg = attempts[attempt_idx];
                    let tx_code = utp.read_ucd(ADMIN_SLOT, 0, 1)[0] & 0x3F;
                    if tx_code == UpiuTransactionCode::NopOut as u8 {
                        nop_out_attempts.push(attempt_idx);
                        if cfg.fail_step == Some(BringUpFailStep::NopOutTimeout) {
                            // Leave `UTRLDBR[ADMIN_SLOT]` asserted so `run_io_timeout_task` expires
                            // the slot and the `HCE = 0` before the retry must clear it.
                            timed_out_slot_attempt = Some(attempt_idx);
                            if let Some(processor) = expire_processor.as_deref() {
                                expire_admin_slot(processor);
                            }
                        } else {
                            let mut resp = crate::testing::nop_in(ADMIN_SLOT);
                            if cfg.fail_step == Some(BringUpFailStep::NopOut) {
                                resp.header.response = 1;
                            }
                            utp.complete(ADMIN_SLOT, resp.as_bytes(), OCS_SUCCESS);
                        }
                    } else if tx_code == UpiuTransactionCode::Command as u8 {
                        command_attempts.push(attempt_idx);
                        let resp =
                            if cfg.fail_step == Some(BringUpFailStep::StartStopCheckCondition) {
                                crate::testing::check_condition(
                                    ADMIN_SLOT,
                                    crate::scsi::SenseKey::IllegalRequest as u8,
                                )
                            } else {
                                scsi_response(ADMIN_SLOT, 0)
                            };
                        utp.complete(ADMIN_SLOT, resp.as_bytes(), OCS_SUCCESS);
                    } else if tx_code == UpiuTransactionCode::QueryRequest as u8 {
                        let req: QueryUpiu = utp.request(ADMIN_SLOT);
                        if req.opcode == QueryOpcode::SetFlag as u8
                            && req.idn == Flag::DeviceInit as u8
                            && cfg.fail_step == Some(BringUpFailStep::DeviceInitTimeout)
                        {
                            timed_out_slot_attempt = Some(attempt_idx);
                            if let Some(processor) = expire_processor.as_deref() {
                                expire_admin_slot(processor);
                            }
                            continue;
                        }
                        if req.opcode == QueryOpcode::ReadDescriptor as u8
                            && req.idn == DescriptorType::Unit as u8
                            && req.index == 0
                            && cfg.fail_step == Some(BringUpFailStep::UnitDescriptorTimeout)
                        {
                            timed_out_slot_attempt = Some(attempt_idx);
                            if let Some(processor) = expire_processor.as_deref() {
                                expire_admin_slot(processor);
                            }
                            continue;
                        }
                        let mut resp = req;
                        resp.header.trans_type = UpiuTransactionCode::QueryResponse as u8;
                        resp.header.response = 0;
                        if req.opcode == QueryOpcode::SetFlag as u8
                            && req.idn == Flag::DeviceInit as u8
                            && cfg.fail_step == Some(BringUpFailStep::DeviceInit)
                        {
                            resp.header.response = 1;
                        } else if req.opcode == QueryOpcode::SetFlag as u8
                            && req.idn == Flag::PowerOnWpEn as u8
                        {
                            wp_en_sets.push(attempt_idx);
                        } else if req.opcode == QueryOpcode::ReadFlag as u8 {
                            let val = if req.idn == Flag::PowerOnWpEn as u8 {
                                u32::from(cfg.power_on_wp_en)
                            } else {
                                0
                            };
                            resp.value = U32::new(val);
                        } else if req.opcode == QueryOpcode::ReadAttribute as u8
                            && req.idn == Attribute::RefClkFreq as u8
                        {
                            resp.value = U32::new(RefClkFreq::Freq38_4MHz as u32);
                        } else if req.opcode == QueryOpcode::ReadAttribute as u8
                            && req.idn == Attribute::CurrentPowerMode as u8
                        {
                            resp.value = U32::new(UfsPowerMode::Active as u32);
                        } else if req.opcode == QueryOpcode::ReadDescriptor as u8 {
                            if req.idn == DescriptorType::Unit as u8 {
                                if req.index == 0
                                    && cfg.fail_step
                                        == Some(BringUpFailStep::UnitDescriptorMalformed)
                                {
                                    resp.length = U16::new(1);
                                } else if req.index == 0 {
                                    let unit = UnitDescriptor {
                                        length: std::mem::size_of::<UnitDescriptor>() as u8,
                                        descriptor_idn: DescriptorType::Unit as u8,
                                        lu_enable: LU_ENABLED,
                                        logical_block_size: 12,
                                        logical_block_count: U64::new(1024),
                                        ..Default::default()
                                    };
                                    let bytes = unit.as_bytes();
                                    resp.command_data[..bytes.len()].copy_from_slice(bytes);
                                    resp.length = U16::new(bytes.len() as u16);
                                } else {
                                    resp.header.response = 0xFC;
                                }
                            } else if cfg.fail_step == Some(BringUpFailStep::ReadDescriptors) {
                                resp.header.response = 1;
                            } else {
                                let bytes = if req.idn == DescriptorType::Device as u8 {
                                    DeviceDescriptor {
                                        length: std::mem::size_of::<DeviceDescriptor>() as u8,
                                        descriptor_idn: DescriptorType::Device as u8,
                                        manufacturer_id: U16::new(cfg.manufacturer_id),
                                        ..Default::default()
                                    }
                                    .as_bytes()
                                    .to_vec()
                                } else {
                                    let max_number_lu = if cfg.fail_step
                                        == Some(BringUpFailStep::InvalidGeometryMaxLu)
                                    {
                                        2
                                    } else {
                                        MAX_NUMBER_LU_8
                                    };
                                    GeometryDescriptor {
                                        length: std::mem::size_of::<GeometryDescriptor>() as u8,
                                        descriptor_idn: DescriptorType::Geometry as u8,
                                        max_number_lu,
                                        ..Default::default()
                                    }
                                    .as_bytes()
                                    .to_vec()
                                };
                                resp.command_data[..bytes.len()].copy_from_slice(&bytes);
                                resp.length = U16::new(bytes.len() as u16);
                            }
                        }
                        utp.complete(ADMIN_SLOT, resp.as_bytes(), OCS_SUCCESS);
                    } else {
                        panic!("Unexpected admin UPIU transaction code {tx_code:#x}");
                    }
                }
                let opcode = uic_opcode(&uic_regs);
                if opcode != 0 {
                    // ORDERING: reload `init_phy_calls` after observing `UICCMD` so a retry that
                    // issued `DME_LINKSTARTUP` after the top-of-loop load uses the new attempt.
                    std::sync::atomic::fence(Ordering::SeqCst);
                    sync_attempt(&mut utp, &mut attempt_idx, &mut timed_out_slot_attempt);
                    handled = true;
                    if opcode == UicCommandOpcode::DmeLinkStartup as u32 {
                        link_startups += 1;
                        let cfg = attempts[attempt_idx];
                        let mut hcs = uic_regs.load32(HostControllerStatusReg::OFFSET);
                        if cfg.fail_step == Some(BringUpFailStep::LinkStartupNoDevice) {
                            hcs &= !HCS_DEVICE_PRESENT;
                        } else {
                            hcs |= HCS_DEVICE_PRESENT;
                        }
                        uic_regs.store32(HostControllerStatusReg::OFFSET, hcs);
                        complete_uic_command(&mut uic_regs, 0, 0, |_| {});
                    } else {
                        let attr = UicCommandArgument1Reg::read(&uic_regs).mib_attribute() as u16;
                        let arg3 = UicCommandArgument3Reg::read(&uic_regs).value();
                        attempt_cmds.push((attempt_idx, opcode, attr, arg3));
                        let cfg = attempts[attempt_idx];
                        if opcode == UicCommandOpcode::DmeGet as u32
                            && attr == PA_REMOTEVERINFO
                            && cfg.fail_step == Some(BringUpFailStep::UniProAttributes)
                        {
                            complete_uic_command(&mut uic_regs, 1, 0, |_| {});
                        } else {
                            let value = match attr {
                                PA_AVAILTXDATALANES => cfg.avail_tx,
                                PA_AVAILRXDATALANES => cfg.avail_rx,
                                PA_CONNECTEDTXDATALANES => cfg.conn_tx,
                                PA_CONNECTEDRXDATALANES => cfg.conn_rx,
                                PA_MAXRXHSGEAR => 4,
                                PA_TACTIVATE => 2,
                                PA_GRANULARITY => 6,
                                PA_HIBERN8TIME => 10,
                                _ => 0,
                            };
                            let is_pwr_mode =
                                opcode == UicCommandOpcode::DmeSet as u32 && attr == PA_PWRMODE;
                            if is_pwr_mode
                                && cfg.fail_step == Some(BringUpFailStep::PowerModeDmeSet)
                            {
                                complete_uic_command(&mut uic_regs, 2, 0, |_| {});
                                continue;
                            }
                            if is_pwr_mode {
                                let status =
                                    if cfg.fail_step == Some(BringUpFailStep::PowerModeUpmcrs) {
                                        PowerModeStatus::PowerErrorCap
                                    } else {
                                        PowerModeStatus::PowerLocal
                                    };
                                let hcs = (uic_regs.load32(HostControllerStatusReg::OFFSET)
                                    & !(0x7 << 8))
                                    | hcs_power_mode_status(status);
                                uic_regs.store32(HostControllerStatusReg::OFFSET, hcs);
                            }
                            complete_uic_command(&mut uic_regs, 0, value, |is| {
                                if is_pwr_mode {
                                    is.set_uic_power_mode_status(true);
                                }
                            });
                        }
                    }
                }
                if !handled {
                    if done.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(std::time::Duration::from_micros(50));
                }
            }
            BringUpTrace {
                uic_regs,
                link_startups,
                attempt_cmds,
                nop_out_attempts,
                command_attempts,
                wp_en_sets,
            }
        })
    }

    fn inspected_manager() -> (inspect::Inspector, DeviceManager) {
        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        (inspector, mgr)
    }

    async fn assert_quarantined<H: PowerHooks>(
        p: &mut PowerGuard<'_, crate::testing::fake_ufs::FakeMmio, H>,
        processor: &TransferRequestProcessor<crate::testing::fake_ufs::FakeMmio>,
    ) {
        assert_eq!(p.quiesce().await, Err(UfsError::Timeout));
        let list = processor.request_list().lock();
        assert!(list.io_buffer().is_pinned());
        assert!(list.request_slots().iter().all(|s| s.command_descriptor_io.is_pinned()));
    }

    struct BringUpRun {
        res: Result<Vec<DiscoveredUnit>, UfsError>,
        trace: BringUpTrace,
        inspector: inspect::Inspector,
        init_phy_calls: Arc<AtomicUsize>,
        processor: Arc<TransferRequestProcessor<crate::testing::fake_ufs::FakeMmio>>,
        power: PowerControl<crate::testing::fake_ufs::FakeMmio, TestPowerHooks>,
        phy_task: fasync::Task<()>,
    }

    async fn run_bring_up_test(
        attempts: [FakeBringUpLink; 2],
        make_hooks: impl FnOnce(
            &Arc<TransferRequestProcessor<crate::testing::fake_ufs::FakeMmio>>,
        ) -> TestPowerHooks,
        with_timeout_task: bool,
    ) -> BringUpRun {
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let (mmio_vmo, processor) = create_test_processor();
        let utp = fake_utp(&mmio_vmo, &processor);
        let uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);
        let hooks = make_hooks(&processor);
        let init_phy_calls = Arc::clone(&hooks.init_phy_calls);
        let done = Arc::new(AtomicBool::new(false));
        let hw = spawn_bring_up_hardware_with_expire(
            utp,
            uic_regs,
            attempts,
            Arc::clone(&init_phy_calls),
            Arc::clone(&done),
            with_timeout_task.then(|| Arc::clone(&processor)),
        );
        let scope = fasync::Scope::new();
        if with_timeout_task {
            let processor_for_timeout = Arc::clone(&processor);
            scope.spawn(async move { processor_for_timeout.run_io_timeout_task().await });
        }
        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        processor.record_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks);
        let res = {
            let mut p = power.lock().await;
            p.mark_off();
            p.bring_up_initial().await
        };
        done.store(true, Ordering::Release);
        let trace = hw.join().unwrap();
        scope.cancel().await;
        BringUpRun { res, trace, inspector, init_phy_calls, processor, power, phy_task }
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_power_mode_failure_resets_once_and_fails_after_second_error() {
        let failing = FakeBringUpLink {
            fail_step: Some(BringUpFailStep::PowerModeDmeSet),
            ..FakeBringUpLink::healthy()
        };

        // 1. First switch rejects `PA_PWRMode` with `result_code = 2`; bring-up resets once
        //    (`bring_up_retries == 1`), recovers into HS-G4, and leaves the controller enabled.
        let run1 = run_bring_up_test(
            [failing, FakeBringUpLink::healthy()],
            |_| TestPowerHooks::default(),
            false,
        )
        .await;
        assert_eq!(run1.res.as_ref().map(Vec::len), Ok(1));
        assert_eq!(run1.init_phy_calls.load(Ordering::Acquire), 2);
        assert_eq!(run1.trace.link_startups, 2);
        assert_eq!(run1.trace.command_attempts, vec![0, 1]);
        assert!(HostControllerEnableReg::read(&run1.trace.uic_regs).host_controller_enable());
        assert_eq!(run1.power.lock().await.register_access(), RegisterAccess::Reachable);
        assert_data_tree!(run1.inspector, root: {
            ufs: contains {
                reset_failures: 0u64,
                bring_up_retries: 1u64,
                controller: contains {
                    unipro: contains {
                        PA_TxGear: 4u64,
                    },
                },
            }
        });
        drop(run1.power);
        run1.phy_task.await;

        // 2. When the single hardware reset retry also fails `PA_PWRMode`, bring-up fails with
        //    `bring_up_retries == 1` and leaves `HCE == 0` (`RegisterAccess::Off`).
        let run2 =
            run_bring_up_test([failing, failing], |_| TestPowerHooks::default(), false).await;
        assert_eq!(
            run2.res,
            Err(UfsError::UicError { opcode: UicCommandOpcode::DmeSet as u8, code: 2 })
        );
        assert_eq!(run2.init_phy_calls.load(Ordering::Acquire), 2);
        assert_eq!(run2.trace.link_startups, 2);
        assert_eq!(run2.trace.command_attempts, vec![0, 1]);
        assert!(!HostControllerEnableReg::read(&run2.trace.uic_regs).host_controller_enable());
        assert_eq!(run2.power.lock().await.register_access(), RegisterAccess::Off);
        assert_data_tree!(run2.inspector, root: {
            ufs: contains {
                reset_failures: 0u64,
                bring_up_retries: 1u64,
            }
        });
        drop(run2.power);
        run2.phy_task.await;
    }

    #[fuchsia::test]
    async fn test_power_down_resume_requeries_link_caps() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            // 1. Initial boot negotiates HS-G4 (`peer_gear = 4`).
            answer_uic_power_mode_attempt(&mut uic_regs, 4);
            // 2. After `PowerDown` suspend, `resume()` resets hardware, re-reads DME
            //    capabilities, and negotiates HS-G3 (`peer_gear = 3`).
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            answer_reset_hardware_with_peer_gear(&mut utp, &mut uic_regs, 3);
            answer_admin_query(&mut utp, QueryOpcode::SetFlag, Flag::BackgroundOpsEn as u8);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        p.enable_interrupts();

        assert_eq!(p.init_uic_power_mode(&processor, None).await, Ok(()));
        assert_data_tree!(inspector, root: {
            ufs: contains {
                controller: contains { unipro: contains { PA_TxGear: 4u64 } },
            }
        });

        assert_eq!(p.suspend().await, Ok(()));
        p.resume().await;
        assert_data_tree!(inspector, root: {
            ufs: contains {
                controller: contains { unipro: contains { PA_TxGear: 3u64 } },
            }
        });

        hardware.join().unwrap();
        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_power_down_resume_clamps_asymmetric_lanes_symmetrically() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            // 1. Initial boot negotiates 2 TX / 2 RX at HS-G4.
            answer_uic_power_mode_attempt(&mut uic_regs, 4);
            // 2. `PowerDown` suspend, then resume with asymmetric 2 TX / 1 RX connected lanes.
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            answer_link_startup_and_nop_out(&mut utp, &mut uic_regs);
            answer_admin_query(&mut utp, QueryOpcode::SetFlag, Flag::DeviceInit as u8);
            answer_admin_query(&mut utp, QueryOpcode::ReadFlag, Flag::DeviceInit as u8);
            answer_start_stop_unit(&mut utp, StartStopPowerCondition::Active);
            answer_admin_query_val(
                &mut utp,
                QueryOpcode::ReadAttribute,
                Attribute::RefClkFreq as u8,
                RefClkFreq::Freq38_4MHz as u32,
            );
            let mut resume_dme_sets = Vec::new();
            loop {
                assert!(
                    wait_until(|| uic_opcode(&uic_regs) != 0),
                    "UIC power-mode command not issued"
                );
                let opcode = uic_opcode(&uic_regs);
                let attr = UicCommandArgument1Reg::read(&uic_regs).mib_attribute() as u16;
                let arg3 = UicCommandArgument3Reg::read(&uic_regs).value();
                if opcode == UicCommandOpcode::DmeSet as u32 {
                    resume_dme_sets.push((attr, arg3));
                }
                let value = match attr {
                    PA_AVAILTXDATALANES | PA_AVAILRXDATALANES | PA_CONNECTEDTXDATALANES => 2,
                    PA_CONNECTEDRXDATALANES => 1,
                    PA_MAXRXHSGEAR => 4,
                    _ => 0,
                };
                let is_pwr_mode = opcode == UicCommandOpcode::DmeSet as u32 && attr == PA_PWRMODE;
                complete_uic_command(&mut uic_regs, 0, value, |is| {
                    if is_pwr_mode {
                        is.set_uic_power_mode_status(true);
                    }
                });
                if is_pwr_mode {
                    break;
                }
            }
            answer_admin_query(
                &mut utp,
                QueryOpcode::WriteAttribute,
                Attribute::ActiveIccLevel as u8,
            );
            crate::testing::answer_tur(&mut utp, crate::constants::UFS_DEVICE_WLUN);
            answer_admin_query(&mut utp, QueryOpcode::SetFlag, Flag::BackgroundOpsEn as u8);
            resume_dme_sets
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let asym_warnings = Arc::clone(&mgr.asymmetric_lane_warning_count);
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        p.enable_interrupts();

        assert_eq!(p.init_uic_power_mode(&processor, None).await, Ok(()));
        assert_eq!(asym_warnings.load(Ordering::SeqCst), 0);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                controller: contains {
                    unipro: contains {
                        PA_ActiveTxDataLanes: 2u64,
                        PA_ActiveRxDataLanes: 2u64,
                    },
                },
            }
        });

        assert_eq!(p.suspend().await, Ok(()));
        p.resume().await;
        let resume_dme_sets = hardware.join().unwrap();

        assert!(resume_dme_sets.contains(&(PA_ACTIVETXDATALANES, 1)));
        assert!(resume_dme_sets.contains(&(PA_ACTIVERXDATALANES, 1)));
        assert_eq!(asym_warnings.load(Ordering::SeqCst), 1);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                controller: contains {
                    unipro: contains {
                        PA_ActiveTxDataLanes: 1u64,
                        PA_ActiveRxDataLanes: 1u64,
                    },
                },
            }
        });

        drop(p);
        drop(power);
        phy_task.await;
    }
    #[fuchsia::test]
    async fn test_initial_bring_up_degraded_lanes_resets_once_and_recovers() {
        let (mmio_vmo, processor) = create_test_processor();
        let utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let pre_pm_calls = Arc::new(AtomicUsize::new(0));
        let pre_pm_calls_srv = Arc::clone(&pre_pm_calls);
        let phy_task = fasync::Task::local(async move {
            while let Ok(Some(req)) = phy_stream.try_next().await {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { responder, .. } => {
                        let _ = responder.send(Ok(()));
                    }
                    fufs_phy::UfsPhyRequest::PrePowerModeChange { responder } => {
                        pre_pm_calls_srv.fetch_add(1, Ordering::AcqRel);
                        let _ = responder.send(Ok(()));
                    }
                    fufs_phy::UfsPhyRequest::Init { responder, .. } => {
                        let _ = responder.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });
        let hooks = TestPowerHooks::default();
        let init_phy_calls = Arc::clone(&hooks.init_phy_calls);
        let done = Arc::new(AtomicBool::new(false));

        let hw = spawn_bring_up_hardware(
            utp,
            uic_regs,
            [
                FakeBringUpLink { conn_rx: 1, ..FakeBringUpLink::healthy() },
                FakeBringUpLink::healthy(),
            ],
            Arc::clone(&init_phy_calls),
            Arc::clone(&done),
        );

        let (inspector, mgr) = inspected_manager();
        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks);
        let mut p = power.lock().await;
        p.mark_off();
        let res = p.bring_up_initial().await;
        done.store(true, Ordering::Release);
        let trace = hw.join().unwrap();

        assert_eq!(res.as_ref().map(Vec::len), Ok(1));
        assert_eq!(init_phy_calls.load(Ordering::Acquire), 2);
        // Attempt 1 rejected degraded lanes before `PrePowerModeChange`; only attempt 2 called it.
        assert_eq!(pre_pm_calls.load(Ordering::Acquire), 1);
        assert_eq!(trace.link_startups, 2);
        assert_eq!(trace.command_attempts, vec![0, 1]);
        assert!(HostControllerEnableReg::read(&trace.uic_regs).host_controller_enable());
        assert_eq!(p.register_access(), RegisterAccess::Reachable);
        // Attempt 0 aborted before writing PA_Active* or PA_PWRMode.
        assert!(trace.attempt_cmds.iter().all(|&(attempt, op, attr, _)| {
            attempt != 0
                || op != UicCommandOpcode::DmeSet as u32
                || !matches!(attr, PA_ACTIVETXDATALANES | PA_ACTIVERXDATALANES | PA_PWRMODE)
        }));
        assert_data_tree!(inspector, root: {
            ufs: contains {
                reset_failures: 0u64,
                bring_up_retries: 1u64,
                controller: contains {
                    unipro: contains {
                        PA_ActiveTxDataLanes: 2u64,
                        PA_ActiveRxDataLanes: 2u64,
                        PA_TxGear: 4u64,
                    },
                },
            }
        });
        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_persistently_degraded_lanes_continues_after_one_reset() {
        let degraded = FakeBringUpLink { conn_rx: 1, ..FakeBringUpLink::healthy() };
        let run =
            run_bring_up_test([degraded, degraded], |_| TestPowerHooks::default(), false).await;

        assert_eq!(run.res.as_ref().map(Vec::len), Ok(1));
        assert_eq!(run.init_phy_calls.load(Ordering::Acquire), 2);
        assert_eq!(run.trace.link_startups, 2);
        assert_eq!(run.trace.command_attempts, vec![0, 1]);
        assert!(HostControllerEnableReg::read(&run.trace.uic_regs).host_controller_enable());
        assert!(run.trace.attempt_cmds.contains(&(
            1,
            UicCommandOpcode::DmeSet as u32,
            PA_ACTIVETXDATALANES,
            1
        )));
        assert!(run.trace.attempt_cmds.contains(&(
            1,
            UicCommandOpcode::DmeSet as u32,
            PA_ACTIVERXDATALANES,
            1
        )));
        assert_eq!(run.power.lock().await.asymmetric_lane_warning_count.load(Ordering::SeqCst), 1);
        assert_data_tree!(run.inspector, root: {
            ufs: contains {
                reset_failures: 0u64,
                bring_up_retries: 1u64,
                controller: contains {
                    unipro: contains {
                        PA_ActiveTxDataLanes: 1u64,
                        PA_ActiveRxDataLanes: 1u64,
                        PA_TxGear: 4u64,
                    },
                },
            }
        });
        drop(run.power);
        run.phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_applies_device_quirks() {
        use crate::constants::{PA_HIBERN8TIME, PA_TACTIVATE, SAMSUNG_MANUFACTURER_ID};

        let samsung = FakeBringUpLink {
            manufacturer_id: SAMSUNG_MANUFACTURER_ID,
            ..FakeBringUpLink::healthy()
        };
        let run = run_bring_up_test([samsung, samsung], |_| TestPowerHooks::default(), false).await;
        assert_eq!(run.res.as_ref().map(Vec::len), Ok(1));
        assert!(
            run.trace.attempt_cmds.contains(&(
                0,
                UicCommandOpcode::DmePeerSet as u32,
                PA_TACTIVATE,
                3
            )),
            "peer PA_TActivate quirk must run on boot after reading DeviceDescriptor: {:?}",
            run.trace.attempt_cmds
        );
        assert!(
            run.trace.attempt_cmds.contains(&(
                0,
                UicCommandOpcode::DmeSet as u32,
                PA_HIBERN8TIME,
                11
            )),
            "Samsung PA_Hibern8Time quirk must run on boot: {:?}",
            run.trace.attempt_cmds
        );
        drop(run.power);
        run.phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_retries_earlier_step_failures_once() {
        for (fail_step, expected_link_startups, expected_commands) in [
            (BringUpFailStep::LinkStartupNoDevice, LINK_STARTUP_ATTEMPTS as usize + 1, vec![1]),
            (BringUpFailStep::NopOut, 2, vec![1]),
            (BringUpFailStep::DeviceInit, 2, vec![1]),
            (BringUpFailStep::StartStopCheckCondition, 2, vec![0, 1]),
            (BringUpFailStep::ReadDescriptors, 2, vec![0, 1]),
            (BringUpFailStep::UniProAttributes, 2, vec![0, 1]),
            (BringUpFailStep::PowerModeUpmcrs, 2, vec![0, 1]),
        ] {
            let run = run_bring_up_test(
                [
                    FakeBringUpLink { fail_step: Some(fail_step), ..FakeBringUpLink::healthy() },
                    FakeBringUpLink::healthy(),
                ],
                |_| TestPowerHooks::default(),
                false,
            )
            .await;
            assert_eq!(
                run.res.as_ref().map(Vec::len),
                Ok(1),
                "bring-up should recover after retry for {fail_step:?}"
            );
            assert_eq!(run.init_phy_calls.load(Ordering::Acquire), 2);
            assert_eq!(
                run.trace.link_startups, expected_link_startups,
                "unexpected link startup count for {fail_step:?}"
            );
            assert_eq!(
                run.trace.command_attempts, expected_commands,
                "unexpected START STOP UNIT attempts for {fail_step:?}"
            );
            assert!(HostControllerEnableReg::read(&run.trace.uic_regs).host_controller_enable());
            assert_eq!(run.power.lock().await.register_access(), RegisterAccess::Reachable);
            assert_data_tree!(run.inspector, root: {
                ufs: contains {
                    reset_failures: 0u64,
                    bring_up_retries: 1u64,
                    controller: contains {
                        unipro: contains { PA_TxGear: 4u64 },
                    },
                }
            });
            drop(run.power);
            run.phy_task.await;
        }
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_admin_timeout_and_unit_descriptor_failures_retry() {
        for (fail_step, expected_commands) in [
            (BringUpFailStep::NopOutTimeout, vec![1]),
            (BringUpFailStep::DeviceInitTimeout, vec![1]),
            (BringUpFailStep::UnitDescriptorTimeout, vec![0, 1]),
            (BringUpFailStep::UnitDescriptorMalformed, vec![0, 1]),
        ] {
            let run = run_bring_up_test(
                [
                    FakeBringUpLink { fail_step: Some(fail_step), ..FakeBringUpLink::healthy() },
                    FakeBringUpLink::healthy(),
                ],
                |_| TestPowerHooks::default(),
                true,
            )
            .await;
            let units = run.res.expect("bring-up should recover after admin/descriptor failure");
            assert_eq!(units.len(), 1);
            assert_eq!(units[0].lun, 0);
            assert_eq!(run.init_phy_calls.load(Ordering::Acquire), 2);
            assert_eq!(run.trace.link_startups, 2);
            assert_eq!(run.trace.nop_out_attempts, vec![0, 1]);
            assert_eq!(run.trace.command_attempts, expected_commands);
            assert_eq!(run.processor.controller().with_mmio(|m| m.utrlclr_writes()), 0);
            assert_eq!(slot_state(&run.processor, ADMIN_SLOT), SlotState::Free);
            assert!(HostControllerEnableReg::read(&run.trace.uic_regs).host_controller_enable());
            assert_data_tree!(run.inspector, root: {
                ufs: contains {
                    reset_failures: 0u64,
                    bring_up_retries: 1u64,
                    timeout_mask: 0u64,
                }
            });
            drop(run.power);
            run.phy_task.await;
        }
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_retry_restores_power_on_wp_en() {
        let run = run_bring_up_test(
            [
                FakeBringUpLink {
                    power_on_wp_en: true,
                    fail_step: Some(BringUpFailStep::ReadDescriptors),
                    ..FakeBringUpLink::healthy()
                },
                FakeBringUpLink { power_on_wp_en: false, ..FakeBringUpLink::healthy() },
            ],
            |_| TestPowerHooks::default(),
            false,
        )
        .await;
        assert_eq!(run.res.as_ref().map(Vec::len), Ok(1));
        assert_eq!(run.init_phy_calls.load(Ordering::Acquire), 2);
        assert_eq!(run.trace.link_startups, 2);
        assert_eq!(run.trace.command_attempts, vec![0, 1]);
        assert_eq!(run.trace.wp_en_sets, vec![1]);
        assert!(run.power.lock().await.flags().power_on_wp_enabled());
        assert_data_tree!(run.inspector, root: {
            ufs: contains {
                reset_failures: 0u64,
                bring_up_retries: 1u64,
            }
        });
        drop(run.power);
        run.phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_unrecoverable_error_fails_without_reset() {
        let run = run_bring_up_test(
            [
                FakeBringUpLink {
                    fail_step: Some(BringUpFailStep::InvalidGeometryMaxLu),
                    ..FakeBringUpLink::healthy()
                },
                FakeBringUpLink::healthy(),
            ],
            |_| TestPowerHooks::default(),
            false,
        )
        .await;
        assert_eq!(run.res, Err(UfsError::InvalidParameter));
        assert_eq!(run.init_phy_calls.load(Ordering::Acquire), 1);
        assert_eq!(run.trace.link_startups, 1);
        assert_eq!(run.trace.command_attempts, vec![0]);
        assert!(!HostControllerEnableReg::read(&run.trace.uic_regs).host_controller_enable());
        assert_eq!(run.power.lock().await.register_access(), RegisterAccess::Off);
        assert_data_tree!(run.inspector, root: {
            ufs: contains {
                reset_failures: 0u64,
                bring_up_retries: 0u64,
            }
        });
        drop(run.power);
        run.phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_phy_vote_failure_touches_no_mmio_and_unpins() {
        let phy_powered = Arc::new(AtomicBool::new(false));
        let (_mmio_vmo, processor) =
            create_unstarted_test_processor(Some(Arc::clone(&phy_powered)));
        let controller = Arc::clone(processor.controller());
        let (phy_proxy, phy_calls, phy_task) = fake_phy(1);
        let hooks = TestPowerHooks::default();
        let init_phy_calls = Arc::clone(&hooks.init_phy_calls);

        let (inspector, mgr) = inspected_manager();
        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks);
        let mut p = power.lock().await;
        p.mark_off();

        assert_eq!(p.bring_up_initial().await, Err(UfsError::PhyError(zx::Status::IO)));
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::Active]);
        assert_eq!(init_phy_calls.load(Ordering::Acquire), 0);
        assert_eq!(p.register_access(), RegisterAccess::Off);
        assert_eq!(controller.with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                bring_up_retries: 0u64,
                link_vote_error_count: 1u64,
            }
        });

        // Teardown after a failed start unpins the descriptor buffers without touching MMIO; their
        // addresses were never written to the controller.
        assert_eq!(p.quiesce().await, Ok(()));
        assert_eq!(controller.with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        {
            let list = processor.request_list().lock();
            assert!(!list.io_buffer().is_pinned());
            assert!(list.request_slots().iter().all(|s| !s.command_descriptor_io.is_pinned()));
        }
        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_retry_power_cycles_phy_when_supported() {
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let fail_nop = FakeBringUpLink {
            fail_step: Some(BringUpFailStep::NopOut),
            ..FakeBringUpLink::healthy()
        };

        for (power_down_supported, power_down_fails, expected_phy_calls, expected_vote_errors) in [
            (
                true,
                false,
                vec![
                    fufs_phy::PowerState::Active,
                    fufs_phy::PowerState::PowerDown,
                    fufs_phy::PowerState::Active,
                ],
                0u64,
            ),
            (
                true,
                true,
                vec![
                    fufs_phy::PowerState::Active,
                    fufs_phy::PowerState::PowerDown,
                    fufs_phy::PowerState::Active,
                ],
                1u64,
            ),
            (false, false, vec![fufs_phy::PowerState::Active], 0u64),
        ] {
            let phy_powered = Arc::new(AtomicBool::new(false));
            let (mmio_vmo, processor) =
                create_unstarted_test_processor(Some(Arc::clone(&phy_powered)));
            let controller = Arc::clone(processor.controller());
            let utp = fake_utp(&mmio_vmo, &processor);
            let uic_regs = uic_hardware(&mmio_vmo, hcs);
            let phy_powered_for_vote = Arc::clone(&phy_powered);
            let (phy_proxy, phy_calls, phy_task) =
                fake_phy_with_set_power(move |state| match state {
                    fufs_phy::PowerState::Active => {
                        phy_powered_for_vote.store(true, Ordering::Release);
                        Ok(())
                    }
                    fufs_phy::PowerState::PowerDown => {
                        phy_powered_for_vote.store(false, Ordering::Release);
                        if power_down_fails { Err(zx::Status::IO) } else { Ok(()) }
                    }
                    other => panic!("Unexpected PHY state {other:?}"),
                });
            let hooks = TestPowerHooks::default();
            let init_phy_calls = Arc::clone(&hooks.init_phy_calls);
            let done = Arc::new(AtomicBool::new(false));
            let hw = spawn_bring_up_hardware(
                utp,
                uic_regs,
                [fail_nop, FakeBringUpLink::healthy()],
                Arc::clone(&init_phy_calls),
                Arc::clone(&done),
            );

            let (inspector, mut mgr) = inspected_manager();
            mgr.power_down_supported = power_down_supported;
            let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks);
            let mut p = power.lock().await;
            p.mark_off();
            let res = p.bring_up_initial().await;
            done.store(true, Ordering::Release);
            let _trace = hw.join().unwrap();

            assert_eq!(res.as_ref().map(Vec::len), Ok(1));
            assert_eq!(*phy_calls.lock(), expected_phy_calls);
            assert_eq!(init_phy_calls.load(Ordering::Acquire), 2);
            assert_eq!(controller.with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            assert_data_tree!(inspector, root: {
                ufs: contains {
                    bring_up_retries: 1u64,
                    link_vote_error_count: expected_vote_errors,
                }
            });
            drop(p);
            drop(power);
            phy_task.await;
        }
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_retry_active_vote_failure_touches_no_mmio_and_unpins() {
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let fail_nop = FakeBringUpLink {
            fail_step: Some(BringUpFailStep::NopOut),
            ..FakeBringUpLink::healthy()
        };

        let phy_powered = Arc::new(AtomicBool::new(false));
        let (mmio_vmo, processor) = create_unstarted_test_processor(Some(Arc::clone(&phy_powered)));
        let controller = Arc::clone(processor.controller());
        let utp = fake_utp(&mmio_vmo, &processor);
        let uic_regs = uic_hardware(&mmio_vmo, hcs);
        let active_calls = Arc::new(AtomicUsize::new(0));
        let phy_powered_for_vote = Arc::clone(&phy_powered);
        let (phy_proxy, phy_calls, phy_task) = fake_phy_with_set_power(move |state| match state {
            fufs_phy::PowerState::Active => {
                if active_calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    phy_powered_for_vote.store(true, Ordering::Release);
                    Ok(())
                } else {
                    Err(zx::Status::IO)
                }
            }
            fufs_phy::PowerState::PowerDown => {
                phy_powered_for_vote.store(false, Ordering::Release);
                Ok(())
            }
            other => panic!("Unexpected PHY state {other:?}"),
        });
        let hooks = TestPowerHooks::default();
        let init_phy_calls = Arc::clone(&hooks.init_phy_calls);
        let done = Arc::new(AtomicBool::new(false));
        let hw = spawn_bring_up_hardware(
            utp,
            uic_regs,
            [fail_nop, FakeBringUpLink::healthy()],
            Arc::clone(&init_phy_calls),
            Arc::clone(&done),
        );

        let (inspector, mut mgr) = inspected_manager();
        mgr.power_down_supported = true;
        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks);
        let mut p = power.lock().await;
        p.mark_off();
        let res = p.bring_up_initial().await;
        done.store(true, Ordering::Release);
        let _trace = hw.join().unwrap();

        assert_eq!(res, Err(UfsError::PhyError(zx::Status::IO)));
        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::PowerDown,
                fufs_phy::PowerState::Active,
            ]
        );
        assert_eq!(init_phy_calls.load(Ordering::Acquire), 1);
        assert_eq!(p.register_access(), RegisterAccess::Off);
        assert_eq!(controller.with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                bring_up_retries: 0u64,
                link_vote_error_count: 1u64,
            }
        });

        // `HCE = 0` was confirmed before `PowerDown`, so teardown unpins the descriptor buffers
        // without touching unpowered MMIO.
        assert_eq!(p.quiesce().await, Ok(()));
        assert_eq!(controller.with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        {
            let list = processor.request_list().lock();
            assert!(!list.io_buffer().is_pinned());
            assert!(list.request_slots().iter().all(|s| !s.command_descriptor_io.is_pinned()));
        }
        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_stop_failure_quarantines_descriptors() {
        let fail_nop = FakeBringUpLink {
            fail_step: Some(BringUpFailStep::NopOut),
            ..FakeBringUpLink::healthy()
        };
        // Case 1: hold `HCE` at 1 on attempt 1 so the stop before attempt 2 times out.
        // Case 2: hold `HCE` at 1 on attempt 2 so the stop after its failed `NOP OUT` times out.
        for (stuck_on_init_call, attempts, expected_err, expected_init_calls, expected_retries) in [
            (1usize, [fail_nop, FakeBringUpLink::healthy()], UfsError::Timeout, 1usize, 0u64),
            (2usize, [fail_nop, fail_nop], UfsError::IoError, 2usize, 1u64),
        ] {
            let run = run_bring_up_test(
                attempts,
                |processor| {
                    processor.controller().set_hce_timeout(zx::MonotonicDuration::from_millis(5));
                    let controller_for_hook = Arc::clone(processor.controller());
                    TestPowerHooks {
                        on_init_phy: Some(Arc::new(move |call| {
                            if call == stuck_on_init_call {
                                controller_for_hook.with_mmio_unchecked(|m| m.set_hce_stuck(true));
                            }
                        })),
                        ..Default::default()
                    }
                },
                false,
            )
            .await;
            assert_eq!(run.res, Err(expected_err));
            assert_eq!(run.init_phy_calls.load(Ordering::Acquire), expected_init_calls);
            assert_eq!(run.trace.link_startups, expected_init_calls);
            let mut p = run.power.lock().await;
            assert_eq!(p.register_access(), RegisterAccess::OffUnconfirmed);
            assert_data_tree!(run.inspector, root: {
                ufs: contains {
                    reset_failures: 0u64,
                    bring_up_retries: expected_retries,
                }
            });
            assert_quarantined(&mut p, &run.processor).await;
            drop(p);
            drop(run.power);
            run.phy_task.await;
        }
    }

    #[fuchsia::test]
    async fn test_failed_phy_init_wakes_phy_before_stop_and_quarantines_if_wake_fails() {
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;

        // Case A (initial bring-up): a failed `Init` powers down the PHY. The `Active` vote after
        // it succeeds, so the controller stop and attempt 2 run with no unpowered MMIO access.
        {
            let phy_powered = Arc::new(AtomicBool::new(false));
            let (mmio_vmo, processor) =
                create_unstarted_test_processor(Some(Arc::clone(&phy_powered)));
            let controller = Arc::clone(processor.controller());
            let utp = fake_utp(&mmio_vmo, &processor);
            let uic_regs = uic_hardware(&mmio_vmo, hcs);
            let phy_powered_for_vote = Arc::clone(&phy_powered);
            let (phy_proxy, phy_calls, phy_task) = fake_phy_with_set_power(move |state| {
                if state == fufs_phy::PowerState::Active {
                    phy_powered_for_vote.store(true, Ordering::Release);
                }
                Ok(())
            });
            let phy_powered_for_init = Arc::clone(&phy_powered);
            let hooks = TestPowerHooks {
                init_phy_results: VecDeque::from([Err(UfsError::IoError), Ok(())]),
                on_init_phy: Some(Arc::new(move |call| {
                    if call == 1 {
                        phy_powered_for_init.store(false, Ordering::Release);
                    }
                })),
                ..Default::default()
            };
            let init_phy_calls = Arc::clone(&hooks.init_phy_calls);
            let done = Arc::new(AtomicBool::new(false));
            let hw = spawn_bring_up_hardware(
                utp,
                uic_regs,
                [FakeBringUpLink::healthy(); 2],
                Arc::clone(&init_phy_calls),
                Arc::clone(&done),
            );
            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                Some(phy_proxy),
                hooks,
            );
            let mut p = power.lock().await;
            p.mark_off();
            let res = p.bring_up_initial().await;
            done.store(true, Ordering::Release);
            let _trace = hw.join().unwrap();

            assert_eq!(res.as_ref().map(Vec::len), Ok(1));
            assert_eq!(
                &*phy_calls.lock(),
                &[fufs_phy::PowerState::Active, fufs_phy::PowerState::Active]
            );
            assert_eq!(controller.with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            drop(p);
            drop(power);
            phy_task.await;
        }

        // Case B (initial bring-up): a failed `Init` powers down the PHY, and the `Active` vote
        // after it also fails. The driver marks `OffUnconfirmed`, skips attempt 2, makes no
        // unpowered MMIO access, and quarantines the descriptor buffers.
        {
            let phy_powered = Arc::new(AtomicBool::new(false));
            let (mmio_vmo, processor) =
                create_unstarted_test_processor(Some(Arc::clone(&phy_powered)));
            let controller = Arc::clone(processor.controller());
            let _uic_regs = uic_hardware(&mmio_vmo, hcs);
            let active_calls = Arc::new(AtomicUsize::new(0));
            let phy_powered_for_vote = Arc::clone(&phy_powered);
            let (phy_proxy, phy_calls, phy_task) = fake_phy_with_set_power(move |state| {
                assert_eq!(state, fufs_phy::PowerState::Active);
                if active_calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    phy_powered_for_vote.store(true, Ordering::Release);
                    Ok(())
                } else {
                    Err(zx::Status::IO)
                }
            });
            let phy_powered_for_init = Arc::clone(&phy_powered);
            let hooks = TestPowerHooks {
                init_phy_results: VecDeque::from([Err(UfsError::IoError), Ok(())]),
                on_init_phy: Some(Arc::new(move |_| {
                    phy_powered_for_init.store(false, Ordering::Release);
                })),
                ..Default::default()
            };
            let init_phy_calls = Arc::clone(&hooks.init_phy_calls);
            let (inspector, mgr) = inspected_manager();
            let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks);
            let mut p = power.lock().await;
            p.mark_off();

            assert_eq!(p.bring_up_initial().await, Err(UfsError::IoError));
            assert_eq!(init_phy_calls.load(Ordering::Acquire), 1);
            assert_eq!(
                &*phy_calls.lock(),
                &[fufs_phy::PowerState::Active, fufs_phy::PowerState::Active]
            );
            assert_eq!(p.register_access(), RegisterAccess::OffUnconfirmed);
            assert_eq!(controller.with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            assert_data_tree!(inspector, root: {
                ufs: contains {
                    bring_up_retries: 0u64,
                }
            });
            assert_quarantined(&mut p, &processor).await;
            assert_eq!(controller.with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            drop(p);
            drop(power);
            phy_task.await;
        }

        // Case C (resume `reset_hardware`): a failed `Init` powers down the PHY, and the `Active`
        // vote after it fails. The driver marks `OffUnconfirmed`, stops after 1 attempt, makes no
        // unpowered MMIO access, keeps the descriptors pinned, and panics.
        {
            let phy_powered = Arc::new(AtomicBool::new(true));
            let (mmio_vmo, processor) =
                create_test_processor_with_power_domain(Arc::clone(&phy_powered));
            processor
                .controller()
                .with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
            let active_calls = Arc::new(AtomicUsize::new(0));
            let phy_powered_for_vote = Arc::clone(&phy_powered);
            let (phy_proxy, phy_calls, phy_task) =
                fake_phy_with_set_power(move |state| match state {
                    fufs_phy::PowerState::PowerDown => {
                        phy_powered_for_vote.store(false, Ordering::Release);
                        Ok(())
                    }
                    fufs_phy::PowerState::Active => {
                        if active_calls.fetch_add(1, Ordering::AcqRel) == 0 {
                            phy_powered_for_vote.store(true, Ordering::Release);
                            Ok(())
                        } else {
                            Err(zx::Status::IO)
                        }
                    }
                    other => panic!("Unexpected PHY state {other:?}"),
                });
            let phy_powered_for_init = Arc::clone(&phy_powered);
            let hooks = TestPowerHooks {
                init_phy_results: VecDeque::from([Err(UfsError::IoError)]),
                on_init_phy: Some(Arc::new(move |_| {
                    phy_powered_for_init.store(false, Ordering::Release);
                })),
                ..Default::default()
            };
            let suspend_hw = thread::spawn(move || {
                answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            });
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_down_supported = true;
            let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks);
            let mut p = power.lock().await;
            assert_eq!(p.suspend().await, Ok(()));
            suspend_hw.join().unwrap();

            assert_eq!(
                p.try_resume().await,
                Err((
                    DevicePowerState {
                        mode: PowerState::PowerDown,
                        admission: Admission::Wait,
                        needs_reset: false,
                    },
                    1,
                    UfsError::IoError,
                ))
            );
            assert_eq!(
                &*phy_calls.lock(),
                &[
                    fufs_phy::PowerState::PowerDown,
                    fufs_phy::PowerState::Active,
                    fufs_phy::PowerState::Active,
                ]
            );
            assert_eq!(p.register_access(), RegisterAccess::OffUnconfirmed);
            assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            assert_quarantined(&mut p, &processor).await;
            assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            drop(p);
            drop(power);
            phy_task.await;
        }
    }

    #[fuchsia::test]
    async fn test_resume_retries_on_ignored_admin_timeout_and_reclaims_slot() {
        #[derive(Clone, Copy)]
        enum StalledResumeCommand {
            PowerDownBoundLunTur,
            PowerDownBackgroundOps,
            SleepBackgroundOps,
            RuntimeSleepBackgroundOps,
        }

        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        for case in [
            StalledResumeCommand::PowerDownBoundLunTur,
            StalledResumeCommand::PowerDownBackgroundOps,
            StalledResumeCommand::SleepBackgroundOps,
            StalledResumeCommand::RuntimeSleepBackgroundOps,
        ] {
            let (mmio_vmo, processor) = create_test_processor();
            processor
                .controller()
                .with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
            let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

            let processor_hw = Arc::clone(&processor);
            let hardware = thread::spawn(move || {
                match case {
                    StalledResumeCommand::PowerDownBoundLunTur => {
                        answer_system_suspend(
                            &mut utp,
                            &mut uic_regs,
                            StartStopPowerCondition::PowerDown,
                        );
                        answer_reset_hardware_with_peer_gear(&mut utp, &mut uic_regs, 4);
                        // Stall bound LUN 0 `TEST UNIT READY` so `finish_resume` sees the
                        // quarantined `ADMIN_SLOT` and fails, and resume retries.
                        assert!(utp.wait_for_doorbell(ADMIN_SLOT));
                        let cmd: CommandUpiu = utp.request(ADMIN_SLOT);
                        assert_eq!(cmd.header.lun, 0);
                        assert_eq!(cmd.cdb[0], ScsiOpcode::TestUnitReady as u8);
                        expire_admin_slot(&processor_hw);
                        answer_reset_hardware_with_peer_gear(&mut utp, &mut uic_regs, 4);
                        crate::testing::answer_tur(&mut utp, 0);
                        answer_admin_query(
                            &mut utp,
                            QueryOpcode::SetFlag,
                            Flag::BackgroundOpsEn as u8,
                        );
                    }
                    StalledResumeCommand::PowerDownBackgroundOps => {
                        answer_system_suspend(
                            &mut utp,
                            &mut uic_regs,
                            StartStopPowerCondition::PowerDown,
                        );
                        answer_reset_hardware_with_peer_gear(&mut utp, &mut uic_regs, 4);
                        assert!(utp.wait_for_doorbell(ADMIN_SLOT));
                        let query: crate::query::QueryUpiu = utp.request(ADMIN_SLOT);
                        assert_eq!(query.opcode, QueryOpcode::SetFlag as u8);
                        assert_eq!(query.idn, Flag::BackgroundOpsEn as u8);
                        expire_admin_slot(&processor_hw);
                        complete_power_down_reinit(&mut utp, &mut uic_regs);
                    }
                    StalledResumeCommand::SleepBackgroundOps
                    | StalledResumeCommand::RuntimeSleepBackgroundOps => {
                        if matches!(case, StalledResumeCommand::RuntimeSleepBackgroundOps) {
                            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
                        } else {
                            answer_system_suspend(
                                &mut utp,
                                &mut uic_regs,
                                StartStopPowerCondition::Sleep,
                            );
                        }
                        // `exit_sleep()` succeeds, then `finish_resume`'s `fBackgroundOpsEn`
                        // stalls; `resume()` stops the controller and runs a full hardware reset.
                        answer_uic(&mut uic_regs, UicCommandOpcode::DmeHibernateExit, |is| {
                            is.set_uic_hibernate_exit_status(true);
                        });
                        answer_start_stop_unit(&mut utp, StartStopPowerCondition::Active);
                        assert!(utp.wait_for_doorbell(ADMIN_SLOT));
                        let query: crate::query::QueryUpiu = utp.request(ADMIN_SLOT);
                        assert_eq!(query.opcode, QueryOpcode::SetFlag as u8);
                        assert_eq!(query.idn, Flag::BackgroundOpsEn as u8);
                        expire_admin_slot(&processor_hw);
                        complete_power_down_reinit(&mut utp, &mut uic_regs);
                    }
                }
                utp
            });

            let scope = fasync::Scope::new();
            let processor_for_timeout = Arc::clone(&processor);
            scope.spawn(async move { processor_for_timeout.run_io_timeout_task().await });

            let (inspector, mut mgr) = inspected_manager();
            let is_power_down = matches!(
                case,
                StalledResumeCommand::PowerDownBoundLunTur
                    | StalledResumeCommand::PowerDownBackgroundOps
            );
            let is_runtime_sleep = matches!(case, StalledResumeCommand::RuntimeSleepBackgroundOps);
            mgr.power_down_supported = is_power_down;
            if matches!(case, StalledResumeCommand::PowerDownBoundLunTur) {
                mgr.bound_luns = vec![0];
            }
            let power = PowerControl::new(
                mgr,
                Arc::clone(&processor),
                Some(phy_proxy),
                TestPowerHooks::default(),
            );
            let mut p = power.lock().await;
            if is_runtime_sleep {
                assert_eq!(p.enter_runtime_sleep().await, Ok(()));
                assert_eq!(p.power().mode, PowerState::RuntimeSleep);
            } else {
                assert_eq!(p.suspend().await, Ok(()));
            }
            p.resume().await;
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert!(!p.is_admin_slot_timed_out());
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Free);
            assert_eq!(p.runtime_sleep_disabled(), is_runtime_sleep);
            let expected_reset_failures = if is_power_down { 1u64 } else { 0u64 };
            assert_data_tree!(inspector, root: {
                ufs: contains {
                    reset_failures: expected_reset_failures,
                    needs_reset: false,
                    runtime_sleep_disabled: is_runtime_sleep,
                }
            });

            let _utp = hardware.join().unwrap();
            drop(p);
            drop(power);
            scope.cancel().await;
            phy_task.await;
        }
    }

    #[fuchsia::test]
    async fn test_resume_aborts_immediately_on_unrecoverable_phy_error() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy_with_set_power(|state| match state {
            fufs_phy::PowerState::PowerDown => Ok(()),
            fufs_phy::PowerState::Active => Err(zx::Status::PEER_CLOSED),
            other => panic!("Unexpected PHY state {other:?}"),
        });

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
        });

        let (inspector, mut mgr) = inspected_manager();
        mgr.power_down_supported = true;
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));
        hardware.join().unwrap();

        assert_eq!(
            p.try_resume().await,
            Err((
                DevicePowerState {
                    mode: PowerState::PowerDown,
                    admission: Admission::Wait,
                    needs_reset: false,
                },
                1,
                UfsError::PhyError(zx::Status::PEER_CLOSED),
            ))
        );
        assert_eq!(
            &*phy_calls.lock(),
            &[fufs_phy::PowerState::PowerDown, fufs_phy::PowerState::Active]
        );
        assert_eq!(p.register_access(), RegisterAccess::Off);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                reset_failures: 1u64,
            }
        });

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_finish_resume_reclaims_late_admin_completion() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let bkops_ringed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bkops_ringed_hw = Arc::clone(&bkops_ringed);
        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            answer_reset_hardware_with_peer_gear(&mut utp, &mut uic_regs, 4);
            assert!(utp.wait_for_doorbell(ADMIN_SLOT));
            let query: crate::query::QueryUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(query.opcode, QueryOpcode::SetFlag as u8);
            assert_eq!(query.idn, Flag::BackgroundOpsEn as u8);
            bkops_ringed_hw.store(true, Ordering::Release);
            utp
        });

        let (inspector, mut mgr) = inspected_manager();
        mgr.power_down_supported = true;
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));

        let mut resume_fut = Box::pin(p.resume());
        while !bkops_ringed.load(Ordering::Acquire) {
            assert!(poll!(resume_fut.as_mut()).is_pending());
            fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(1)))
                .await;
        }
        assert!(poll!(resume_fut.as_mut()).is_pending());

        // Expire `ADMIN_SLOT`, then clear its doorbell before `finish_resume` checks whether the
        // admin slot timed out.
        let mut utp = hardware.join().unwrap();
        expire_deadline(&processor, ADMIN_SLOT);
        processor.handle_expired_slots().await;
        assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);
        utp.clear_doorbell(ADMIN_SLOT);

        resume_fut.await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(!p.is_admin_slot_timed_out());
        assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Free);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                reset_failures: 0u64,
                needs_reset: false,
            }
        });

        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_aborts_when_reset_and_enable_hce_stuck() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().set_hce_timeout(zx::MonotonicDuration::from_millis(20));
        processor.controller().with_mmio_unchecked(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.set_hce_stuck(true);
        });
        let _uic_regs = uic_hardware(
            &mmio_vmo,
            hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT,
        );
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);
        let hooks = TestPowerHooks::default();
        let init_phy_calls = Arc::clone(&hooks.init_phy_calls);

        let (inspector, mgr) = inspected_manager();
        let power = PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks);
        let mut p = power.lock().await;
        p.mark_off();

        assert_eq!(p.bring_up_initial().await, Err(UfsError::Timeout));
        assert_eq!(p.register_access(), RegisterAccess::OffUnconfirmed);
        assert_eq!(init_phy_calls.load(Ordering::Acquire), 0);
        // Only `reset_and_enable` writes `HCE = 0`; latching `OffUnconfirmed` avoids a second
        // `stop_for_power_down` poll during retry/teardown.
        assert_eq!(processor.controller().with_mmio_unchecked(|m| m.hce_disable_writes()), 1);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                reset_failures: 0u64,
                bring_up_retries: 0u64,
            }
        });
        assert_quarantined(&mut p, &processor).await;
        assert_eq!(processor.controller().with_mmio_unchecked(|m| m.hce_disable_writes()), 1);
        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_retry_resets_power_mode_logged() {
        let run = run_bring_up_test(
            [
                // Attempt 1 completes HS gear switch (`power_mode_logged = true`), then fails
                // descriptor discovery so `bring_up_initial` retries once.
                FakeBringUpLink {
                    fail_step: Some(BringUpFailStep::UnitDescriptorMalformed),
                    ..FakeBringUpLink::healthy()
                },
                // Attempt 2 fails at `NOP OUT` before the HS gear switch. `power_mode_logged` must
                // still be `false`, so that a successful attempt 2 would log the switch at `INFO`.
                FakeBringUpLink {
                    fail_step: Some(BringUpFailStep::NopOut),
                    ..FakeBringUpLink::healthy()
                },
            ],
            |_| TestPowerHooks::default(),
            false,
        )
        .await;
        assert_eq!(run.res, Err(UfsError::IoError));
        assert!(!run.power.lock().await.power_mode_logged());
        assert_data_tree!(run.inspector, root: {
            ufs: contains {
                bring_up_retries: 1u64,
            }
        });
        drop(run.power);
        run.phy_task.await;
    }

    #[fuchsia::test]
    fn test_is_recoverable_error_classification() {
        let cases = [
            (UfsError::Timeout, true),
            (UfsError::UicError { opcode: UicCommandOpcode::DmeSet as u8, code: 1 }, true),
            (UfsError::PowerModeError { opcode: UicCommandOpcode::DmeSet as u8, status: 5 }, true),
            (UfsError::IoError, true),
            (UfsError::CheckCondition, true),
            (UfsError::Busy, true),
            (UfsError::InvalidParameter, false),
            (UfsError::InvalidSlot(0), false),
            (UfsError::PhyError(zx::Status::PEER_CLOSED), false),
            (UfsError::PhyError(zx::Status::CANCELED), false),
            (UfsError::PhyError(zx::Status::INVALID_ARGS), false),
            (UfsError::PhyError(zx::Status::NOT_SUPPORTED), false),
            (UfsError::PhyError(zx::Status::BAD_STATE), true),
            (UfsError::PhyError(zx::Status::IO), true),
            (UfsError::PhyError(zx::Status::TIMED_OUT), true),
            (UfsError::PhyError(zx::Status::INTERNAL), true),
            (UfsError::PhyError(zx::Status::UNAVAILABLE), true),
        ];
        for (err, expected) in cases {
            assert_eq!(
                is_recoverable_error(err),
                expected,
                "unexpected recoverability for {err:?}"
            );
        }
    }

    #[fuchsia::test]
    async fn test_set_phy_power_state_not_supported_epitaph_is_error() {
        use fidl::endpoints::RequestStream;

        let (_mmio_vmo, processor) = create_test_processor();

        // Case A: explicit `NOT_SUPPORTED` method reply maps to `PhySupport::Unsupported`.
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_task = fasync::Task::local(async move {
            if let Ok(Some(fufs_phy::UfsPhyRequest::SetPowerState { responder, .. })) =
                phy_stream.try_next().await
            {
                responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw())).unwrap();
            }
        });
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        );
        {
            let p = power.lock().await;
            assert_eq!(
                p.set_phy_power_state(fufs_phy::PowerState::LinkIdle, PowerStep::PhyLinkIdle).await,
                Ok(PhySupport::Unsupported)
            );
        }
        drop(power);
        phy_task.await;

        // Case B: closed channel with a `NOT_SUPPORTED` epitaph maps to `PEER_CLOSED`, never
        // `PhySupport::Unsupported`.
        let (phy_proxy, phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        phy_stream.control_handle().shutdown_with_epitaph(zx::Status::NOT_SUPPORTED);
        drop(phy_stream);
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        );
        let p = power.lock().await;
        assert_eq!(
            p.set_phy_power_state(fufs_phy::PowerState::LinkIdle, PowerStep::PhyLinkIdle).await,
            Err(UfsError::PhyError(zx::Status::PEER_CLOSED))
        );
    }

    fn complete_non_fua_write(
        processor: &TransferRequestProcessor<FakeMmio>,
        utp: &mut FakeUtp,
        lun: u8,
        write_16: bool,
    ) {
        let write_vmo = Arc::new(zx::Vmo::create(PAGE_SIZE).unwrap());
        let cdb = if write_16 {
            ScsiOpcode::build_write_16_cdb(0, 1)
        } else {
            ScsiOpcode::build_write_10_cdb(0, 1)
        };
        let (completion, mut rx) = io_callback();
        processor.submit_io(
            lun,
            cdb,
            Some(DataTransfer::write(write_vmo, 0, PAGE_SIZE as u32)),
            completion,
        );
        assert!(utp.wait_for_doorbell(0));
        utp.complete(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
        assert_eq!(delivered(&mut rx), Ok(()));
        assert_ne!(processor.requests().dirty_volatile_cache_mask() & (1u32 << lun), 0);
    }

    #[fuchsia::test]
    #[should_panic(expected = "Refusing UFS hardware reset")]
    async fn test_dirty_non_fua_write_panics_on_link_idle_wake_failure() {
        let phy_powered = Arc::new(AtomicBool::new(true));
        let (mmio_vmo, processor) =
            create_test_processor_with_power_domain(Arc::clone(&phy_powered));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, HCS_UIC_COMMAND_READY);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        complete_non_fua_write(&processor, &mut utp, 0, false);

        let phy_powered_for_phy = Arc::clone(&phy_powered);
        let (phy_proxy, _phy_calls, _phy_task) =
            fake_phy_with_set_power(move |state| match state {
                fufs_phy::PowerState::LinkIdle => {
                    phy_powered_for_phy.store(false, Ordering::Release);
                    Ok(())
                }
                fufs_phy::PowerState::Active => Err(zx::Status::IO),
                other => panic!("unexpected PHY state {other:?}"),
            });

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::LinkIdle);
        assert_eq!(p.register_access(), RegisterAccess::Blocked);

        // `exit_link_idle` fails while LUN 0 is dirty; resume must panic before `reset_hardware()`
        // and without touching MMIO with clock off.
        p.resume().await;
    }

    #[fuchsia::test]
    #[should_panic(expected = "Refusing UFS hardware reset")]
    async fn test_dirty_non_fua_write_panics_on_runtime_sleep_sync_cache_timeout() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, HCS_UIC_COMMAND_READY);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
        });
        complete_non_fua_write(&processor, &mut utp, 0, true);

        let sync_ringed = Arc::new(AtomicBool::new(false));
        let sync_ringed_hw = Arc::clone(&sync_ringed);
        let hardware = thread::spawn(move || {
            answer_admin_query_val(
                &mut utp,
                QueryOpcode::ReadAttribute,
                Attribute::BackgroundOpStatus as u8,
                0,
            );
            // Observe `SYNCHRONIZE CACHE (10)` on `ADMIN_SLOT` and leave it unanswered so the
            // test can deterministically expire and quarantine `ADMIN_SLOT`.
            assert!(utp.wait_for_doorbell(ADMIN_SLOT));
            let cmd: CommandUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(cmd.header.lun, 0);
            assert_eq!(cmd.cdb[0], ScsiOpcode::SynchronizeCache10 as u8);
            sync_ringed_hw.store(true, Ordering::Release);
        });

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            None,
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        let mut sleep_fut = Box::pin(p.enter_runtime_sleep());
        while !sync_ringed.load(Ordering::Acquire) && !hardware.is_finished() {
            assert!(poll!(sleep_fut.as_mut()).is_pending());
            fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(1)))
                .await;
        }
        assert!(poll!(sleep_fut.as_mut()).is_pending());
        hardware.join().unwrap();
        expire_deadline(&processor, ADMIN_SLOT);
        processor.handle_expired_slots().await;
        // The `SYNCHRONIZE CACHE (10)` timeout quarantines `ADMIN_SLOT` while LUN 0 is still dirty.
        // `enter_runtime_sleep` falls back to `resume()`, which panics because LUN 0 is dirty.
        let _: Result<(), UfsError> = sleep_fut.await;
    }

    #[fuchsia::test]
    #[should_panic(expected = "Refusing UFS hardware reset")]
    async fn test_dirty_non_fua_write_panics_on_runtime_sleep_sync_cache_fatal_ocs() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, HCS_UIC_COMMAND_READY);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
        });
        complete_non_fua_write(&processor, &mut utp, 0, false);

        let hardware = thread::spawn(move || {
            answer_admin_query_val(
                &mut utp,
                QueryOpcode::ReadAttribute,
                Attribute::BackgroundOpStatus as u8,
                0,
            );
            answer_admin_sync_cache_with(
                &mut utp,
                0,
                scsi_response(ADMIN_SLOT, 0).as_bytes(),
                OverallCommandStatus::DeviceFatalError as u8,
            );
        });

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            None,
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        // A fatal OCS error on `SYNCHRONIZE CACHE (10)` is not `CheckCondition`, so
        // `enter_runtime_sleep` takes the failure path and `resume()` panics with LUN 0 dirty.
        let _: Result<(), UfsError> = p.enter_runtime_sleep().await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    #[should_panic(expected = "Refusing UFS hardware reset")]
    async fn test_dirty_non_fua_write_panics_on_resume_after_suspend_sync_cache_timeout() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, HCS_UIC_COMMAND_READY);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
        });
        complete_non_fua_write(&processor, &mut utp, 0, false);

        let sync_ringed = Arc::new(AtomicBool::new(false));
        let sync_ringed_hw = Arc::clone(&sync_ringed);
        let hardware = thread::spawn(move || {
            // Observe `SYNCHRONIZE CACHE (10)` on `ADMIN_SLOT` and leave it unanswered so the
            // test can deterministically expire and quarantine `ADMIN_SLOT`.
            assert!(utp.wait_for_doorbell(ADMIN_SLOT));
            let cmd: CommandUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(cmd.header.lun, 0);
            assert_eq!(cmd.cdb[0], ScsiOpcode::SynchronizeCache10 as u8);
            sync_ringed_hw.store(true, Ordering::Release);
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        let power = PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
        let mut p = power.lock().await;
        let mut suspend_fut = Box::pin(p.suspend());
        while !sync_ringed.load(Ordering::Acquire) && !hardware.is_finished() {
            assert!(poll!(suspend_fut.as_mut()).is_pending());
            fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(1)))
                .await;
        }
        assert!(poll!(suspend_fut.as_mut()).is_pending());
        hardware.join().unwrap();
        expire_deadline(&processor, ADMIN_SLOT);
        processor.handle_expired_slots().await;
        assert_eq!(suspend_fut.await, Err(UfsError::Timeout));
        assert_eq!(p.register_access(), RegisterAccess::Off);
        assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b01);

        // Next wake must panic instead of resetting while LUN 0 is dirty.
        p.resume().await;
    }

    #[fuchsia::test]
    #[should_panic(expected = "Refusing UFS hardware reset")]
    async fn test_dirty_non_fua_write_panics_on_resume_after_suspend_sync_cache_check_condition() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, HCS_UIC_COMMAND_READY);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
        });
        complete_non_fua_write(&processor, &mut utp, 0, false);

        let hardware = thread::spawn(move || {
            answer_admin_sync_cache_with(
                &mut utp,
                0,
                check_condition(ADMIN_SLOT, SenseKey::IllegalRequest.as_u8()).as_bytes(),
                OCS_SUCCESS,
            );
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        let power = PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Err(UfsError::CheckCondition));
        hardware.join().unwrap();
        assert_eq!(
            p.power(),
            DevicePowerState {
                mode: PowerState::PowerDown,
                admission: Admission::Wait,
                needs_reset: true,
            }
        );
        assert_eq!(p.register_access(), RegisterAccess::Off);
        assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b01);

        // Next wake must panic instead of resetting while LUN 0 is dirty.
        p.resume().await;
    }

    #[fuchsia::test]
    async fn test_prepare_dirty_cache_panic_invariants() {
        let setup = |dirty: bool, phy_powered: Option<Arc<AtomicBool>>| {
            let (mmio_vmo, processor) = match phy_powered {
                Some(p) => create_test_processor_with_power_domain(p),
                None => create_test_processor(),
            };
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let uic_regs = uic_hardware(&mmio_vmo, HCS_UIC_COMMAND_READY);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            if dirty {
                complete_non_fua_write(&processor, &mut utp, 0, false);
            }
            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                None,
                TestPowerHooks::default(),
            );
            (mmio_vmo, processor, uic_regs, power)
        };

        type TxResult<'a> = Result<ClientTransactionGuard<'a, FakeMmio>, UfsError>;

        fn park_waiter<'a>(
            processor: &'a TransferRequestProcessor<FakeMmio>,
        ) -> (Pin<Box<impl Future<Output = TxResult<'a>> + 'a>>, Arc<CountingWake>) {
            let woken = Arc::new(CountingWake(AtomicBool::new(false)));
            let waker = Waker::from(Arc::clone(&woken));
            let mut cx = Context::from_waker(&waker);
            let mut waiter = Box::pin(processor.begin_client_transaction());
            assert!(waiter.as_mut().poll(&mut cx).is_pending());
            assert_eq!(processor.requests().blocked_on_admission(), 1);
            (waiter, woken)
        }

        fn finish_unwoken<T>(
            processor: &TransferRequestProcessor<FakeMmio>,
            waiter: T,
            woken: &CountingWake,
        ) {
            assert!(!woken.0.load(Ordering::SeqCst));
            assert_eq!(processor.requests().blocked_on_admission(), 1);
            drop(waiter);
        }

        // Clean cache returns `None` and leaves `HCE = 1`.
        {
            let (_mmio_vmo, processor, _uic_regs, power) = setup(false, None);
            let mut p = power.lock().await;
            assert_eq!(p.prepare_dirty_cache_panic(DevicePowerState::ACTIVE).await, None);
            assert!(
                processor
                    .controller()
                    .with_mmio(|m| HostControllerEnableReg::read(m).host_controller_enable())
            );
            assert_eq!(p.register_access(), RegisterAccess::Reachable);
        }

        // Dirty `Reachable`: clears `HCE = 0` and leaves IO parked.
        {
            let (_mmio_vmo, processor, _uic_regs, power) = setup(true, None);
            let mut p = power.lock().await;
            p.set_state(PowerState::RuntimeSleep, false);
            let (waiter, woken) = park_waiter(&processor);
            let state = p.power();
            assert_eq!(p.prepare_dirty_cache_panic(state).await, Some(0b01));
            assert_eq!(p.register_access(), RegisterAccess::Off);
            assert!(!processor.controller().with_mmio_unchecked(|m| {
                HostControllerEnableReg::read(m).host_controller_enable()
            }));
            finish_unwoken(&processor, waiter, &woken);
        }

        // Dirty `Reachable` with a quarantined `ADMIN_SLOT`: the controller stop sweeps the slot
        // back to `Free` without waking IO parked on admission.
        {
            let (_mmio_vmo, processor, _uic_regs, power) = setup(true, None);
            let mut nop = Box::pin(processor.send_nop_out());
            assert!(poll!(nop.as_mut()).is_pending());
            expire_deadline(&processor, ADMIN_SLOT);
            processor.handle_expired_slots().await;
            assert_eq!(nop.await, Err(UfsError::Timeout));
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);
            let mut p = power.lock().await;
            p.set_state(PowerState::RuntimeSleep, false);
            let (waiter, woken) = park_waiter(&processor);
            let state = p.power();
            assert_eq!(p.prepare_dirty_cache_panic(state).await, Some(0b01));
            assert_eq!(p.register_access(), RegisterAccess::Off);
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Free);
            finish_unwoken(&processor, waiter, &woken);
        }

        // Dirty `Off`: leaves `Off` without waking parked IO.
        {
            let (_mmio_vmo, processor, _uic_regs, power) = setup(true, None);
            let mut p = power.lock().await;
            p.set_state(PowerState::PowerDown, false);
            p.power_off_after(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 0));
            assert_eq!(p.register_access(), RegisterAccess::Off);
            let (waiter, woken) = park_waiter(&processor);
            let state = p.power();
            assert_eq!(p.prepare_dirty_cache_panic(state).await, Some(0b01));
            assert_eq!(p.register_access(), RegisterAccess::Off);
            finish_unwoken(&processor, waiter, &woken);
        }

        // Dirty `Blocked`: zero unpowered MMIO accesses and IO still parked.
        {
            let phy_powered = Arc::new(AtomicBool::new(true));
            let (_mmio_vmo, processor, _uic_regs, power) =
                setup(true, Some(Arc::clone(&phy_powered)));
            let mut p = power.lock().await;
            p.set_state(PowerState::LinkIdle, false);
            p.block_register_access();
            phy_powered.store(false, Ordering::Release);
            assert_eq!(p.register_access(), RegisterAccess::Blocked);
            let (waiter, woken) = park_waiter(&processor);
            let state = p.power();
            assert_eq!(p.prepare_dirty_cache_panic(state).await, Some(0b01));
            assert_eq!(p.register_access(), RegisterAccess::Blocked);
            assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            finish_unwoken(&processor, waiter, &woken);
        }

        // Dirty `OffUnconfirmed`: stays `OffUnconfirmed` and does not wake parked IO.
        {
            let (_mmio_vmo, processor, _uic_regs, power) = setup(true, None);
            let mut p = power.lock().await;
            p.set_state(PowerState::PowerDown, false);
            p.power_off_after(|_| {});
            assert_eq!(p.register_access(), RegisterAccess::OffUnconfirmed);
            let (waiter, woken) = park_waiter(&processor);
            let state = p.power();
            assert_eq!(p.prepare_dirty_cache_panic(state).await, Some(0b01));
            assert_eq!(p.register_access(), RegisterAccess::OffUnconfirmed);
            finish_unwoken(&processor, waiter, &woken);
        }
    }

    #[fuchsia::test]
    async fn test_flushed_write_recovers_on_unclean_reset_and_isolates_luns() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let mut uic_regs = uic_hardware(&mmio_vmo, HCS_UIC_COMMAND_READY);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);

        complete_non_fua_write(&processor, &mut utp, 0, false);
        assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b01);

        // Flushing LUN 1 must not clear LUN 0's dirty bit.
        let (c1, mut rx1) = io_callback();
        processor.submit_io(1, ScsiOpcode::build_synchronize_cache_10_cdb(), None, c1);
        utp.complete(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
        assert_eq!(delivered(&mut rx1), Ok(()));
        assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b01);

        // Flushing LUN 0 clears LUN 0 so a subsequent `LinkIdle` wake failure recovers via reset.
        let (c0, mut rx0) = io_callback();
        processor.submit_io(0, ScsiOpcode::build_synchronize_cache_10_cdb(), None, c0);
        utp.complete(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
        assert_eq!(delivered(&mut rx0), Ok(()));
        assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0);

        let (phy_proxy, _phy_calls, phy_task) = fake_phy(1);
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.enter_link_idle().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::LinkIdle);

        let hardware = thread::spawn(move || {
            uic_regs.store32(
                HostControllerStatusReg::OFFSET,
                HCS_UIC_COMMAND_READY
                    | HCS_DEVICE_PRESENT
                    | hcs_power_mode_status(PowerModeStatus::PowerLocal),
            );
            complete_power_down_reinit(&mut utp, &mut uic_regs);
        });
        p.resume().await;
        hardware.join().unwrap();
        assert_eq!(p.power().mode, PowerState::Active);
        assert!(p.power().allows_client_io());
        let _: Result<(), UfsError> = p.quiesce().await;
        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_dirty_state_after_successful_sleep_and_power_down() {
        let hcs_local = HCS_UIC_COMMAND_READY
            | HCS_DEVICE_PRESENT
            | hcs_power_mode_status(PowerModeStatus::PowerLocal);

        // Case A: flushing dirty LUN 0 before `START STOP UNIT` (`Sleep`) marks it clean, so a
        // later `exit_sleep` failure recovers through `reset_hardware()`.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs_local);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            complete_non_fua_write(&processor, &mut utp, 0, false);

            let hardware = thread::spawn(move || {
                answer_admin_query_val(
                    &mut utp,
                    QueryOpcode::ReadAttribute,
                    Attribute::BackgroundOpStatus as u8,
                    0,
                );
                answer_admin_sync_cache(&mut utp, 0);
                answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
                // Fail `DME_HIBERNATE_EXIT` so `resume()` falls back to `reset_hardware()`.
                assert!(wait_until(|| {
                    uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateExit as u32
                }));
                uic_regs.store32(
                    HostControllerStatusReg::OFFSET,
                    HCS_UIC_COMMAND_READY | hcs_power_mode_status(PowerModeStatus::PowerFatalError),
                );
                complete_uic_command(&mut uic_regs, 0, 0, |is| {
                    is.set_uic_hibernate_exit_status(true);
                });
                assert!(wait_until(|| {
                    !InterruptStatusReg::read(&uic_regs).uic_hibernate_exit_status()
                }));
                uic_regs.store32(HostControllerStatusReg::OFFSET, hcs_local);
                complete_power_down_reinit(&mut utp, &mut uic_regs);
            });

            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                None,
                TestPowerHooks::default(),
            );
            let mut p = power.lock().await;
            assert_eq!(p.enter_runtime_sleep().await, Ok(()));
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0);
            p.resume().await;
            hardware.join().unwrap();
            assert_eq!(p.power().mode, PowerState::Active);
            let _: Result<(), UfsError> = p.quiesce().await;
        }

        // Case B: flushing dirty LUN 0 before `START STOP UNIT` (`PowerDown`) marks it clean, and
        // the driver resumes.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs_local);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            complete_non_fua_write(&processor, &mut utp, 0, false);

            let hardware = thread::spawn(move || {
                answer_admin_sync_cache(&mut utp, 0);
                answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
                complete_power_down_reinit(&mut utp, &mut uic_regs);
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_down_supported = true;
            let power =
                PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
            let mut p = power.lock().await;
            assert_eq!(p.suspend().await, Ok(()));
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0);
            p.resume().await;
            hardware.join().unwrap();
            assert_eq!(p.power().mode, PowerState::Active);
            let _: Result<(), UfsError> = p.quiesce().await;
        }

        // Case C: flushing dirty LUN 0 succeeds before `START STOP UNIT` (`PowerDown`), then
        // `DME_HIBERNATE_ENTER` fails. The dirty mask is already `0`, so `resume()` recovers
        // through `reset_hardware()`.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs_local);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            complete_non_fua_write(&processor, &mut utp, 0, false);

            let hardware = thread::spawn(move || {
                answer_admin_sync_cache(&mut utp, 0);
                answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
                answer_start_stop_unit(&mut utp, StartStopPowerCondition::PowerDown);
                assert!(wait_until(|| {
                    uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateEnter as u32
                }));
                uic_regs.store32(
                    HostControllerStatusReg::OFFSET,
                    HCS_UIC_COMMAND_READY | hcs_power_mode_status(PowerModeStatus::PowerFatalError),
                );
                complete_uic_command(&mut uic_regs, 0, 0, |is| {
                    is.set_uic_hibernate_enter_status(true);
                });
                assert!(wait_until(|| {
                    !InterruptStatusReg::read(&uic_regs).uic_hibernate_enter_status()
                }));
                uic_regs.store32(HostControllerStatusReg::OFFSET, hcs_local);
                complete_power_down_reinit(&mut utp, &mut uic_regs);
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_down_supported = true;
            let power =
                PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
            let mut p = power.lock().await;
            assert!(p.suspend().await.is_err());
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0);
            p.resume().await;
            hardware.join().unwrap();
            assert_eq!(p.power().mode, PowerState::Active);
            let _: Result<(), UfsError> = p.quiesce().await;
        }
    }

    #[fuchsia::test]
    async fn test_sleep_and_power_down_flush_only_dirty_regular_luns_before_start_stop_unit() {
        let hcs_local = HCS_UIC_COMMAND_READY
            | HCS_DEVICE_PRESENT
            | hcs_power_mode_status(PowerModeStatus::PowerLocal);

        // Case A (`RuntimeSleep`): dirty LUNs 0 and 2 (while LUN 1 had a read and RPMB had a frame
        // write) are flushed in ascending order before `ClearFlag(BackgroundOpsEn)` and
        // `START STOP UNIT` (`Sleep`). When `START STOP UNIT` then fails, `dirty_mask` is already
        // `0`, so `resume()` recovers without panicking.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs_local);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            complete_non_fua_write(&processor, &mut utp, 0, false);
            complete_non_fua_write(&processor, &mut utp, 2, false);
            let buf = Arc::new(zx::Vmo::create(PAGE_SIZE).unwrap());
            let (c_read, mut rx_read) = io_callback();
            processor.submit_io(
                1,
                ScsiOpcode::build_read_10_cdb(0, 1),
                Some(DataTransfer::read(Arc::clone(&buf), 0, 512)),
                c_read,
            );
            utp.complete(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
            assert_eq!(delivered(&mut rx_read), Ok(()));
            let (c_rpmb, mut rx_rpmb) = io_callback();
            processor.submit_io(
                RPMB_LUN,
                ScsiOpcode::build_security_protocol_cdb(DataDirection::HostToDevice, 512),
                Some(DataTransfer::write(buf, 0, 512)),
                c_rpmb,
            );
            utp.complete(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
            assert_eq!(delivered(&mut rx_rpmb), Ok(()));
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b101);

            let hardware = thread::spawn(move || {
                answer_admin_query_val(
                    &mut utp,
                    QueryOpcode::ReadAttribute,
                    Attribute::BackgroundOpStatus as u8,
                    0,
                );
                answer_admin_sync_cache(&mut utp, 0);
                answer_admin_sync_cache(&mut utp, 2);
                answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
                answer_start_stop_unit_with(
                    &mut utp,
                    StartStopPowerCondition::Sleep,
                    check_condition(ADMIN_SLOT, SenseKey::IllegalRequest.as_u8()).as_bytes(),
                    OCS_SUCCESS,
                );
                complete_power_down_reinit(&mut utp, &mut uic_regs);
            });

            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                None,
                TestPowerHooks::default(),
            );
            let mut p = power.lock().await;
            assert_eq!(p.enter_runtime_sleep().await, Err(UfsError::CheckCondition));
            hardware.join().unwrap();
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0);
            assert_eq!(p.power().mode, PowerState::Active);
            let _: Result<(), UfsError> = p.quiesce().await;
        }

        // Case B (`PowerDown`): dirty LUNs 0 and 2 are flushed before `START STOP UNIT`
        // (`PowerDown`), so a `START STOP UNIT` failure leaves `dirty_mask == 0` and `resume()`
        // recovers.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs_local);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            complete_non_fua_write(&processor, &mut utp, 0, false);
            complete_non_fua_write(&processor, &mut utp, 2, false);
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b101);

            let hardware = thread::spawn(move || {
                answer_admin_sync_cache(&mut utp, 0);
                answer_admin_sync_cache(&mut utp, 2);
                answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
                answer_start_stop_unit_with(
                    &mut utp,
                    StartStopPowerCondition::PowerDown,
                    check_condition(ADMIN_SLOT, SenseKey::IllegalRequest.as_u8()).as_bytes(),
                    OCS_SUCCESS,
                );
                complete_power_down_reinit(&mut utp, &mut uic_regs);
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_down_supported = true;
            let power =
                PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
            let mut p = power.lock().await;
            assert_eq!(p.suspend().await, Err(UfsError::CheckCondition));
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0);
            p.resume().await;
            hardware.join().unwrap();
            assert_eq!(p.power().mode, PowerState::Active);
            let _: Result<(), UfsError> = p.quiesce().await;
        }
    }

    #[fuchsia::test]
    async fn test_sync_cache_check_condition_in_runtime_sleep_and_suspend() {
        let hcs_local = HCS_UIC_COMMAND_READY
            | HCS_DEVICE_PRESENT
            | hcs_power_mode_status(PowerModeStatus::PowerLocal);

        // Case A: on `SYNCHRONIZE CACHE (10)` `CheckCondition`, `enter_runtime_sleep` returns the
        // error without touching `AHIT`, latching `runtime_sleep_disabled`, resetting, or
        // panicking, and records `cache_flush_failures`.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let _uic_regs = uic_hardware(&mmio_vmo, hcs_local);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
            let ahit_before =
                processor.controller().with_mmio(|mmio| AutoHibernateIdleTimerReg::read(mmio).0);
            assert_ne!(ahit_before, 0);
            complete_non_fua_write(&processor, &mut utp, 0, false);

            let hardware = thread::spawn(move || {
                answer_admin_query_val(
                    &mut utp,
                    QueryOpcode::ReadAttribute,
                    Attribute::BackgroundOpStatus as u8,
                    0,
                );
                answer_admin_sync_cache_with(
                    &mut utp,
                    0,
                    check_condition(ADMIN_SLOT, SenseKey::IllegalRequest.as_u8()).as_bytes(),
                    OCS_SUCCESS,
                );
            });

            let inspector = inspect::Inspector::default();
            let ufs_node = inspector.root().create_child("ufs");
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.init_inspect(&ufs_node);
            inspector.root().record(ufs_node);
            let power =
                PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
            let mut p = power.lock().await;
            assert_eq!(p.enter_runtime_sleep().await, Err(UfsError::CheckCondition));
            hardware.join().unwrap();
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert!(p.runtime_sleep_available());
            assert_eq!(p.register_access(), RegisterAccess::Reachable);
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b01);
            assert_eq!(
                processor.controller().with_mmio(|mmio| AutoHibernateIdleTimerReg::read(mmio).0),
                ahit_before
            );
            assert_data_tree!(inspector, root: {
                ufs: contains {
                    cache_flush_failures: 1u64,
                }
            });
            let _: Result<(), UfsError> = p.quiesce().await;
        }

        // Case B: on `SYNCHRONIZE CACHE (10)` `CheckCondition`, `suspend` fails like any other
        // suspend error: stops the controller (`HCE = 0`), records `PowerDown` + `Wait` +
        // `needs_reset`, keeps LUN 0 dirty, and records `suspend_failures` and
        // `cache_flush_failures`.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let _uic_regs = uic_hardware(&mmio_vmo, hcs_local);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
            complete_non_fua_write(&processor, &mut utp, 0, false);

            let hardware = thread::spawn(move || {
                answer_admin_sync_cache_with(
                    &mut utp,
                    0,
                    check_condition(ADMIN_SLOT, SenseKey::IllegalRequest.as_u8()).as_bytes(),
                    OCS_SUCCESS,
                );
            });

            let inspector = inspect::Inspector::default();
            let ufs_node = inspector.root().create_child("ufs");
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.init_inspect(&ufs_node);
            mgr.power_down_supported = true;
            inspector.root().record(ufs_node);
            let power =
                PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
            let mut p = power.lock().await;
            assert_eq!(p.suspend().await, Err(UfsError::CheckCondition));
            hardware.join().unwrap();
            assert_eq!(
                p.power(),
                DevicePowerState {
                    mode: PowerState::PowerDown,
                    admission: Admission::Wait,
                    needs_reset: true,
                }
            );
            assert_eq!(p.register_access(), RegisterAccess::Off);
            assert!(!processor.controller().with_mmio_unchecked(|mmio| {
                HostControllerEnableReg::read(mmio).host_controller_enable()
            }));
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b01);
            assert_data_tree!(inspector, root: {
                ufs: contains {
                    power_suspended: true,
                    needs_reset: true,
                    suspend_failures: 1u64,
                    cache_flush_failures: 1u64,
                }
            });
            let _: Result<(), UfsError> = p.quiesce().await;
        }

        // Case C: partial multi-LU flush progress -- LUN 0 flushes `GOOD` and LUN 2 returns
        // `CheckCondition`, so bit 0 is cleared and bit 2 remains dirty (`0b100`).
        // Runtime sleep stays `Active`; system suspend enters the failed-suspend state.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let _uic_regs = uic_hardware(&mmio_vmo, hcs_local);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            complete_non_fua_write(&processor, &mut utp, 0, false);
            complete_non_fua_write(&processor, &mut utp, 2, false);
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b101);

            let hardware = thread::spawn(move || {
                answer_admin_query_val(
                    &mut utp,
                    QueryOpcode::ReadAttribute,
                    Attribute::BackgroundOpStatus as u8,
                    0,
                );
                answer_admin_sync_cache(&mut utp, 0);
                answer_admin_sync_cache_with(
                    &mut utp,
                    2,
                    check_condition(ADMIN_SLOT, SenseKey::IllegalRequest.as_u8()).as_bytes(),
                    OCS_SUCCESS,
                );
            });

            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                None,
                TestPowerHooks::default(),
            );
            let mut p = power.lock().await;
            assert_eq!(p.enter_runtime_sleep().await, Err(UfsError::CheckCondition));
            hardware.join().unwrap();
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert!(p.runtime_sleep_available());
            assert_eq!(p.register_access(), RegisterAccess::Reachable);
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b100);
            let _: Result<(), UfsError> = p.quiesce().await;
        }
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let _uic_regs = uic_hardware(&mmio_vmo, hcs_local);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            complete_non_fua_write(&processor, &mut utp, 0, false);
            complete_non_fua_write(&processor, &mut utp, 2, false);
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b101);

            let hardware = thread::spawn(move || {
                answer_admin_sync_cache(&mut utp, 0);
                answer_admin_sync_cache_with(
                    &mut utp,
                    2,
                    check_condition(ADMIN_SLOT, SenseKey::IllegalRequest.as_u8()).as_bytes(),
                    OCS_SUCCESS,
                );
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_down_supported = true;
            let power =
                PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
            let mut p = power.lock().await;
            assert_eq!(p.suspend().await, Err(UfsError::CheckCondition));
            hardware.join().unwrap();
            assert_eq!(
                p.power(),
                DevicePowerState {
                    mode: PowerState::PowerDown,
                    admission: Admission::Wait,
                    needs_reset: true,
                }
            );
            assert_eq!(p.register_access(), RegisterAccess::Off);
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b100);
            let _: Result<(), UfsError> = p.quiesce().await;
        }

        // Case D: `suspend()` from `LinkIdle` wakes PHY clocks to `Active` before flushing. When
        // `SYNCHRONIZE CACHE (10)` returns `CheckCondition`, suspend takes the failed-suspend
        // path: stops the controller (`HCE = 0`), records `PowerDown` + `Wait` + `needs_reset`,
        // and leaves LUN 0 dirty.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let _uic_regs = uic_hardware(&mmio_vmo, HCS_UIC_COMMAND_READY);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
            complete_non_fua_write(&processor, &mut utp, 0, false);

            let (phy_proxy, phy_calls, phy_task) = fake_phy(0);
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_down_supported = true;
            let power = PowerControl::new(
                mgr,
                Arc::clone(&processor),
                Some(phy_proxy),
                TestPowerHooks::default(),
            );
            let mut p = power.lock().await;
            assert_eq!(p.enter_link_idle().await, Ok(()));
            assert_eq!(p.power().mode, PowerState::LinkIdle);
            assert_eq!(p.register_access(), RegisterAccess::Blocked);

            let hardware = thread::spawn(move || {
                answer_admin_sync_cache_with(
                    &mut utp,
                    0,
                    check_condition(ADMIN_SLOT, SenseKey::IllegalRequest.as_u8()).as_bytes(),
                    OCS_SUCCESS,
                );
            });

            assert_eq!(p.suspend().await, Err(UfsError::CheckCondition));
            hardware.join().unwrap();
            assert_eq!(
                p.power(),
                DevicePowerState {
                    mode: PowerState::PowerDown,
                    admission: Admission::Wait,
                    needs_reset: true,
                }
            );
            assert_eq!(p.register_access(), RegisterAccess::Off);
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b01);
            assert_eq!(
                *phy_calls.lock(),
                vec![fufs_phy::PowerState::LinkIdle, fufs_phy::PowerState::Active]
            );
            let _: Result<(), UfsError> = p.quiesce().await;
            drop(p);
            drop(power);
            phy_task.await;
        }
    }

    #[fuchsia::test]
    async fn test_sync_cache_busy_stays_active_in_runtime_sleep() {
        let hcs_local = HCS_UIC_COMMAND_READY
            | HCS_DEVICE_PRESENT
            | hcs_power_mode_status(PowerModeStatus::PowerLocal);

        // When `SYNCHRONIZE CACHE (10)` returns `BUSY` or `TASK SET FULL` on every attempt,
        // `enter_runtime_sleep` returns `Busy` and stays `Active` with LUN 0 dirty, without
        // latching `runtime_sleep_disabled`, resetting, or panicking.
        for status in [ScsiStatus::Busy, ScsiStatus::TaskSetFull] {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let _uic_regs = uic_hardware(&mmio_vmo, hcs_local);
            processor.controller().with_mmio(|mmio| {
                mmio.store32(HostControllerEnableReg::OFFSET, 1);
                mmio.store32(UtrListRunStopReg::OFFSET, 1);
            });
            complete_non_fua_write(&processor, &mut utp, 0, false);

            let hardware = thread::spawn(move || {
                answer_admin_query_val(
                    &mut utp,
                    QueryOpcode::ReadAttribute,
                    Attribute::BackgroundOpStatus as u8,
                    0,
                );
                for _ in 0..(SCSI_RETRIES + 1) {
                    answer_admin_sync_cache_with(
                        &mut utp,
                        0,
                        scsi_response(ADMIN_SLOT, status.as_u8()).as_bytes(),
                        OCS_SUCCESS,
                    );
                }
            });

            let inspector = inspect::Inspector::default();
            let ufs_node = inspector.root().create_child("ufs");
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.init_inspect(&ufs_node);
            inspector.root().record(ufs_node);
            let power =
                PowerControl::new(mgr, Arc::clone(&processor), None, TestPowerHooks::default());
            let mut p = power.lock().await;
            assert_eq!(p.enter_runtime_sleep().await, Err(UfsError::Busy));
            hardware.join().unwrap();
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
            assert!(p.runtime_sleep_available());
            assert_eq!(p.register_access(), RegisterAccess::Reachable);
            assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b01);
            assert_data_tree!(inspector, root: {
                ufs: contains {
                    cache_flush_failures: 1u64,
                }
            });
            let _: Result<(), UfsError> = p.quiesce().await;
        }
    }

    #[fuchsia::test]
    async fn test_runtime_sleep_flush_stops_when_client_io_arrives() {
        let hcs_local = HCS_UIC_COMMAND_READY
            | HCS_DEVICE_PRESENT
            | hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, hcs_local);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
        });
        complete_non_fua_write(&processor, &mut utp, 0, false);
        complete_non_fua_write(&processor, &mut utp, 2, false);
        assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b101);

        let flush_started = Arc::new(AtomicBool::new(false));
        let flush_started_hw = Arc::clone(&flush_started);
        let (release_tx, release_rx) = sync_mpsc::channel::<()>();
        let hardware = thread::spawn(move || {
            answer_admin_query_val(
                &mut utp,
                QueryOpcode::ReadAttribute,
                Attribute::BackgroundOpStatus as u8,
                0,
            );
            // Hold LUN 0's flush in flight until the test has parked a client.
            assert!(utp.wait_for_doorbell(ADMIN_SLOT));
            flush_started_hw.store(true, Ordering::Release);
            release_rx.recv().unwrap();
            answer_admin_sync_cache(&mut utp, 0);
            utp
        });

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            None,
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        let mut sleep_fut = Box::pin(p.enter_runtime_sleep());
        while !flush_started.load(Ordering::Acquire) && !hardware.is_finished() {
            assert!(poll!(sleep_fut.as_mut()).is_pending());
            fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(1)))
                .await;
        }
        assert!(poll!(sleep_fut.as_mut()).is_pending());

        // A client parks on admission and requests a wake while LUN 0's flush is in flight.
        let woken = Arc::new(CountingWake(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&woken));
        let mut cx = Context::from_waker(&waker);
        let mut client = Box::pin(processor.begin_client_transaction());
        assert!(client.as_mut().poll(&mut cx).is_pending());

        // LUN 0's flush completes. The flush stops before LUN 2, the driver stays `Active`, and
        // the client is admitted.
        release_tx.send(()).unwrap();
        assert_eq!(sleep_fut.await, Ok(()));
        let utp = hardware.join().unwrap();
        assert_eq!(utp.doorbell(), 0);
        assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Free);
        assert_eq!(processor.requests().dirty_volatile_cache_mask(), 0b100);
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert!(p.runtime_sleep_available());
        assert!(woken.0.load(Ordering::SeqCst));
        assert!(client.as_mut().poll(&mut cx).is_ready());
        drop(client);
        let _: Result<(), UfsError> = p.quiesce().await;
    }

    async fn expect_hibernate_period_in_progress(
        proxy: &fidl_fuchsia_hardware_power_stats::DeviceProxy,
        in_progress: bool,
    ) -> fidl_fuchsia_hardware_power_stats::StateResidency {
        let before = proxy.get_stats().await.unwrap().into_iter().next().unwrap();
        assert_eq!(before.entity, crate::power_stats::ENTITY_NAME);
        let before_res = before.state_residency_data.into_iter().next().unwrap();
        assert_eq!(before_res.id, crate::power_stats::HIBERNATE_STATE_ID);
        assert_eq!(before_res.name, crate::power_stats::HIBERNATE_STATE_NAME);

        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(5)))
            .await;

        let after = proxy.get_stats().await.unwrap().into_iter().next().unwrap();
        let after_res = after.state_residency_data.into_iter().next().unwrap();
        assert_eq!(after_res.entry_count, before_res.entry_count);
        assert_eq!(after_res.last_entry_timestamp_ms, before_res.last_entry_timestamp_ms);
        if in_progress {
            assert!(
                after_res.total_time_ms > before_res.total_time_ms,
                "expected total_time_ms to grow while in Hibern8: before={}, after={}",
                before_res.total_time_ms,
                after_res.total_time_ms
            );
        } else {
            assert_eq!(after_res.total_time_ms, before_res.total_time_ms);
        }
        after_res
    }

    #[fuchsia::test]
    async fn test_software_hibernate_residency_across_power_transitions() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
            mmio.store32(HostControllerStatusReg::OFFSET, HCS_UIC_COMMAND_READY);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);

        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = false;
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );

        let stats_server = crate::power_stats::UfsPowerStatsServer::new(Arc::clone(
            processor.controller().hibernate_stats(),
        ));
        let (stats_proxy, stats_stream) = fidl::endpoints::create_proxy_and_stream::<
            fidl_fuchsia_hardware_power_stats::DeviceMarker,
        >();
        let scope = fasync::Scope::new();
        scope.spawn(async move {
            stats_server.serve(stats_stream).await;
        });

        // `LinkIdle` uses autonomous AH8 (`HCS.UCRDY == 1`) + PHY `LinkIdle`, not software Hibern8.
        {
            let mut p = power.lock().await;
            assert_eq!(p.enter_link_idle().await, Ok(()));
            assert_eq!(p.power().mode, PowerState::LinkIdle);
            p.resume().await;
            assert_eq!(p.power().mode, PowerState::Active);
        }
        let initial = expect_hibernate_period_in_progress(&stats_proxy, false).await;
        assert_eq!(initial.entry_count, 0);
        assert_eq!(initial.total_time_ms, 0);
        assert_eq!(initial.last_entry_timestamp_ms, 0);

        // Disable AH8 so subsequent software Hibern8 transitions run without AH8 wake handshakes.
        processor.controller().configure_auto_hibernate(0);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs_local = HCS_UIC_COMMAND_READY
            | HCS_DEVICE_PRESENT
            | hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs_local);

        let (pd_wake_fail_tx, pd_wake_fail_rx) = sync_mpsc::channel::<()>();
        let (reinit_tx, reinit_rx) = sync_mpsc::channel::<()>();
        let (ssu_failed_tx, ssu_failed_rx) = sync_mpsc::channel::<()>();
        let (ssu_reinit_tx, ssu_reinit_rx) = sync_mpsc::channel::<()>();
        let hardware = thread::spawn(move || {
            // SystemSleep suspend -> resume (period #1).
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
            answer_sleep_resume(&mut utp, &mut uic_regs);

            // RuntimeSleep -> resume (period #2).
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            answer_sleep_resume(&mut utp, &mut uic_regs);

            // RuntimeSleep adopted by SystemSleep -> resume (period #3).
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            answer_sleep_resume(&mut utp, &mut uic_regs);

            // PowerDown suspend -> resume (period #4, ends at HCE = 0).
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            complete_power_down_reinit(&mut utp, &mut uic_regs);

            // RuntimeSleep (period #5) -> PowerDown (normal wake, period #6) -> resume.
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            answer_uic(&mut uic_regs, UicCommandOpcode::DmeHibernateExit, |is| {
                is.set_uic_hibernate_exit_status(true);
            });
            answer_start_stop_unit(&mut utp, StartStopPowerCondition::Active);
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            complete_power_down_reinit(&mut utp, &mut uic_regs);

            // RuntimeSleep (period #7) -> PowerDown when DmeHibernateExit fails:
            // `stop_after_failed_suspend` closes period #7 without counting another entry.
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            assert!(wait_until(|| {
                uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateExit as u32
            }));
            uic_regs.store32(
                HostControllerStatusReg::OFFSET,
                HCS_DEVICE_PRESENT
                    | HCS_UIC_COMMAND_READY
                    | hcs_power_mode_status(PowerModeStatus::PowerFatalError),
            );
            complete_uic_command(&mut uic_regs, 0, 0, |is| {
                is.set_uic_hibernate_exit_status(true);
            });
            pd_wake_fail_tx.send(()).unwrap();
            reinit_rx.recv().unwrap();
            uic_regs.store32(HostControllerStatusReg::OFFSET, hcs_local);
            complete_power_down_reinit(&mut utp, &mut uic_regs);

            // SystemSleep (period #8) resume where DmeHibernateExit succeeds and
            // START STOP UNIT(Active) fails: period ends at DmeHibernateExit and hardware reset
            // recovery neither closes again nor counts another entry.
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
            answer_uic(&mut uic_regs, UicCommandOpcode::DmeHibernateExit, |is| {
                is.set_uic_hibernate_exit_status(true);
            });
            answer_start_stop_unit_with(
                &mut utp,
                StartStopPowerCondition::Active,
                check_condition(ADMIN_SLOT, SenseKey::IllegalRequest.as_u8()).as_bytes(),
                OCS_SUCCESS,
            );
            ssu_failed_tx.send(()).unwrap();
            ssu_reinit_rx.recv().unwrap();
            complete_power_down_reinit(&mut utp, &mut uic_regs);
        });

        let mut p = power.lock().await;

        // SystemSleep suspend counts entry #1 and grows while suspended; resume closes it.
        let before_suspend_ms =
            u64::try_from((zx::BootInstant::get() - zx::BootInstant::ZERO).into_millis()).unwrap();
        assert_eq!(p.suspend().await, Ok(()));
        let after_suspend_ms =
            u64::try_from((zx::BootInstant::get() - zx::BootInstant::ZERO).into_millis()).unwrap();
        let while_suspended = expect_hibernate_period_in_progress(&stats_proxy, true).await;
        assert_eq!(while_suspended.entry_count, 1);
        assert!(while_suspended.last_entry_timestamp_ms >= before_suspend_ms);
        assert!(while_suspended.last_entry_timestamp_ms <= after_suspend_ms);

        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(5)))
            .await;
        p.resume().await;
        let after_sleep = expect_hibernate_period_in_progress(&stats_proxy, false).await;
        assert_eq!(after_sleep.entry_count, 1);
        assert!(after_sleep.total_time_ms >= 5);
        assert_eq!(after_sleep.last_entry_timestamp_ms, while_suspended.last_entry_timestamp_ms);

        // RuntimeSleep counts entry #2 and grows while sleeping; resume closes it.
        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        let while_runtime_sleep = expect_hibernate_period_in_progress(&stats_proxy, true).await;
        assert_eq!(while_runtime_sleep.entry_count, 2);
        assert!(
            while_runtime_sleep.last_entry_timestamp_ms >= while_suspended.last_entry_timestamp_ms
        );
        p.resume().await;
        let after_runtime_wake = expect_hibernate_period_in_progress(&stats_proxy, false).await;
        assert_eq!(after_runtime_wake.entry_count, 2);

        // RuntimeSleep adopted by SystemSleep keeps entry #3 and grows until resume.
        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        let before_adopt = expect_hibernate_period_in_progress(&stats_proxy, true).await;
        assert_eq!(before_adopt.entry_count, 3);
        assert_eq!(p.suspend().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::SystemSleep);
        let while_adopted = expect_hibernate_period_in_progress(&stats_proxy, true).await;
        assert_eq!(while_adopted.entry_count, 3);
        assert_eq!(while_adopted.last_entry_timestamp_ms, before_adopt.last_entry_timestamp_ms);
        p.resume().await;
        let after_adopted = expect_hibernate_period_in_progress(&stats_proxy, false).await;
        assert_eq!(after_adopted.entry_count, 3);
        assert_eq!(after_adopted.last_entry_timestamp_ms, before_adopt.last_entry_timestamp_ms);
        assert!(after_adopted.total_time_ms > before_adopt.total_time_ms);

        // PowerDown suspend counts entry #4 and closes it when `HCE = 0` stops the controller;
        // resume leaves residency unchanged.
        p.inner.manager.power_down_supported = true;
        assert_eq!(p.suspend().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::PowerDown);
        let after_pd = expect_hibernate_period_in_progress(&stats_proxy, false).await;
        assert_eq!(after_pd.entry_count, 4);
        assert!(after_pd.last_entry_timestamp_ms >= before_adopt.last_entry_timestamp_ms);
        p.resume().await;
        let after_pd_resume = expect_hibernate_period_in_progress(&stats_proxy, false).await;
        assert_eq!(after_pd_resume, after_pd);

        // RuntimeSleep (#5) -> PowerDown (#6) wakes first, then enters and closes PowerDown.
        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        let rt_before_pd = expect_hibernate_period_in_progress(&stats_proxy, true).await;
        assert_eq!(rt_before_pd.entry_count, 5);
        assert_eq!(p.suspend().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::PowerDown);
        let after_rt_to_pd = expect_hibernate_period_in_progress(&stats_proxy, false).await;
        assert_eq!(after_rt_to_pd.entry_count, 6);
        assert!(after_rt_to_pd.last_entry_timestamp_ms >= rt_before_pd.last_entry_timestamp_ms);
        p.resume().await;
        let after_rt_to_pd_resume = expect_hibernate_period_in_progress(&stats_proxy, false).await;
        assert_eq!(after_rt_to_pd_resume, after_rt_to_pd);

        // RuntimeSleep (#7) -> PowerDown with failed `DmeHibernateExit` closes #7 via
        // `stop_after_failed_suspend` without counting another entry.
        assert_eq!(p.enter_runtime_sleep().await, Ok(()));
        let rt_before_fail = expect_hibernate_period_in_progress(&stats_proxy, true).await;
        assert_eq!(rt_before_fail.entry_count, 7);
        assert!(p.suspend().await.is_err());
        pd_wake_fail_rx.recv().unwrap();
        assert_eq!(p.power().mode, PowerState::PowerDown);
        let after_fail_suspend = expect_hibernate_period_in_progress(&stats_proxy, false).await;
        assert_eq!(after_fail_suspend.entry_count, 7);
        assert_eq!(
            after_fail_suspend.last_entry_timestamp_ms,
            rt_before_fail.last_entry_timestamp_ms
        );
        reinit_tx.send(()).unwrap();
        p.resume().await;
        let after_fail_resume = expect_hibernate_period_in_progress(&stats_proxy, false).await;
        assert_eq!(after_fail_resume, after_fail_suspend);

        // SystemSleep (#8) resume where `DmeHibernateExit` succeeds and `START STOP UNIT` fails:
        // period closes at `DmeHibernateExit`, and reset recovery keeps entry_count at 8.
        p.inner.manager.power_down_supported = false;
        assert_eq!(p.suspend().await, Ok(()));
        let before_ssu_fail = expect_hibernate_period_in_progress(&stats_proxy, true).await;
        assert_eq!(before_ssu_fail.entry_count, 8);
        {
            let mut resume_fut = pin!(p.resume());
            while ssu_failed_rx.try_recv().is_err() {
                assert!(poll!(resume_fut.as_mut()).is_pending());
                fasync::Timer::new(zx::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            let mid_recovery = expect_hibernate_period_in_progress(&stats_proxy, false).await;
            assert_eq!(mid_recovery.entry_count, 8);
            assert_eq!(
                mid_recovery.last_entry_timestamp_ms,
                before_ssu_fail.last_entry_timestamp_ms
            );
            ssu_reinit_tx.send(()).unwrap();
            resume_fut.await;
            let after_ssu_recovery = expect_hibernate_period_in_progress(&stats_proxy, false).await;
            assert_eq!(after_ssu_recovery, mid_recovery);
        }

        hardware.join().unwrap();
        let _: Result<(), UfsError> = p.quiesce().await;
        drop(p);
        drop(power);
        drop(stats_proxy);
        scope.cancel().await;
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_power_down_suspend_and_resume_restores_crypto_keys_and_retries() {
        let (mmio_vmo, processor) = create_test_processor();
        assert_eq!(processor.controller().enable_inline_crypto(), 64);

        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let restore_calls = Arc::new(AtomicUsize::new(0));
        let restore_calls_srv = Arc::clone(&restore_calls);
        let (crypto_proxy, mut crypto_stream) =
            create_proxy_and_stream::<finlineencryption::ControllerMarker>();
        let crypto_task = fasync::Task::local(async move {
            while let Some(req) = crypto_stream.try_next().await.unwrap() {
                match req {
                    finlineencryption::ControllerRequest::RestoreKeys { responder } => {
                        let attempt = restore_calls_srv.fetch_add(1, Ordering::AcqRel);
                        if attempt == 0 {
                            responder.send(Err(zx::Status::IO.into_raw())).unwrap();
                        } else {
                            responder.send(Ok(())).unwrap();
                        }
                    }
                    other => panic!("Unexpected Controller request: {other:?}"),
                }
            }
        });

        let hardware = thread::spawn(move || {
            // 1. Suspend to `PowerDown` even with active inline encryption keyslots.
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            // 2. Resume call #1 fails at `RestoreKeys` (before BkOps), and call #2 succeeds
            //    completely (including `SetFlag(BackgroundOpsEn)`).
            answer_reinit_through_tur(&mut utp, &mut uic_regs);
            complete_power_down_reinit(&mut utp, &mut uic_regs);
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        mgr.crypto_slots.insert(4, 4096);
        mgr.inline_crypto = Some(crypto_proxy);
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        p.write_crypto_cfg(4, 4096).unwrap();

        assert_eq!(p.suspend().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::PowerDown);
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::PowerDown]);
        assert!(p.hooks().drop_bandwidth_called);
        // Volatile active-slot bitmap cleared on `PowerDown`.
        assert!(!processor.controller().is_crypto_slot_configured(4));

        // Resume retries after attempt #1 fails `RestoreKeys`, and restores slot 4 on attempt #2.
        p.resume().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        assert_eq!(restore_calls.load(Ordering::Acquire), 2);
        assert!(processor.controller().is_crypto_slot_configured(4));

        drop(p);
        drop(power);
        phy_task.await;
        crypto_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_resume_from_power_down_reasserts_cgen_or_fails_if_hce_cleared() {
        let (mmio_vmo, processor) = create_test_processor();
        assert_eq!(processor.controller().enable_inline_crypto(), 64);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
            complete_power_down_reinit(&mut utp, &mut uic_regs);
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        );
        let mut p = power.lock().await;
        assert_eq!(p.suspend().await, Ok(()));
        assert_eq!(p.power().mode, PowerState::PowerDown);

        // 1. Simulate UfsPhy::Init power-cycling the controller domain and leaving
        //    `HCE = 1, CGEN = 0`; `reset_hardware` must re-assert `HCE.CGEN = 1`.
        let vmo_for_hook = mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        p.hooks_mut().on_init_phy = Some(Arc::new(move |_| {
            map_vmo(&vmo_for_hook, MMIO_SIZE).store32(HostControllerEnableReg::OFFSET, 1);
        }));
        p.resume().await;
        assert_eq!(p.power(), DevicePowerState::ACTIVE);
        let check_regs = fake_utp(&mmio_vmo, &processor).regs;
        let hce = HostControllerEnableReg::read(&check_regs);
        assert!(hce.host_controller_enable());
        assert!(hce.crypto_general_enable());

        // 2. If init_phy leaves HCE == 0, ensure_cgen_enabled returns Err(UfsError::IoError).
        p.hooks_mut().on_init_phy = None;
        assert_eq!(p.suspend().await, Ok(()));
        hardware.join().unwrap();
        let vmo_for_zero = mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        p.hooks_mut().on_init_phy = Some(Arc::new(move |_| {
            map_vmo(&vmo_for_zero, MMIO_SIZE).store32(HostControllerEnableReg::OFFSET, 0);
        }));
        let (failed_state, attempts, err) = p.try_resume().await.unwrap_err();
        assert_eq!(err, UfsError::IoError);
        assert_eq!(attempts, HARDWARE_RESET_ATTEMPTS);
        assert_eq!(
            failed_state,
            DevicePowerState {
                mode: PowerState::PowerDown,
                admission: Admission::Wait,
                needs_reset: false,
            }
        );
        drop(p);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    fn test_post_link_startup_delay_gates_nop_out_and_skips_when_absent() {
        use crate::constants::REGISTER_POLL_INTERVAL;
        use crate::testing::nop_in;
        use crate::upiu::{NopOutUpiu, UpiuTransactionCode};

        let run_case = |delay_us: u32, use_reset_hardware: bool| {
            let mut exec = fasync::TestExecutor::new_with_fake_time();
            let t0 = fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get());
            exec.set_fake_time(t0);

            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let mut uic_regs = uic_hardware(&mmio_vmo, HCS_DEVICE_PRESENT);
            let quirks = HostQuirks::for_pdev().with_post_link_startup_delay_us(delay_us);
            let power =
                PowerControl::new(DeviceManager::new(quirks), Arc::clone(&processor), None, ());
            let Poll::Ready(mut p) = exec.run_until_stalled(&mut pin!(power.lock())) else {
                panic!("uncontended power lock stalled");
            };

            let mut bring_up_fut = pin!(async {
                if use_reset_hardware {
                    p.reset_hardware().await.map_err(|err| ("reset_hardware", err))
                } else {
                    p.reset_link_and_init_device().await
                }
            });

            // Drive until `DME_LINKSTARTUP` is issued and waiting on `REGISTER_POLL_INTERVAL`.
            assert!(exec.run_until_stalled(&mut bring_up_fut).is_pending());
            assert_eq!(uic_opcode(&uic_regs), UicCommandOpcode::DmeLinkStartup as u32);
            assert_eq!(utp.doorbell(), 0);

            // Complete `DME_LINKSTARTUP` and advance past the register poll interval so
            // `link_startup` observes `IS.UCCS`.
            complete_uic_command(&mut uic_regs, 0, 0, |is| is.set_uic_link_startup_status(true));
            let after_lss = t0 + REGISTER_POLL_INTERVAL.into();
            exec.set_fake_time(after_lss);
            assert!(exec.wake_expired_timers());
            assert!(exec.run_until_stalled(&mut bring_up_fut).is_pending());

            if delay_us > 0 {
                // `NOP OUT` must not be issued before the configured settle delay elapses.
                assert_eq!(utp.doorbell(), 0);
                let delay = zx::MonotonicDuration::from_micros(i64::from(delay_us));
                exec.set_fake_time(
                    after_lss + (delay - zx::MonotonicDuration::from_micros(1)).into(),
                );
                assert!(!exec.wake_expired_timers());
                assert!(exec.run_until_stalled(&mut bring_up_fut).is_pending());
                assert_eq!(utp.doorbell(), 0);

                // Reaching the deadline wakes the delay timer and issues `NOP OUT`.
                exec.set_fake_time(after_lss + delay.into());
                assert!(exec.wake_expired_timers());
                assert!(exec.run_until_stalled(&mut bring_up_fut).is_pending());
            }

            // `NOP OUT` is now in flight on `ADMIN_SLOT`.
            assert_eq!(utp.doorbell(), 1 << ADMIN_SLOT);
            let req = utp.request::<NopOutUpiu>(ADMIN_SLOT);
            assert_eq!(req.header.trans_type, UpiuTransactionCode::NopOut as u8);

            // Complete `NOP OUT`, then fail the next step (`fDeviceInit`) so the future exits
            // cleanly and releases `ADMIN_SLOT`.
            utp.complete(ADMIN_SLOT, nop_in(ADMIN_SLOT).as_bytes(), OCS_SUCCESS);
            assert!(exec.run_until_stalled(&mut bring_up_fut).is_pending());
            assert_eq!(utp.doorbell(), 1 << ADMIN_SLOT);
            utp.complete(
                ADMIN_SLOT,
                &[],
                OverallCommandStatus::InvalidCommandTableAttributes as u8,
            );
            assert!(matches!(exec.run_until_stalled(&mut bring_up_fut), Poll::Ready(Err(_))));
        };

        // Absent / 0: `NOP OUT` runs immediately after `DME_LINKSTARTUP` without waiting.
        run_case(0, false);
        // Non-zero delay on cold bring-up (`reset_link_and_init_device`).
        run_case(5_000, false);
        // Non-zero delay on reset / `PowerDown` resume (`reset_hardware`).
        run_case(5_000, true);
    }
}
