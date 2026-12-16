// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Serialized background worker for UFS system suspend, resume, and runtime idle power
//! transitions.
//!
//! [`PowerWorker`] sends `SystemSuspend`, `SystemResume`, and `Shutdown` commands over an
//! unbounded MPSC channel to a single background [`PowerWorkerTask`], which acquires
//! [`PowerControl::lock`] for each transition. `SystemResume` switches parked requests to demand
//! wake via [`crate::power::PowerGuard::arm_demand_wake`] without powering hardware up. Between
//! commands, when the device is idle, [`PowerWorkerTask`] steps down on [`LinkIdleState`] and
//! [`IdleModeState`] timers (`LinkIdle` after up to [`LINK_IDLE_MAX_CHECKS`] checks, one per
//! `link_idle_timeout`, then `RuntimeSleep` after `runtime_sleep_timeout`) and services client
//! demand wakes ahead of idle steps.

use std::fmt;
use std::ops::ControlFlow;
use std::pin::pin;
use std::sync::Arc;

use fuchsia_async as fasync;
use fuchsia_inspect::{HistogramProperty, NumericProperty};
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use futures::channel::oneshot::{self, Sender as OneshotSender};
use futures::future::Fuse;
use futures::{FutureExt, StreamExt, select_biased};
use mmio::Mmio;

use crate::power::{Admission, DevicePowerState, PowerControl, PowerGuard, PowerHooks, PowerState};
use crate::transfer_request_processor::{Activity, ActivityState};

/// Maximum `LinkIdle` checks per idle period while auto-hibernate has not yet settled.
///
/// Any software access to a host controller register stops the hardware auto-hibernate idle timer
/// (UFSHCI 4.0 section 5.2.7), so an `HCS` read that comes too early delays hibernate entry. A
/// second check gives auto-hibernate time to settle. The limit stops the worker from checking
/// forever.
const LINK_IDLE_MAX_CHECKS: u8 = 2;

enum PowerCommand {
    SystemSuspend(OneshotSender<Result<(), zx::Status>>),
    SystemResume(OneshotSender<()>),
    Shutdown(OneshotSender<()>),
}

pub struct PowerWorkerParams<M: Mmio, H: PowerHooks> {
    pub power: Arc<PowerControl<M, H>>,
    pub link_idle_timeout: zx::MonotonicDuration,
    pub runtime_sleep_timeout: zx::MonotonicDuration,
}

/// Handle to the serialized background power management worker task.
pub struct PowerWorker {
    tx: UnboundedSender<PowerCommand>,
    request_stop: Box<dyn Fn() + Send + Sync>,
}

impl fmt::Debug for PowerWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PowerWorker").finish_non_exhaustive()
    }
}

impl PowerWorker {
    pub fn spawn<M, H>(scope: &fasync::Scope, params: PowerWorkerParams<M, H>) -> Self
    where
        M: Mmio + Send + Sync + 'static,
        H: PowerHooks + 'static,
    {
        let (tx, power_rx) = mpsc::unbounded();
        let PowerWorkerParams { power, link_idle_timeout, runtime_sleep_timeout } = params;
        let processor = Arc::clone(&power.processor);
        let request_stop = Box::new(move || processor.request_stop());
        scope.spawn(async move {
            let task = PowerWorkerTask {
                power,
                link_idle_timeout,
                runtime_sleep_timeout,
                power_rx,
                phase_generation: 0,
                link_idle: LinkIdleState::Pending { checks: 0 },
                runtime_sleep: IdleModeState::Pending,
                demand_wake_armed_at: None,
            };
            task.run().await;
        });
        Self { tx, request_stop }
    }

    pub async fn suspend(&self) -> Result<(), zx::Status> {
        let (done_tx, done_rx) = oneshot::channel();
        self.tx.unbounded_send(PowerCommand::SystemSuspend(done_tx)).map_err(|_| zx::Status::IO)?;
        done_rx.await.map_err(|_| zx::Status::CANCELED)?
    }

    /// Completes system resume once demand-wake admission is armed, deferring hardware bring-up
    /// until client IO arrives.
    pub async fn resume(&self) -> Result<(), zx::Status> {
        let (armed_tx, armed_rx) = oneshot::channel();
        self.tx.unbounded_send(PowerCommand::SystemResume(armed_tx)).map_err(|_| zx::Status::IO)?;
        armed_rx.await.map_err(|_| zx::Status::CANCELED)
    }

    /// Enqueues `Shutdown` and then signals `request_stop()` so an interrupted suspend drain
    /// always observes `Shutdown` already queued in `power_rx` before looping.
    pub async fn shutdown(&self) {
        let (done_tx, done_rx) = oneshot::channel();
        let sent = self.tx.unbounded_send(PowerCommand::Shutdown(done_tx)).is_ok();
        (self.request_stop)();
        if sent {
            let _ = done_rx.await;
        }
    }
}

/// Progress of `LinkIdle` within an idle period (`phase_generation`), combined with cached
/// permanent availability from [`PowerGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkIdleState {
    /// Available for this boot with `checks` auto-hibernate rechecks already performed in this
    /// idle period (strictly less than [`LINK_IDLE_MAX_CHECKS`]).
    Pending { checks: u8 },
    /// Already attempted in the current idle period; waits for new activity.
    Tried,
    /// Permanently unavailable for this boot (missing PHY/AH8 config, or latched disabled).
    Unavailable,
}

impl LinkIdleState {
    fn is_pending(self) -> bool {
        matches!(self, Self::Pending { .. })
    }

    fn reset_if_available(self) -> Self {
        match self {
            Self::Pending { .. } | Self::Tried => Self::Pending { checks: 0 },
            Self::Unavailable => Self::Unavailable,
        }
    }

    fn with_availability(self, available: bool) -> Self {
        // Availability only latches false for the lifetime of a boot, so `Unavailable` is sticky.
        if !available { Self::Unavailable } else { self }
    }

    /// Records a check that found auto-hibernate not yet settled, advancing to [`Self::Tried`]
    /// once [`LINK_IDLE_MAX_CHECKS`] checks have run in this idle period.
    fn record_unsettled_check(self) -> Self {
        match self {
            Self::Pending { checks } => {
                let next = checks.saturating_add(1);
                if next >= LINK_IDLE_MAX_CHECKS {
                    Self::Tried
                } else {
                    Self::Pending { checks: next }
                }
            }
            Self::Tried => Self::Tried,
            Self::Unavailable => Self::Unavailable,
        }
    }
}

/// Progress of one runtime idle mode within an idle period (`phase_generation`), combined with
/// cached permanent availability from [`PowerGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleModeState {
    /// Available for this boot and not yet attempted in the current idle period.
    Pending,
    /// Already attempted in the current idle period; waits for new activity.
    Tried,
    /// Permanently unavailable for this boot (missing PHY/AH8 config, or latched disabled).
    Unavailable,
}

impl IdleModeState {
    fn reset_if_available(self) -> Self {
        match self {
            Self::Pending | Self::Tried => Self::Pending,
            Self::Unavailable => Self::Unavailable,
        }
    }

    fn with_availability(self, available: bool) -> Self {
        if !available {
            Self::Unavailable
        } else {
            match self {
                Self::Pending => Self::Pending,
                Self::Tried => Self::Tried,
                Self::Unavailable => Self::Pending,
            }
        }
    }
}

/// What [`PowerWorkerTask`] does when its idle timer next expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleStep {
    /// No timer: asleep, stalled on a timed-out slot, or no available idle transition remains.
    Hold,
    /// Device is busy and client IO is open.
    ///
    /// Waits for `link_idle_timeout` without watching activity changes so high IO rates wake the
    /// worker at most once per timeout.
    Busy,
    LinkIdle,
    RuntimeSleep,
}

enum WaitOutcome {
    Command(PowerCommand),
    Activity,
    IdleTimer,
    Stopped,
}

struct PowerWorkerTask<M: Mmio, H: PowerHooks> {
    power: Arc<PowerControl<M, H>>,
    link_idle_timeout: zx::MonotonicDuration,
    runtime_sleep_timeout: zx::MonotonicDuration,
    power_rx: UnboundedReceiver<PowerCommand>,
    /// Activity generation that `link_idle` and `runtime_sleep` belong to.
    phase_generation: u64,
    link_idle: LinkIdleState,
    runtime_sleep: IdleModeState,
    /// When `SystemResume` armed demand wake; cleared before hardware bring-up starts or on a
    /// dark-wake re-suspend so the histogram records only the idle wait before the first IO.
    demand_wake_armed_at: Option<zx::MonotonicInstant>,
}

impl<M, H> PowerWorkerTask<M, H>
where
    M: Mmio + Send + Sync + 'static,
    H: PowerHooks,
{
    fn sync_availability(
        guard: &PowerGuard<'_, M, H>,
        link_idle: &mut LinkIdleState,
        runtime_sleep: &mut IdleModeState,
    ) {
        *link_idle = link_idle.with_availability(guard.link_idle_available());
        *runtime_sleep = runtime_sleep.with_availability(guard.runtime_sleep_available());
    }

    fn reset_idle_epoch(link_idle: &mut LinkIdleState, runtime_sleep: &mut IdleModeState) {
        *link_idle = link_idle.reset_if_available();
        *runtime_sleep = runtime_sleep.reset_if_available();
    }

    fn any_idle_mode_available(&self) -> bool {
        self.link_idle != LinkIdleState::Unavailable
            || self.runtime_sleep != IdleModeState::Unavailable
    }

    /// Decides the next idle timer step and deadline for `power` and `activity`, sampled together.
    ///
    /// Leaves `(IdleStep::Hold, None)` when `LinkIdle` was already tried without entering and
    /// runtime sleep is `Tried` or `Unavailable`; client activity resets `Pending` for available
    /// modes.
    fn next_idle_step(
        &mut self,
        power: DevicePowerState,
        activity: Activity,
    ) -> (IdleStep, Option<zx::MonotonicInstant>) {
        if !self.any_idle_mode_available() {
            return (IdleStep::Hold, None);
        }
        let now = fasync::MonotonicInstant::now().into_zx();
        match activity.state {
            ActivityState::Busy if power.allows_client_io() => {
                return (IdleStep::Busy, Some(now + self.link_idle_timeout));
            }
            ActivityState::Busy | ActivityState::Stalled => {
                return (IdleStep::Hold, None);
            }
            ActivityState::Idle => {}
        }
        if self.phase_generation != activity.generation {
            self.phase_generation = activity.generation;
            Self::reset_idle_epoch(&mut self.link_idle, &mut self.runtime_sleep);
        }
        match power.mode {
            PowerState::RuntimeSleep | PowerState::SystemSleep | PowerState::PowerDown => {
                (IdleStep::Hold, None)
            }
            PowerState::Active | PowerState::LinkIdle => {
                debug_assert!(
                    !power.needs_reset,
                    "active or link-idle power state must not retain needs_reset"
                );
                if power.mode == PowerState::Active && self.link_idle.is_pending() {
                    (IdleStep::LinkIdle, Some(now + self.link_idle_timeout))
                } else if self.runtime_sleep == IdleModeState::Pending {
                    (IdleStep::RuntimeSleep, Some(now + self.runtime_sleep_timeout))
                } else {
                    (IdleStep::Hold, None)
                }
            }
        }
    }

    /// Services a pending demand wake from `LinkIdle`, `RuntimeSleep`, or post-resume
    /// `SystemSleep` / `PowerDown`.
    async fn handle_wake(&mut self) {
        let mut guard = self.power.lock().await;
        if guard.processor.requests().needs_wake() {
            if let Some(armed_at) = self.demand_wake_armed_at.take() {
                let delay_ms = u64::try_from(
                    (fasync::MonotonicInstant::now().into_zx() - armed_at).into_millis(),
                )
                .unwrap_or(0);
                guard.inspect().demand_wake_delay_ms.insert(delay_ms);
            }
            guard.resume().await;
        }
        Self::sync_availability(&guard, &mut self.link_idle, &mut self.runtime_sleep);
    }

    /// Waits for a `power_rx` command, `deadline`, or client activity after `generation`.
    ///
    /// Watches activity when `step` is not [`IdleStep::Busy`] and either an idle mode is
    /// available or `watch_activity` is true. The caller sets `watch_activity` while admission
    /// is [`Admission::RequestWake`], so the first parked IO wakes the worker even when runtime
    /// idle modes are unavailable.
    async fn wait_for_next_event(
        &mut self,
        generation: u64,
        step: IdleStep,
        deadline: Option<zx::MonotonicInstant>,
        watch_activity: bool,
    ) -> WaitOutcome {
        let any_idle_mode = self.any_idle_mode_available();
        let mut cmd_fut = pin!(self.power_rx.next());
        let mut activity_fut = pin!(match step {
            IdleStep::Busy => Fuse::terminated(),
            IdleStep::Hold | IdleStep::LinkIdle | IdleStep::RuntimeSleep => {
                if any_idle_mode || watch_activity {
                    self.power.processor.wait_for_activity_change(generation).fuse()
                } else {
                    Fuse::terminated()
                }
            }
        });
        let mut timer_fut = pin!(match deadline {
            Some(deadline) => fasync::Timer::new(deadline).fuse(),
            None => Fuse::terminated(),
        });
        select_biased! {
            cmd = cmd_fut => cmd.map_or(WaitOutcome::Stopped, WaitOutcome::Command),
            () = activity_fut => WaitOutcome::Activity,
            () = timer_fut => WaitOutcome::IdleTimer,
        }
    }

    async fn handle_command(&mut self, cmd: PowerCommand) -> ControlFlow<()> {
        match cmd {
            PowerCommand::Shutdown(done_tx) => {
                let _ = done_tx.send(());
                ControlFlow::Break(())
            }
            PowerCommand::SystemSuspend(done_tx) => {
                Self::reset_idle_epoch(&mut self.link_idle, &mut self.runtime_sleep);
                let mut guard = self.power.lock().await;
                if self.demand_wake_armed_at.take().is_some() {
                    guard.inspect().dark_wake_resuspend_count.add(1);
                }
                let res = guard.suspend().await;
                Self::sync_availability(&guard, &mut self.link_idle, &mut self.runtime_sleep);
                drop(guard);
                let _ = done_tx.send(res.map_err(zx::Status::from));
                ControlFlow::Continue(())
            }
            PowerCommand::SystemResume(armed_tx) => {
                Self::reset_idle_epoch(&mut self.link_idle, &mut self.runtime_sleep);
                let mut guard = self.power.lock().await;
                if guard.arm_demand_wake() {
                    self.demand_wake_armed_at = Some(fasync::MonotonicInstant::now().into_zx());
                }
                Self::sync_availability(&guard, &mut self.link_idle, &mut self.runtime_sleep);
                drop(guard);
                let _ = armed_tx.send(());
                ControlFlow::Continue(())
            }
        }
    }

    /// Attempts `LinkIdle` entry via [`PowerGuard::enter_link_idle`] if `idle_gen` is still
    /// current.
    ///
    /// Leaves `link_idle` [`LinkIdleState::Pending`] for up to [`LINK_IDLE_MAX_CHECKS`] checks
    /// when hardware auto-hibernate has not yet settled.
    async fn try_enter_link_idle(&mut self, idle_gen: u64) {
        if !self.link_idle.is_pending() {
            return;
        }
        let mut guard = self.power.lock().await;
        Self::sync_availability(&guard, &mut self.link_idle, &mut self.runtime_sleep);
        if !self.link_idle.is_pending() || guard.processor.activity_generation() != idle_gen {
            return;
        }
        let res = guard.enter_link_idle().await;
        self.phase_generation = idle_gen;
        let not_entered = res.is_ok() && guard.power().mode == PowerState::Active;
        self.link_idle = if not_entered {
            self.link_idle.record_unsettled_check()
        } else {
            LinkIdleState::Tried
        };
        Self::sync_availability(&guard, &mut self.link_idle, &mut self.runtime_sleep);
    }

    /// Enters `RuntimeSleep` if no activity arrived since `idle_gen`.
    ///
    /// On failure, marks runtime sleep tried (or `Unavailable` if permanently disabled) and
    /// resets `link_idle` back to `Pending` when available so the PHY re-parks.
    async fn try_enter_runtime_sleep(&mut self, idle_gen: u64) {
        if self.runtime_sleep != IdleModeState::Pending {
            return;
        }
        let mut guard = self.power.lock().await;
        Self::sync_availability(&guard, &mut self.link_idle, &mut self.runtime_sleep);
        if guard.processor.activity_generation() != idle_gen {
            return;
        }
        if self.runtime_sleep != IdleModeState::Pending {
            // Runtime sleep just became `Unavailable`; re-park in `LinkIdle` if still available.
            self.link_idle = self.link_idle.reset_if_available();
            self.phase_generation = idle_gen;
            return;
        }
        let outcome = guard.enter_runtime_sleep().await;
        self.phase_generation = idle_gen;
        match outcome {
            Ok(()) => {
                Self::reset_idle_epoch(&mut self.link_idle, &mut self.runtime_sleep);
            }
            Err(_) => {
                self.link_idle = self.link_idle.reset_if_available();
                self.runtime_sleep = IdleModeState::Tried;
            }
        }
        Self::sync_availability(&guard, &mut self.link_idle, &mut self.runtime_sleep);
    }

    fn break_on_closed_channel() -> ControlFlow<()> {
        log::warn!("PowerWorker command channel closed without Shutdown; exiting");
        ControlFlow::Break(())
    }

    /// Samples the device, waits for the next event, and handles it.
    async fn run_once(&mut self) -> ControlFlow<()> {
        let (power, activity, needs_wake) = {
            let reqs = self.power.processor.requests();
            (reqs.power(), reqs.activity(), reqs.needs_wake())
        };
        // Serve a queued command before a demand wake, so a system suspend does not wake the
        // hardware first.
        match self.power_rx.try_recv() {
            Ok(cmd) => return self.handle_command(cmd).await,
            Err(e) if e.is_empty() => {}
            Err(_) => return Self::break_on_closed_channel(),
        }
        if needs_wake {
            Self::reset_idle_epoch(&mut self.link_idle, &mut self.runtime_sleep);
            self.handle_wake().await;
            return ControlFlow::Continue(());
        }

        let watch_activity = power.admission == Admission::RequestWake;
        let (step, deadline) = self.next_idle_step(power, activity);
        match self.wait_for_next_event(activity.generation, step, deadline, watch_activity).await {
            WaitOutcome::Stopped => return Self::break_on_closed_channel(),
            WaitOutcome::Command(cmd) => return self.handle_command(cmd).await,
            WaitOutcome::Activity => {}
            WaitOutcome::IdleTimer => match step {
                IdleStep::Hold | IdleStep::Busy => {}
                IdleStep::LinkIdle => self.try_enter_link_idle(activity.generation).await,
                IdleStep::RuntimeSleep => {
                    self.try_enter_runtime_sleep(activity.generation).await;
                }
            },
        }
        ControlFlow::Continue(())
    }

    async fn run(mut self) {
        {
            let guard = self.power.lock().await;
            Self::sync_availability(&guard, &mut self.link_idle, &mut self.runtime_sleep);
        }
        while self.run_once().await.is_continue() {}
    }
}

#[cfg(test)]
pub mod tests {
    use std::cell::Cell;
    use std::future::{Future, pending};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc as sync_mpsc;
    use std::task::Poll;
    use std::thread;

    use diagnostics_assertions::assert_data_tree;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_hardware_rpmb as frpmb;
    use fidl_fuchsia_hardware_ufs as fufs;
    use fidl_fuchsia_hardware_ufs_phy as fufs_phy;
    use fidl_fuchsia_mem::Range;
    use fuchsia_inspect::hierarchy::ExponentialHistogram;
    use fuchsia_inspect::{self as inspect, reader as inspect_reader};
    use fuchsia_sync::Mutex;
    use futures::{TryStreamExt, poll};
    use mmio::region::MmioRegion;
    use mmio::vmo::VmoMemory;
    use mmio::{ReadableRegister, Register};
    use zerocopy::IntoBytes;
    use zerocopy::byteorder::big_endian::U32;

    use super::*;
    use crate::constants::{
        AUTO_HIBERNATE_TIMER_US, HARDWARE_RESET_ATTEMPTS, RPMB_FRAME_SIZE, RPMB_LUN,
    };
    use crate::controller::RegisterAccess;
    use crate::device_manager::DeviceManager;
    use crate::inspect::LinkState;
    use crate::power::tests::{
        TestPowerHooks, complete_reinit_after_ah8, fake_failing_link_idle_phy,
    };
    use crate::query::{Attribute, Flag, QueryOpcode, QueryUpiu};
    use crate::quirks::HostQuirks;
    use crate::registers::{
        AutoHibernateIdleTimerReg, CapabilityReg, HostControllerEnableReg, HostControllerStatusReg,
        PowerModeStatus, UtrListDoorBellReg, UtrListRunStopReg,
    };
    use crate::rpmb::UfsRpmbServer;
    use crate::scsi::{ScsiOpcode, StartStopPowerCondition};
    use crate::server::UfsServer;
    use crate::testing::fake_ufs::{
        CAP_AUTO_HIBERNATE_SUPPORT, FakeMmio, HCS_ACTIVE_LINK, HCS_UIC_COMMAND_READY,
        complete_uic_command, hcs_power_mode_status, uic_hardware, uic_opcode, wait_until,
    };
    use crate::testing::{
        ADMIN_SLOT, OCS_SUCCESS, PAGE_SIZE, TestProcessor, answer_admin_query,
        answer_runtime_sleep_entry, answer_sleep_resume, answer_start_stop_unit,
        answer_system_suspend, answer_uic, complete_power_down_reinit, create_test_processor,
        create_test_processor_with_power_domain, expire_deadline, fake_phy, fake_utp, io_callback,
        reject_admin_query, scsi_response, ufs_histogram_samples, wait_async,
        wait_for_any_doorbell,
    };
    use crate::transfer_request_processor::{DataTransfer, TransferRequestProcessor};
    use crate::uic::UicCommandOpcode;
    use crate::upiu::{CommandUpiu, UpiuTransactionCode};
    use crate::{Bus, PlatformPower, UfsError};

    pub fn spawn_test_power_worker_with_timeouts<H: PowerHooks + 'static>(
        scope: &fasync::Scope,
        power: Arc<PowerControl<crate::testing::fake_ufs::FakeMmio, H>>,
        link_idle_timeout: zx::MonotonicDuration,
        runtime_sleep_timeout: zx::MonotonicDuration,
    ) -> PowerWorker {
        PowerWorker::spawn(
            scope,
            PowerWorkerParams { power, link_idle_timeout, runtime_sleep_timeout },
        )
    }

    fn spawn_test_power_worker<H: PowerHooks + 'static>(
        scope: &fasync::Scope,
        power: Arc<PowerControl<crate::testing::fake_ufs::FakeMmio, H>>,
    ) -> PowerWorker {
        spawn_test_power_worker_with_timeouts(
            scope,
            power,
            zx::MonotonicDuration::from_seconds(60),
            zx::MonotonicDuration::from_seconds(60),
        )
    }

    #[fuchsia::test]
    async fn test_power_worker_suspend_and_resume_from_power_down_restores_clients() {
        let phy_powered = Arc::new(AtomicBool::new(true));
        let (mmio_vmo, processor) =
            create_test_processor_with_power_domain(Arc::clone(&phy_powered));
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);

        let phy_powered_for_phy = Arc::clone(&phy_powered);
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let (entered_phy_active_tx, entered_phy_active_rx) = oneshot::channel();
        let (allow_phy_active_tx, allow_phy_active_rx) = oneshot::channel();
        let phy_task = fasync::Task::spawn(async move {
            let mut entered_tx = Some(entered_phy_active_tx);
            let mut allow_rx = Some(allow_phy_active_rx);
            while let Some(req) = phy_stream.try_next().await.unwrap() {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        if state == fufs_phy::PowerState::Active {
                            if let Some(tx) = entered_tx.take() {
                                let _ = tx.send(());
                            }
                            if let Some(rx) = allow_rx.take() {
                                let _ = rx.await;
                            }
                        }
                        phy_powered_for_phy
                            .store(state == fufs_phy::PowerState::Active, Ordering::Release);
                        responder.send(Ok(())).unwrap();
                    }
                    fufs_phy::UfsPhyRequest::Init { responder, .. } => {
                        responder.send(Ok(())).unwrap();
                    }
                    fufs_phy::UfsPhyRequest::PrePowerModeChange { responder } => {
                        responder.send(Ok(())).unwrap();
                    }
                    other => panic!("unexpected UfsPhy request: {other:?}"),
                }
            }
        });

        let hardware = thread::spawn(move || {
            // 0. Answer RPMB Unit Descriptor read during UfsRpmbServer::new.
            assert!(utp.wait_for_doorbell(ADMIN_SLOT), "RPMB descriptor query not issued");
            let mut q: QueryUpiu = utp.request(ADMIN_SLOT);
            q.header.trans_type = UpiuTransactionCode::QueryResponse as u8;
            q.header.response = 1;
            utp.complete(ADMIN_SLOT, q.as_bytes(), OCS_SUCCESS);

            // 1. Suspend to PowerDown.
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);

            // 2. Full PowerDown re-initialization once PHY Active is released.
            complete_power_down_reinit(&mut utp, &mut uic_regs);

            // 3. Service the 3 paused client requests released once PowerState::Active is reached.
            let mut seen_block = false;
            let mut seen_rpmb = false;
            let mut seen_ufs_query = false;
            for _ in 0..3 {
                let slot = wait_for_any_doorbell(&utp);
                if slot == ADMIN_SLOT {
                    let mut q: QueryUpiu = utp.request(ADMIN_SLOT);
                    assert_eq!(q.opcode, QueryOpcode::ReadFlag as u8);
                    assert_eq!(q.idn, Flag::DeviceInit as u8);
                    q.header.trans_type = UpiuTransactionCode::QueryResponse as u8;
                    q.value = U32::new(1);
                    utp.complete(ADMIN_SLOT, q.as_bytes(), OCS_SUCCESS);
                    seen_ufs_query = true;
                } else {
                    let cmd: CommandUpiu = utp.request(slot);
                    match (cmd.header.lun, cmd.cdb[0]) {
                        (0, op) if op == ScsiOpcode::Write10 as u8 => seen_block = true,
                        (RPMB_LUN, op) if op == ScsiOpcode::SecurityProtocolOut as u8 => {
                            seen_rpmb = true;
                        }
                        other => panic!("unexpected client SCSI command: {other:?}"),
                    }
                    utp.complete(slot, scsi_response(slot, 0).as_bytes(), OCS_SUCCESS);
                }
            }
            assert!(seen_block && seen_rpmb && seen_ufs_query);
        });

        let scope = fasync::Scope::new();
        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.auto_hibernate_timer_us = AUTO_HIBERNATE_TIMER_US;
        mgr.init_inspect(&ufs_node);
        mgr.power_down_supported = true;
        inspector.root().record(ufs_node);

        let rpmb_server = Arc::new(UfsRpmbServer::new(&mgr, Arc::clone(&processor)).await.unwrap());
        let (rpmb_proxy, rpmb_stream) = create_proxy_and_stream::<frpmb::RpmbMarker>();
        scope.spawn(rpmb_server.serve(rpmb_stream));

        let ufs_server = Arc::new(UfsServer::new(Arc::clone(&processor), Arc::clone(mgr.flags())));
        let (ufs_proxy, ufs_stream) = create_proxy_and_stream::<fufs::UfsMarker>();
        scope.spawn(async move {
            let _ = ufs_server.serve(ufs_stream).await;
        });

        let hooks = PlatformPower::new(
            Arc::clone(processor.controller()),
            Bus::Pdev { interconnect_path: None },
            Some(phy_proxy.clone()),
            scope.to_handle(),
        );
        let power =
            Arc::new(PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), hooks));
        let worker = spawn_test_power_worker(&scope, Arc::clone(&power));

        assert_eq!(worker.suspend().await, Ok(()));
        {
            let p = power.lock().await;
            assert_eq!(p.power().mode, PowerState::PowerDown);
            assert_eq!(p.register_access(), RegisterAccess::Off);
            assert!(!p.power().allows_client_io());
        }

        // Queue Block Write(10), fuchsia.hardware.ufs ReadFlag, and fuchsia.hardware.rpmb Request
        // while suspended; all three must park on paused client IO admission.
        let (block_completion, block_rx) = io_callback();
        let block_submitter = {
            let processor = Arc::clone(&processor);
            let write_vmo = Arc::new(zx::Vmo::create(PAGE_SIZE).unwrap());
            thread::spawn(move || {
                processor.submit_io(
                    0,
                    ScsiOpcode::build_write_10_cdb(0, 1),
                    Some(DataTransfer::write(write_vmo, 0, PAGE_SIZE as u32)),
                    block_completion,
                );
            })
        };
        let mut block_fut = pin!(block_rx);
        let flag = fufs::Flag { type_: Some(fufs::FlagType::DeviceInit), ..Default::default() };
        let mut ufs_fut = pin!(ufs_proxy.read_flag(&flag));
        let rpmb_vmo = zx::Vmo::create(RPMB_FRAME_SIZE).unwrap();
        let mut rpmb_fut = pin!(rpmb_proxy.request(frpmb::Request {
            tx_frames: Range { vmo: rpmb_vmo, offset: 0, size: RPMB_FRAME_SIZE },
            rx_frames: None,
        }));
        assert!(poll!(&mut block_fut).is_pending());
        assert!(poll!(&mut ufs_fut).is_pending());
        assert!(poll!(&mut rpmb_fut).is_pending());
        assert!(
            wait_async(|| processor.requests().blocked_on_admission() == 3).await,
            "expected block, Ufs, and Rpmb clients to park on client IO admission"
        );

        // Early-ack `PowerWorker::resume()` returns `Ok(())` before hardware bring-up completes,
        // while switching admission from Wait to RequestWake triggers demand wake for the 3 parked
        // clients.
        assert_eq!(worker.resume().await, Ok(()));
        entered_phy_active_rx.await.unwrap();
        assert!(poll!(&mut block_fut).is_pending());
        assert!(poll!(&mut ufs_fut).is_pending());
        assert!(poll!(&mut rpmb_fut).is_pending());
        assert!(!processor.requests().power().allows_client_io());
        assert_data_tree!(inspector, root: {
            ufs: contains {
                power_suspended: true,
                controller: contains {
                    LinkState: LinkState::Off as u64,
                    background_operations: contains {
                        is_background_op_enabled: false,
                    },
                },
            }
        });

        // Release PHY power-up; demand-wake re-init completes and all 3 parked clients finish.
        allow_phy_active_tx.send(()).unwrap();
        assert_eq!(block_fut.await.unwrap().io_status(), Ok(()));
        block_submitter.join().unwrap();
        assert_eq!(ufs_fut.await.unwrap(), Ok(1));
        assert_eq!(rpmb_fut.await.unwrap(), Ok(()));

        assert_eq!(power.lock().await.power(), DevicePowerState::ACTIVE);
        assert_ne!(
            processor
                .controller()
                .with_mmio_unchecked(|mmio| AutoHibernateIdleTimerReg::read(mmio).0),
            0
        );
        assert_data_tree!(inspector, root: {
            ufs: contains {
                power_suspended: false,
                controller: contains {
                    background_operations: contains {
                        is_background_op_enabled: true,
                    },
                },
            }
        });
        let hierarchy = inspect_reader::read(&inspector).await.unwrap();
        assert_eq!(ufs_histogram_samples(&hierarchy, "wake_latency_us"), 1);

        worker.shutdown().await;
        drop(ufs_proxy);
        drop(rpmb_proxy);
        {
            let mut guard = power.lock().await;
            let _ = guard.quiesce().await;
        }
        assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        scope.cancel().await;
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_runtime_power_task_enters_link_idle_sleep_and_wakes_on_io() {
        let (mmio_vmo, processor) = create_test_processor();
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);

        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_calls = Arc::new(Mutex::new(Vec::<fufs_phy::PowerState>::new()));
        let phy_calls_clone = Arc::clone(&phy_calls);
        let (entered_sleep_tx, entered_sleep_rx) = oneshot::channel();
        let mut entered_sleep_tx = Some(entered_sleep_tx);
        let (client_dispatched_tx, client_dispatched_rx) = oneshot::channel();
        let (finish_client_tx, finish_client_rx) = sync_mpsc::channel();
        let phy_task = fasync::Task::spawn(async move {
            while let Some(req) = phy_stream.try_next().await.unwrap() {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        phy_calls_clone.lock().push(state);
                        responder.send(Ok(())).unwrap();
                        if state == fufs_phy::PowerState::HibernateSleep
                            && let Some(tx) = entered_sleep_tx.take()
                        {
                            let _ = tx.send(());
                        }
                    }
                    other => panic!("Unexpected UfsPhy request: {other:?}"),
                }
            }
        });

        let hardware = thread::spawn(move || {
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            answer_sleep_resume(&mut utp, &mut uic_regs);

            let client_slot = wait_for_any_doorbell(&utp);
            let cmd: CommandUpiu = utp.request(client_slot);
            assert_eq!(cmd.header.lun, 0);
            assert_eq!(cmd.cdb[0], ScsiOpcode::TestUnitReady as u8);
            let _ = client_dispatched_tx.send(());
            finish_client_rx.recv().unwrap();
            utp.complete(client_slot, scsi_response(client_slot, 0).as_bytes(), OCS_SUCCESS);
        });

        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        ));
        let _worker = spawn_test_power_worker_with_timeouts(
            &scope,
            Arc::clone(&power),
            zx::MonotonicDuration::from_millis(5),
            zx::MonotonicDuration::from_millis(15),
        );

        entered_sleep_rx.await.unwrap();
        assert!(wait_async(|| processor.requests().power().mode == PowerState::RuntimeSleep).await);

        let cdb = ScsiOpcode::build_test_unit_ready_cdb();
        let client_processor = Arc::clone(&processor);
        let client_task = fasync::Task::local(async move {
            let tx = client_processor.begin_client_transaction().await?;
            tx.send_scsi_command(0, cdb, None).await
        });
        client_dispatched_rx.await.unwrap();
        {
            let mut guard = power.lock().await;
            assert_eq!(guard.power().mode, PowerState::Active);
            finish_client_tx.send(()).unwrap();
            assert!(client_task.await.is_ok());
            let _ = guard.quiesce().await;
        }
        scope.cancel().await;
        drop(_worker);
        drop(power);
        phy_task.await;
        hardware.join().unwrap();

        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::LinkIdle,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::HibernateSleep,
                fufs_phy::PowerState::Active,
            ]
        );
    }

    /// While a client transaction is open with every slot free, the worker polls once per
    /// `link_idle_timeout` until the transaction drops and then enters `LinkIdle`.
    #[fuchsia::test]
    async fn test_runtime_power_task_enters_link_idle_after_client_transaction_ends() {
        let (mmio_vmo, processor) = create_test_processor();
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        // An open client transaction keeps the device `Active` with no slot in use.
        let transaction = processor.begin_client_transaction().await.unwrap();
        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        ));
        let worker = spawn_test_power_worker_with_timeouts(
            &scope,
            Arc::clone(&power),
            zx::MonotonicDuration::from_millis(5),
            zx::MonotonicDuration::from_seconds(60),
        );
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(30)))
            .await;
        assert_eq!(processor.requests().power().mode, PowerState::Active);
        assert!(phy_calls.lock().is_empty());

        drop(transaction);
        assert!(
            wait_async(|| processor.requests().power().mode == PowerState::LinkIdle).await,
            "power worker did not enter LinkIdle after the client transaction ended"
        );
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::LinkIdle]);

        worker.shutdown().await;
        scope.cancel().await;
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_power_worker_runs_once_per_timeout_under_sustained_io() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(UtrListRunStopReg::OFFSET, 1);
        });
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, 0);

        let scope = fasync::Scope::new();
        let (_tx, power_rx) = mpsc::unbounded();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            None,
            (),
        ));
        let mut worker_task = PowerWorkerTask {
            power,
            link_idle_timeout: zx::MonotonicDuration::from_seconds(60),
            runtime_sleep_timeout: zx::MonotonicDuration::from_seconds(60),
            power_rx,
            phase_generation: 0,
            link_idle: LinkIdleState::Unavailable,
            runtime_sleep: IdleModeState::Pending,
            demand_wake_armed_at: None,
        };
        let iterations = Cell::new(0);
        {
            let mut worker = pin!(async {
                while worker_task.run_once().await.is_continue() {
                    iterations.set(iterations.get() + 1);
                }
            });
            // The idle worker arms its `RuntimeSleep` timer (`LinkIdle` is unavailable with no
            // PHY) and waits for activity.
            assert!(poll!(worker.as_mut()).is_pending());

            let tx = processor.begin_client_transaction().await.unwrap();
            for _ in 0..100 {
                let mut io =
                    pin!(tx.send_scsi_command(0, ScsiOpcode::build_test_unit_ready_cdb(), None,));
                assert!(poll!(io.as_mut()).is_pending());
                assert!(poll!(worker.as_mut()).is_pending());
                utp.complete(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
                assert_eq!(io.await, Ok(()));
                assert!(poll!(worker.as_mut()).is_pending());
            }
        }
        // The first IO ends the idle wait. After that the worker waits out its `LinkIdle` timeout
        // before it samples the device again, so the IO rate does not set its wake rate.
        assert_eq!(iterations.get(), 1);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_runtime_power_task_does_not_retry_failed_link_idle() {
        let phy_powered = Arc::new(AtomicBool::new(true));
        let (mmio_vmo, processor) =
            create_test_processor_with_power_domain(Arc::clone(&phy_powered));
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let (phy_proxy, phy_calls, phy_task) =
            fake_failing_link_idle_phy(Arc::clone(&phy_powered), 0);

        // Rollback to PHY `Active` succeeds in place without resetting the hardware, so the only
        // UTP transaction is the client command below.
        let hardware = thread::spawn(move || {
            let slot = wait_for_any_doorbell(&utp);
            utp.complete(slot, scsi_response(slot, 0).as_bytes(), OCS_SUCCESS);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        // With runtime sleep off, the idle timer holds once `LinkIdle` has failed and rolled back.
        mgr.disable_runtime_sleep("disabled for test");
        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        ));
        let worker = spawn_test_power_worker_with_timeouts(
            &scope,
            Arc::clone(&power),
            zx::MonotonicDuration::from_millis(5),
            zx::MonotonicDuration::from_millis(5),
        );

        assert!(
            wait_async(|| {
                phy_calls.lock().len() == 2
                    && processor.requests().power() == DevicePowerState::ACTIVE
            })
            .await,
            "Link-Idle failure did not roll back cleanly"
        );
        assert!(power.lock().await.link_idle_disabled());
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(50)))
            .await;
        assert_eq!(
            &*phy_calls.lock(),
            &[fufs_phy::PowerState::LinkIdle, fufs_phy::PowerState::Active]
        );
        assert_eq!(
            processor
                .begin_client_transaction()
                .await
                .unwrap()
                .send_scsi_command(0, ScsiOpcode::build_test_unit_ready_cdb(), None)
                .await,
            Ok(())
        );
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(25)))
            .await;
        assert_eq!(
            &*phy_calls.lock(),
            &[fufs_phy::PowerState::LinkIdle, fufs_phy::PowerState::Active]
        );
        assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        {
            let p = power.lock().await;
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
        }
        assert_data_tree!(inspector, root: {
            ufs: contains {
                link_idle_count: 0u64,
                link_idle_disabled: true,
                runtime_sleep_disabled: true,
                link_vote_error_count: 1u64,
            }
        });

        worker.shutdown().await;
        scope.cancel().await;
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_unsettled_link_idle_advances_to_sleep_or_hold() {
        let (mmio_vmo, processor) = create_test_processor();
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let _uic_regs = uic_hardware(&mmio_vmo, HCS_ACTIVE_LINK);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let (_tx, power_rx) = mpsc::unbounded();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        ));
        let mut worker_task = PowerWorkerTask {
            power: Arc::clone(&power),
            link_idle_timeout: zx::MonotonicDuration::from_millis(15),
            runtime_sleep_timeout: zx::MonotonicDuration::from_millis(1000),
            power_rx,
            phase_generation: 0,
            link_idle: LinkIdleState::Pending { checks: 0 },
            runtime_sleep: IdleModeState::Pending,
            demand_wake_armed_at: None,
        };
        assert_eq!(power.lock().await.enter_link_idle().await, Ok(()));
        assert_eq!(processor.requests().power().mode, PowerState::Active);
        let (power_state, activity) = {
            let reqs = processor.requests();
            (reqs.power(), reqs.activity())
        };

        // `(Pending, Pending)` when link has not settled allows one more check before marking
        // `link_idle` `Tried` (`RuntimeSleep`).
        assert_eq!(worker_task.next_idle_step(power_state, activity).0, IdleStep::LinkIdle);
        worker_task.try_enter_link_idle(activity.generation).await;
        assert_eq!(worker_task.link_idle, LinkIdleState::Pending { checks: 1 });
        assert_eq!(worker_task.next_idle_step(power_state, activity).0, IdleStep::LinkIdle);
        worker_task.try_enter_link_idle(activity.generation).await;
        assert_eq!(worker_task.link_idle, LinkIdleState::Tried);
        assert_eq!(worker_task.runtime_sleep, IdleModeState::Pending);
        assert_eq!(worker_task.next_idle_step(power_state, activity).0, IdleStep::RuntimeSleep);

        // `(Pending, Tried)` when link has not settled holds after `LINK_IDLE_MAX_CHECKS`.
        worker_task.link_idle = LinkIdleState::Pending { checks: 0 };
        worker_task.runtime_sleep = IdleModeState::Tried;
        for _ in 0..LINK_IDLE_MAX_CHECKS {
            assert_eq!(worker_task.next_idle_step(power_state, activity).0, IdleStep::LinkIdle);
            worker_task.try_enter_link_idle(activity.generation).await;
        }
        assert_eq!(worker_task.link_idle, LinkIdleState::Tried);
        assert_eq!(worker_task.next_idle_step(power_state, activity), (IdleStep::Hold, None));

        // `(Pending, Unavailable)` when link has not settled holds while preserving `Unavailable`.
        power.lock().await.disable_runtime_sleep("disabled for test");
        worker_task.link_idle = LinkIdleState::Pending { checks: 0 };
        worker_task.runtime_sleep = IdleModeState::Unavailable;
        for _ in 0..LINK_IDLE_MAX_CHECKS {
            assert_eq!(worker_task.next_idle_step(power_state, activity).0, IdleStep::LinkIdle);
            worker_task.try_enter_link_idle(activity.generation).await;
        }
        assert_eq!(worker_task.link_idle, LinkIdleState::Tried);
        assert_eq!(worker_task.runtime_sleep, IdleModeState::Unavailable);
        assert_eq!(worker_task.next_idle_step(power_state, activity), (IdleStep::Hold, None));

        // Advancing `activity.generation` resets `link_idle` and its check counter while
        // preserving `runtime_sleep = Unavailable`.
        let next_activity =
            Activity { state: ActivityState::Idle, generation: activity.generation + 1 };
        assert_eq!(worker_task.next_idle_step(power_state, next_activity).0, IdleStep::LinkIdle);
        assert_eq!(worker_task.link_idle, LinkIdleState::Pending { checks: 0 });
        assert_eq!(worker_task.runtime_sleep, IdleModeState::Unavailable);
        assert!(phy_calls.lock().is_empty());

        drop(worker_task);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_runtime_power_task_enters_runtime_sleep_when_link_idle_skips() {
        let (mmio_vmo, processor) = create_test_processor();
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let start = zx::MonotonicInstant::get();
        let hardware = thread::spawn(move || {
            assert!(
                utp.wait_for_doorbell(ADMIN_SLOT),
                "ReadAttribute(BackgroundOpStatus) not issued after LinkIdle skipped"
            );
            let elapsed_before_sleep = zx::MonotonicInstant::get() - start;
            let mut q: QueryUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(q.opcode, QueryOpcode::ReadAttribute as u8);
            assert_eq!(q.idn, Attribute::BackgroundOpStatus as u8);
            q.header.trans_type = UpiuTransactionCode::QueryResponse as u8;
            q.value = U32::new(0);
            utp.complete(ADMIN_SLOT, q.as_bytes(), OCS_SUCCESS);

            answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
            answer_start_stop_unit(&mut utp, StartStopPowerCondition::Sleep);
            answer_uic(&mut uic_regs, UicCommandOpcode::DmeHibernateEnter, |is| {
                is.set_uic_hibernate_enter_status(true);
            });
            elapsed_before_sleep
        });

        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        ));
        let worker = spawn_test_power_worker_with_timeouts(
            &scope,
            Arc::clone(&power),
            zx::MonotonicDuration::from_millis(15),
            zx::MonotonicDuration::from_millis(1),
        );
        assert!(
            wait_async(|| processor.requests().power().mode == PowerState::RuntimeSleep).await,
            "runtime power task did not move on to runtime Sleep after LinkIdle skipped"
        );
        let elapsed_before_sleep = hardware.join().unwrap();
        assert!(
            elapsed_before_sleep >= zx::MonotonicDuration::from_millis(15),
            "expected >= 1 LinkIdle timeout (15 ms), got {elapsed_before_sleep:?}"
        );
        worker.shutdown().await;
        {
            let mut p = power.lock().await;
            assert_eq!(p.power().mode, PowerState::RuntimeSleep);
            assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::HibernateSleep]);

            p.allow_register_access();
            let _ = p.quiesce().await;
        }
        scope.cancel().await;
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_runtime_power_task_parks_idle_timer_after_failed_or_skipped_sleep() {
        let phy_powered = Arc::new(AtomicBool::new(true));
        let (mmio_vmo, processor) =
            create_test_processor_with_power_domain(Arc::clone(&phy_powered));
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let mut uic_regs = uic_hardware(&mmio_vmo, 0);
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        // Enter LinkIdle cleanly, fail the `Active` vote in `enter_runtime_sleep`, then succeed
        // the fallback `Active` vote inside `resume()`'s `reset_hardware()` without unpowered
        // MMIO accesses.
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_calls = Arc::new(Mutex::new(Vec::<fufs_phy::PowerState>::new()));
        let phy_calls_task = Arc::clone(&phy_calls);
        let phy_powered_task = Arc::clone(&phy_powered);
        let phy_task = fasync::Task::spawn(async move {
            let mut active_failures_left = 1usize;
            while let Some(req) = phy_stream.try_next().await.unwrap() {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        phy_calls_task.lock().push(state);
                        if state == fufs_phy::PowerState::Active && active_failures_left > 0 {
                            active_failures_left -= 1;
                            let _ = responder.send(Err(zx::Status::IO.into_raw()));
                        } else {
                            phy_powered_task
                                .store(state == fufs_phy::PowerState::Active, Ordering::Release);
                            let _ = responder.send(Ok(()));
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

        let reinit_done = Arc::new(AtomicBool::new(false));
        let reinit_done_hw = Arc::clone(&reinit_done);
        let hardware = thread::spawn(move || {
            complete_reinit_after_ah8(&mut utp, &mut uic_regs);
            reinit_done_hw.store(true, Ordering::Release);
        });

        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        ));
        let worker = spawn_test_power_worker_with_timeouts(
            &scope,
            Arc::clone(&power),
            zx::MonotonicDuration::from_millis(5),
            zx::MonotonicDuration::from_millis(5),
        );

        assert!(
            wait_async(|| {
                reinit_done.load(Ordering::Acquire)
                    && processor.requests().power() == DevicePowerState::ACTIVE
            })
            .await,
            "runtime power task did not reset back to Active after failed sleep wake"
        );
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(30)))
            .await;

        worker.shutdown().await;
        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::LinkIdle,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::Active,
            ]
        );
        assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        {
            let p = power.lock().await;
            assert!(p.link_idle_disabled());
            assert!(!p.runtime_sleep_disabled());
            assert_eq!(p.power(), DevicePowerState::ACTIVE);
        }

        scope.cancel().await;
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_runtime_power_task_reenters_link_idle_when_sleep_deferral_fails() {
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

        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_calls = Arc::new(Mutex::new(Vec::<fufs_phy::PowerState>::new()));
        let phy_calls_task = Arc::clone(&phy_calls);
        let phy_powered_task = Arc::clone(&phy_powered);
        let phy_task = fasync::Task::spawn(async move {
            while let Some(req) = phy_stream.try_next().await.unwrap() {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        phy_calls_task.lock().push(state);
                        phy_powered_task
                            .store(state == fufs_phy::PowerState::Active, Ordering::Release);
                        let _ = responder.send(Ok(()));
                    }
                    other => panic!("Unexpected UfsPhy request: {other:?}"),
                }
            }
        });

        let sleep_queries = Arc::new(AtomicUsize::new(0));
        let sleep_queries_hw = Arc::clone(&sleep_queries);
        let hardware = thread::spawn(move || {
            reject_admin_query(
                &mut utp,
                QueryOpcode::ReadAttribute,
                Attribute::BackgroundOpStatus as u8,
            );
            sleep_queries_hw.fetch_add(1, Ordering::Release);

            let client_slot = wait_for_any_doorbell(&utp);
            assert_ne!(client_slot, ADMIN_SLOT);
            let cmd: CommandUpiu = utp.request(client_slot);
            assert_eq!(cmd.header.lun, 0);
            assert_eq!(cmd.cdb[0], ScsiOpcode::TestUnitReady as u8);
            utp.complete(client_slot, scsi_response(client_slot, 0).as_bytes(), OCS_SUCCESS);

            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            sleep_queries_hw.fetch_add(1, Ordering::Release);
        });

        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        ));
        let worker = spawn_test_power_worker_with_timeouts(
            &scope,
            Arc::clone(&power),
            zx::MonotonicDuration::from_millis(5),
            zx::MonotonicDuration::from_millis(5),
        );

        assert!(
            wait_async(|| {
                sleep_queries.load(Ordering::Acquire) == 1 && phy_calls.lock().len() == 3
            })
            .await,
            "runtime power task did not re-park PHY in LinkIdle after failed sleep deferral query"
        );
        // Stay idle past another timeout window to confirm no second sleep attempt runs.
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(30)))
            .await;

        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::LinkIdle,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::LinkIdle,
            ]
        );
        assert_eq!(sleep_queries.load(Ordering::Acquire), 1);
        {
            let p = power.lock().await;
            assert!(!p.runtime_sleep_disabled());
            assert_eq!(
                p.power(),
                DevicePowerState {
                    mode: PowerState::LinkIdle,
                    admission: Admission::RequestWake,
                    needs_reset: false,
                }
            );
        }

        // New activity ends the hold period and allows RuntimeSleep to succeed on the next idle.
        assert_eq!(
            processor
                .begin_client_transaction()
                .await
                .unwrap()
                .send_scsi_command(0, ScsiOpcode::build_test_unit_ready_cdb(), None)
                .await,
            Ok(())
        );
        assert!(
            wait_async(|| {
                sleep_queries.load(Ordering::Acquire) == 2
                    && processor.requests().power().mode == PowerState::RuntimeSleep
            })
            .await,
            "runtime power task did not enter RuntimeSleep after new activity"
        );

        worker.shutdown().await;
        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::LinkIdle,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::LinkIdle,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::LinkIdle,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::HibernateSleep,
            ]
        );
        assert!(!power.lock().await.runtime_sleep_disabled());
        scope.cancel().await;
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_stalled_admin_slot_holds_idle_timer_and_wakes_on_reclaim() {
        let (mmio_vmo, processor) = create_test_processor();
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let mut nop = Box::pin(processor.send_nop_out());
        assert!(poll!(nop.as_mut()).is_pending());
        expire_deadline(&processor, ADMIN_SLOT);
        processor.handle_expired_slots().await;
        assert_eq!(nop.await, Err(UfsError::Timeout));

        let (_tx, power_rx) = mpsc::unbounded();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        ));
        let mut worker_task = PowerWorkerTask {
            power: Arc::clone(&power),
            link_idle_timeout: zx::MonotonicDuration::from_millis(5),
            runtime_sleep_timeout: zx::MonotonicDuration::from_millis(60_000),
            power_rx,
            phase_generation: 0,
            link_idle: LinkIdleState::Pending { checks: 0 },
            runtime_sleep: IdleModeState::Pending,
            demand_wake_armed_at: None,
        };

        let (power_state, activity) = {
            let reqs = processor.requests();
            (reqs.power(), reqs.activity())
        };
        assert_eq!(activity.state, ActivityState::Stalled);
        assert_eq!(worker_task.next_idle_step(power_state, activity), (IdleStep::Hold, None));

        // While stalled, `run_once()` stays parked on `wait_for_activity_change` rather than
        // polling on a timer; reclaiming the timed-out admin slot wakes it cleanly.
        {
            let mut once = pin!(worker_task.run_once());
            assert!(poll!(once.as_mut()).is_pending());
            utp.clear_doorbell(ADMIN_SLOT);
            assert!(!processor.process_slot_completion(ADMIN_SLOT));
            assert!(matches!(
                poll!(once.as_mut()),
                std::task::Poll::Ready(ControlFlow::Continue(()))
            ));
        }

        let (power_state, activity) = {
            let reqs = processor.requests();
            (reqs.power(), reqs.activity())
        };
        assert_eq!(activity.state, ActivityState::Idle);
        assert_eq!(worker_task.next_idle_step(power_state, activity).0, IdleStep::LinkIdle);
        worker_task.try_enter_link_idle(activity.generation).await;
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::LinkIdle]);

        drop(worker_task);
        drop(power);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_power_worker_holds_without_timers_when_modes_unavailable() {
        let (_mmio_vmo, processor) = create_test_processor();

        // 1. With PHY missing (`link_idle` unavailable) and `runtime_sleep_disabled`, both modes
        //    become `Unavailable` on startup and no idle/busy timer is armed.
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.disable_runtime_sleep("disabled for test");
        let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), None, ()));
        let (_tx, power_rx) = mpsc::unbounded();
        let mut worker_task = PowerWorkerTask {
            power: Arc::clone(&power),
            link_idle_timeout: zx::MonotonicDuration::from_millis(5),
            runtime_sleep_timeout: zx::MonotonicDuration::from_millis(5),
            power_rx,
            phase_generation: 0,
            link_idle: LinkIdleState::Pending { checks: 0 },
            runtime_sleep: IdleModeState::Pending,
            demand_wake_armed_at: None,
        };
        PowerWorkerTask::sync_availability(
            &power.lock().await,
            &mut worker_task.link_idle,
            &mut worker_task.runtime_sleep,
        );
        assert_eq!(worker_task.link_idle, LinkIdleState::Unavailable);
        assert_eq!(worker_task.runtime_sleep, IdleModeState::Unavailable);
        let idle = Activity { generation: 0, state: ActivityState::Idle };
        let busy = Activity { generation: 1, state: ActivityState::Busy };
        assert_eq!(
            worker_task.next_idle_step(DevicePowerState::ACTIVE, idle),
            (IdleStep::Hold, None)
        );
        assert_eq!(
            worker_task.next_idle_step(DevicePowerState::ACTIVE, busy),
            (IdleStep::Hold, None)
        );

        // 2. On a PHY-equipped controller without `CAP.AUTOH8`, `configure_auto_hibernate()`
        //    clears `auto_hibernate_timer_us = 0`, so `link_idle` is `Unavailable` and
        //    `next_idle_step` steps straight to `RuntimeSleep` (or `Hold` once `runtime_sleep`
        //    also latches disabled).
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);
        let mgr_no_ah8 = DeviceManager::new(HostQuirks::default());
        let power_no_ah8 =
            Arc::new(PowerControl::new(mgr_no_ah8, Arc::clone(&processor), Some(phy_proxy), ()));
        {
            let mut guard = power_no_ah8.lock().await;
            assert!(!guard.configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US));
            assert_eq!(guard.auto_hibernate_timer_us, 0);
            assert!(!guard.link_idle_available());
        }
        worker_task.power = Arc::clone(&power_no_ah8);
        PowerWorkerTask::sync_availability(
            &power_no_ah8.lock().await,
            &mut worker_task.link_idle,
            &mut worker_task.runtime_sleep,
        );
        assert_eq!(worker_task.link_idle, LinkIdleState::Unavailable);
        assert_eq!(worker_task.runtime_sleep, IdleModeState::Pending);
        assert_eq!(
            worker_task.next_idle_step(DevicePowerState::ACTIVE, idle).0,
            IdleStep::RuntimeSleep
        );
        power_no_ah8.lock().await.disable_runtime_sleep("disabled for test");
        PowerWorkerTask::sync_availability(
            &power_no_ah8.lock().await,
            &mut worker_task.link_idle,
            &mut worker_task.runtime_sleep,
        );
        assert!(!worker_task.any_idle_mode_available());
        assert_eq!(
            worker_task.next_idle_step(DevicePowerState::ACTIVE, idle),
            (IdleStep::Hold, None)
        );

        // 3. Full spawned worker with both modes disabled holds indefinitely without issuing UTP
        //    queries.
        let scope = fasync::Scope::new();
        let worker = spawn_test_power_worker_with_timeouts(
            &scope,
            Arc::clone(&power),
            zx::MonotonicDuration::from_millis(5),
            zx::MonotonicDuration::from_millis(5),
        );
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(25)))
            .await;
        assert_eq!(
            processor.controller().with_mmio(|m| UtrListDoorBellReg::read(m).door_bell()),
            0
        );
        worker.shutdown().await;
        scope.cancel().await;
        drop(worker_task);
        drop(power_no_ah8);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_runtime_power_task_reparks_in_link_idle_after_failed_or_unavailable_sleep() {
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

        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_calls = Arc::new(Mutex::new(Vec::<fufs_phy::PowerState>::new()));
        let phy_calls_task = Arc::clone(&phy_calls);
        let phy_powered_task = Arc::clone(&phy_powered);
        let phy_task = fasync::Task::spawn(async move {
            while let Some(req) = phy_stream.try_next().await.unwrap() {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        phy_calls_task.lock().push(state);
                        phy_powered_task
                            .store(state == fufs_phy::PowerState::Active, Ordering::Release);
                        let _ = responder.send(Ok(()));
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

        let reinit_done = Arc::new(AtomicBool::new(false));
        let reinit_done_hw = Arc::clone(&reinit_done);
        let hardware = thread::spawn(move || {
            assert!(utp.wait_for_doorbell(ADMIN_SLOT), "BackgroundOpStatus not issued");
            let mut q: QueryUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(q.opcode, QueryOpcode::ReadAttribute as u8);
            assert_eq!(q.idn, Attribute::BackgroundOpStatus as u8);
            q.header.trans_type = UpiuTransactionCode::QueryResponse as u8;
            q.value = U32::new(0);
            utp.complete(ADMIN_SLOT, q.as_bytes(), OCS_SUCCESS);

            answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
            // Reject `START STOP UNIT(Sleep)` inside `enter_sleep()` to latch
            // `runtime_sleep_disabled = true`.
            assert!(utp.wait_for_doorbell(ADMIN_SLOT), "START STOP UNIT(Sleep) not issued");
            utp.complete(ADMIN_SLOT, scsi_response(ADMIN_SLOT, 0).as_bytes(), 1);
            complete_reinit_after_ah8(&mut utp, &mut uic_regs);
            reinit_done_hw.store(true, Ordering::Release);
        });

        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        ));
        let worker = spawn_test_power_worker_with_timeouts(
            &scope,
            Arc::clone(&power),
            zx::MonotonicDuration::from_millis(5),
            zx::MonotonicDuration::from_millis(5),
        );

        assert!(
            wait_async(|| {
                reinit_done.load(Ordering::Acquire)
                    && processor.requests().power().mode == PowerState::LinkIdle
            })
            .await,
            "runtime power task did not re-park PHY in LinkIdle after failed enter_sleep"
        );
        // Stay idle past additional timeouts to verify no further sleep attempts run.
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(30)))
            .await;

        worker.shutdown().await;
        assert_eq!(
            &*phy_calls.lock(),
            &[
                fufs_phy::PowerState::LinkIdle,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::Active,
                fufs_phy::PowerState::LinkIdle,
            ]
        );
        {
            let p = power.lock().await;
            assert!(!p.link_idle_disabled());
            assert!(p.runtime_sleep_disabled());
            assert_eq!(p.power().mode, PowerState::LinkIdle);
        }

        // Also verify `try_enter_runtime_sleep` when `runtime_sleep_disabled` is already latched
        // resets `link_idle` to `Pending` and marks `runtime_sleep` `Unavailable`, so an `Active`
        // controller re-parks in `LinkIdle`.
        {
            let mut p = power.lock().await;
            p.set_state(PowerState::Active, false);
        }
        let (_tx, power_rx) = mpsc::unbounded();
        let mut worker_task = PowerWorkerTask {
            power: Arc::clone(&power),
            link_idle_timeout: zx::MonotonicDuration::from_millis(5),
            runtime_sleep_timeout: zx::MonotonicDuration::from_millis(5),
            power_rx,
            phase_generation: processor.activity_generation(),
            link_idle: LinkIdleState::Tried,
            runtime_sleep: IdleModeState::Pending,
            demand_wake_armed_at: None,
        };
        let idle_gen = processor.activity_generation();
        worker_task.try_enter_runtime_sleep(idle_gen).await;
        assert_eq!(worker_task.link_idle, LinkIdleState::Pending { checks: 0 });
        assert_eq!(worker_task.runtime_sleep, IdleModeState::Unavailable);
        let (p_state, activity) = {
            let reqs = processor.requests();
            (reqs.power(), reqs.activity())
        };
        assert_eq!(worker_task.next_idle_step(p_state, activity).0, IdleStep::LinkIdle);

        scope.cancel().await;
        drop(worker_task);
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_worker_admin_commands_do_not_invalidate_idle_gen() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let _uic_regs = uic_hardware(&mmio_vmo, 0);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            reject_admin_query(
                &mut utp,
                QueryOpcode::ReadAttribute,
                Attribute::BackgroundOpStatus as u8,
            );
        });

        let (_tx, power_rx) = mpsc::unbounded();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            TestPowerHooks::default(),
        ));
        let mut worker_task = PowerWorkerTask {
            power: Arc::clone(&power),
            link_idle_timeout: zx::MonotonicDuration::from_millis(5),
            runtime_sleep_timeout: zx::MonotonicDuration::from_millis(5),
            power_rx,
            phase_generation: 0,
            link_idle: LinkIdleState::Tried,
            runtime_sleep: IdleModeState::Pending,
            demand_wake_armed_at: None,
        };

        let gen_before = processor.activity_generation();
        worker_task.try_enter_runtime_sleep(gen_before).await;
        // Worker admin queries must not advance `activity_generation`, so `phase_generation`
        // matches `activity_generation` and re-parks in `LinkIdle` once before holding.
        assert_eq!(processor.activity_generation(), gen_before);
        assert_eq!(worker_task.phase_generation, gen_before);
        assert_eq!(worker_task.link_idle, LinkIdleState::Pending { checks: 0 });
        assert_eq!(worker_task.runtime_sleep, IdleModeState::Tried);
        let (p_state, activity) = {
            let reqs = processor.requests();
            (reqs.power(), reqs.activity())
        };
        assert_eq!(worker_task.next_idle_step(p_state, activity).0, IdleStep::LinkIdle);
        worker_task.try_enter_link_idle(gen_before).await;
        assert_eq!(worker_task.link_idle, LinkIdleState::Tried);
        let (p_state, activity) = {
            let reqs = processor.requests();
            (reqs.power(), reqs.activity())
        };
        assert_eq!(worker_task.next_idle_step(p_state, activity), (IdleStep::Hold, None));

        drop(worker_task);
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_run_once_serves_queued_system_suspend_before_demand_wake() {
        let (mmio_vmo, processor) = create_test_processor();
        processor
            .controller()
            .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, _phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
        });

        let (power_tx, power_rx) = mpsc::unbounded();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        ));
        {
            let mut p = power.lock().await;
            assert_eq!(p.enter_runtime_sleep().await, Ok(()));
            assert_eq!(p.power().mode, PowerState::RuntimeSleep);
        }

        // Park a client so `needs_wake` is true, then queue `SystemSuspend` before `run_once()`.
        let mut client_fut = pin!(processor.begin_client_transaction());
        assert!(poll!(&mut client_fut).is_pending());
        assert!(processor.requests().needs_wake());

        let (done_tx, done_rx) = oneshot::channel();
        power_tx.unbounded_send(PowerCommand::SystemSuspend(done_tx)).unwrap();

        let mut worker_task = PowerWorkerTask {
            power: Arc::clone(&power),
            link_idle_timeout: zx::MonotonicDuration::from_millis(5),
            runtime_sleep_timeout: zx::MonotonicDuration::from_millis(5),
            power_rx,
            phase_generation: 0,
            link_idle: LinkIdleState::Pending { checks: 0 },
            runtime_sleep: IdleModeState::Pending,
            demand_wake_armed_at: None,
        };
        assert!(worker_task.run_once().await.is_continue());
        assert_eq!(done_rx.await.unwrap(), Ok(()));
        assert_eq!(
            processor.requests().power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::Wait,
                needs_reset: false,
            }
        );

        drop(client_fut);
        drop(worker_task);
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_dark_wake_early_ack_resume_and_resuspend_skips_hardware_bringup() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            // Only the initial suspend and the eventual IO-triggered demand wake touch hardware.
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
            answer_sleep_resume(&mut utp, &mut uic_regs);
        });

        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        ));
        let worker = spawn_test_power_worker(&scope, Arc::clone(&power));

        assert_eq!(worker.suspend().await, Ok(()));
        assert_eq!(
            power.lock().await.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::Wait,
                needs_reset: false,
            }
        );

        // Dark wake: resume switches admission to RequestWake without waking hardware.
        assert_eq!(worker.resume().await, Ok(()));
        assert_eq!(
            power.lock().await.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::RequestWake,
                needs_reset: false,
            }
        );
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::HibernateSleep]);

        // Re-suspend before any client IO arrives: returns admission to Wait with zero HW calls.
        assert_eq!(worker.suspend().await, Ok(()));
        assert_eq!(
            power.lock().await.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::Wait,
                needs_reset: false,
            }
        );
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::HibernateSleep]);

        // Dark wake where client IO parks while suspend arrives before the worker polls the wake:
        // suspend wins, the client stays parked without touching hardware, and the next resume
        // wakes and serves it.
        assert_eq!(worker.resume().await, Ok(()));
        let mut parked_client = pin!(processor.begin_client_transaction());
        assert!(poll!(parked_client.as_mut()).is_pending());
        assert!(processor.requests().needs_wake());
        assert_eq!(worker.suspend().await, Ok(()));
        assert_eq!(
            power.lock().await.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::Wait,
                needs_reset: false,
            }
        );
        assert!(!processor.requests().needs_wake());
        assert!(poll!(parked_client.as_mut()).is_pending());
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::HibernateSleep]);

        assert_eq!(worker.resume().await, Ok(()));
        let tx = parked_client.await.unwrap();
        assert_eq!(power.lock().await.power(), DevicePowerState::ACTIVE);
        assert_eq!(
            &*phy_calls.lock(),
            &[fufs_phy::PowerState::HibernateSleep, fufs_phy::PowerState::Active]
        );
        drop(tx);

        worker.shutdown().await;
        {
            let mut p = power.lock().await;
            let _ = p.quiesce().await;
        }
        scope.cancel().await;
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_dark_wake_resume_after_failed_suspend_repairs_on_first_client_io() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            // Suspend fails at DME_HIBERNATE_ENTER so needs_reset becomes true.
            answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
            assert!(utp.wait_for_doorbell(ADMIN_SLOT));
            utp.complete(ADMIN_SLOT, scsi_response(ADMIN_SLOT, 0).as_bytes(), OCS_SUCCESS);
            assert!(wait_until(
                || uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateEnter as u32
            ));
            complete_uic_command(&mut uic_regs, 1, 0, |_| {});

            // First client IO triggers full hardware reset (`exit_sleep` skipped).
            complete_power_down_reinit(&mut utp, &mut uic_regs);
            // Subsequent suspend succeeds cleanly.
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
        });

        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        ));
        let worker = spawn_test_power_worker(&scope, Arc::clone(&power));

        assert_eq!(worker.suspend().await, Err(zx::Status::INTERNAL));
        assert!(power.lock().await.power().needs_reset);

        // Dark wake: resume arms RequestWake without touching hardware until client IO arrives.
        assert_eq!(worker.resume().await, Ok(()));
        assert_eq!(
            power.lock().await.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::RequestWake,
                needs_reset: true,
            }
        );
        assert!(phy_calls.lock().is_empty());

        let tx = processor.begin_client_transaction().await.unwrap();
        assert_eq!(power.lock().await.power(), DevicePowerState::ACTIVE);
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::Active]);
        drop(tx);

        assert_eq!(worker.suspend().await, Ok(()));
        assert_eq!(power.lock().await.power().mode, PowerState::SystemSleep);

        worker.shutdown().await;
        {
            let mut p = power.lock().await;
            p.allow_register_access_for_reset();
            let _ = p.quiesce().await;
        }
        scope.cancel().await;
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_resuspend_after_dark_wake_preserves_needs_reset() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

        let hardware = thread::spawn(move || {
            // Suspend fails at DME_HIBERNATE_ENTER so needs_reset becomes true.
            answer_admin_query(&mut utp, QueryOpcode::ClearFlag, Flag::BackgroundOpsEn as u8);
            assert!(utp.wait_for_doorbell(ADMIN_SLOT));
            utp.complete(ADMIN_SLOT, scsi_response(ADMIN_SLOT, 0).as_bytes(), OCS_SUCCESS);
            assert!(wait_until(
                || uic_opcode(&uic_regs) == UicCommandOpcode::DmeHibernateEnter as u32
            ));
            complete_uic_command(&mut uic_regs, 1, 0, |_| {});

            // Next client wake must go directly through hardware reset, not `exit_sleep`.
            complete_power_down_reinit(&mut utp, &mut uic_regs);
        });

        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        ));
        let worker = spawn_test_power_worker(&scope, Arc::clone(&power));

        assert_eq!(worker.suspend().await, Err(zx::Status::INTERNAL));
        assert_eq!(worker.resume().await, Ok(()));
        assert!(phy_calls.lock().is_empty());

        // Dark-wake re-suspend re-parks admission while preserving `needs_reset`.
        assert_eq!(worker.suspend().await, Ok(()));
        assert_eq!(
            power.lock().await.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::Wait,
                needs_reset: true,
            }
        );
        assert!(phy_calls.lock().is_empty());

        assert_eq!(worker.resume().await, Ok(()));
        let tx = processor.begin_client_transaction().await.unwrap();
        assert_eq!(power.lock().await.power(), DevicePowerState::ACTIVE);
        assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::Active]);
        drop(tx);

        worker.shutdown().await;
        {
            let mut p = power.lock().await;
            let _ = p.quiesce().await;
        }
        scope.cancel().await;
        drop(power);
        phy_task.await;
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    #[should_panic(expected = "UFS hardware reset failed during resume from DevicePowerState { \
                    mode: SystemSleep, admission: RequestWake, \
                    needs_reset: false } after 3 attempt(s): UFS PHY error: IO")]
    async fn test_failed_demand_wake_panics_on_reset_failure() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        // Fail `exit_sleep` and every fallback `reset_hardware` `SetPowerState(Active)` call.
        let (phy_proxy, _phy_calls, _phy_task) = fake_phy(1 + HARDWARE_RESET_ATTEMPTS as usize);

        let _hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
        });

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = false;
        let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), Some(phy_proxy), ()));
        let (_tx, power_rx) = mpsc::unbounded();
        let mut worker_task = PowerWorkerTask {
            power: Arc::clone(&power),
            link_idle_timeout: zx::MonotonicDuration::from_seconds(60),
            runtime_sleep_timeout: zx::MonotonicDuration::from_seconds(60),
            power_rx,
            phase_generation: 0,
            link_idle: LinkIdleState::Pending { checks: 0 },
            runtime_sleep: IdleModeState::Pending,
            demand_wake_armed_at: None,
        };

        let (suspend_tx, suspend_rx) = oneshot::channel();
        assert!(
            worker_task.handle_command(PowerCommand::SystemSuspend(suspend_tx)).await.is_continue()
        );
        assert_eq!(suspend_rx.await, Ok(Ok(())));

        let (resume_tx, resume_rx) = oneshot::channel();
        assert!(
            worker_task.handle_command(PowerCommand::SystemResume(resume_tx)).await.is_continue()
        );
        assert_eq!(resume_rx.await, Ok(()));

        let mut tx_fut = pin!(processor.begin_client_transaction());
        assert!(poll!(&mut tx_fut).is_pending());
        assert!(processor.requests().needs_wake());
        let _ = worker_task.run_once().await;
    }

    fn setup_suspended_inspect_worker<H: PowerHooks>(
        exec: &mut fasync::TestExecutor,
        hooks: H,
    ) -> (
        Arc<TransferRequestProcessor<FakeMmio>>,
        inspect::Inspector,
        PowerWorkerTask<FakeMmio, H>,
        UnboundedSender<PowerCommand>,
    ) {
        let (_mmio_vmo, processor) = create_test_processor();
        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);

        let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), None, hooks));
        {
            let mut lock_fut = pin!(power.lock());
            let Poll::Ready(mut guard) = exec.run_until_stalled(&mut lock_fut) else {
                panic!("power lock stalled unexpectedly");
            };
            guard.set_state(PowerState::SystemSleep, false);
        }

        let (tx, power_rx) = mpsc::unbounded();
        let worker_task = PowerWorkerTask {
            power,
            link_idle_timeout: zx::MonotonicDuration::from_seconds(60),
            runtime_sleep_timeout: zx::MonotonicDuration::from_seconds(60),
            power_rx,
            phase_generation: 0,
            link_idle: LinkIdleState::Unavailable,
            runtime_sleep: IdleModeState::Unavailable,
            demand_wake_armed_at: None,
        };
        (processor, inspector, worker_task, tx)
    }

    fn send_resume<H: PowerHooks>(
        exec: &mut fasync::TestExecutor,
        worker_task: &mut PowerWorkerTask<FakeMmio, H>,
    ) {
        let (tx, mut rx) = oneshot::channel();
        assert!(matches!(
            exec.run_until_stalled(&mut pin!(
                worker_task.handle_command(PowerCommand::SystemResume(tx))
            )),
            Poll::Ready(ControlFlow::Continue(()))
        ));
        assert_eq!(exec.run_until_stalled(&mut rx), Poll::Ready(Ok(())));
    }

    fn send_suspend<H: PowerHooks>(
        exec: &mut fasync::TestExecutor,
        worker_task: &mut PowerWorkerTask<FakeMmio, H>,
    ) {
        let (tx, mut rx) = oneshot::channel();
        assert!(matches!(
            exec.run_until_stalled(&mut pin!(
                worker_task.handle_command(PowerCommand::SystemSuspend(tx))
            )),
            Poll::Ready(ControlFlow::Continue(()))
        ));
        assert_eq!(exec.run_until_stalled(&mut rx), Poll::Ready(Ok(Ok(()))));
    }

    #[test]
    fn test_dark_wake_resuspend_increments_counter_without_histogram_sample() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let t0 = fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get());
        exec.set_fake_time(t0);
        let (_processor, inspector, mut worker_task, _tx) =
            setup_suspended_inspect_worker(&mut exec, ());

        send_resume(&mut exec, &mut worker_task);
        exec.set_fake_time(t0 + fasync::MonotonicDuration::from_millis(125));
        send_suspend(&mut exec, &mut worker_task);

        assert_data_tree!(@executor exec, inspector, root: {
            ufs: contains {
                dark_wake_resuspend_count: 1u64,
                demand_wake_delay_ms: ExponentialHistogram {
                    floor: 1u64,
                    initial_step: 1u64,
                    step_multiplier: 2u64,
                    counts: Vec::<u64>::new(),
                    indexes: Some(Vec::<usize>::new()),
                    size: 19,
                },
            }
        });

        // A duplicate suspend while already suspended must not double-count.
        send_suspend(&mut exec, &mut worker_task);
        assert_data_tree!(@executor exec, inspector, root: {
            ufs: contains {
                dark_wake_resuspend_count: 1u64,
            }
        });
    }

    #[test]
    fn test_demand_wake_records_delay_in_expected_histogram_bucket() {
        struct ParkOnRestoreHooks(Option<oneshot::Sender<()>>);

        impl PowerHooks for ParkOnRestoreHooks {
            fn init_phy(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
                async { Ok(()) }
            }

            fn drop_bus_bandwidth(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
                async { Ok(()) }
            }

            fn restore_bus_bandwidth(
                &mut self,
            ) -> impl Future<Output = Result<(), UfsError>> + Send {
                let entered_tx = self.0.take();
                async move {
                    if let Some(tx) = entered_tx {
                        let _ = tx.send(());
                    }
                    std::future::pending::<()>().await;
                    Ok(())
                }
            }
        }

        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let t0 = fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get());
        exec.set_fake_time(t0);
        let (entered_tx, mut entered_rx) = oneshot::channel();
        let (processor, inspector, mut worker_task, _tx) =
            setup_suspended_inspect_worker(&mut exec, ParkOnRestoreHooks(Some(entered_tx)));

        send_resume(&mut exec, &mut worker_task);
        exec.set_fake_time(t0 + fasync::MonotonicDuration::from_millis(125));
        let mut tx_fut = pin!(processor.begin_client_transaction());
        assert!(exec.run_until_stalled(&mut tx_fut).is_pending());
        assert!(processor.requests().needs_wake());

        // Advance past the wake request while `guard.resume()` is still paused: the 125 ms sample
        // must already be recorded in bucket 8 (`[65, 129) ms`) so bring-up time does not skew it.
        let mut wake_fut = pin!(worker_task.run_once());
        assert!(exec.run_until_stalled(&mut wake_fut).is_pending());
        assert_eq!(exec.run_until_stalled(&mut entered_rx), Poll::Ready(Ok(())));

        exec.set_fake_time(t0 + fasync::MonotonicDuration::from_millis(1_125));
        assert_data_tree!(@executor exec, inspector, root: {
            ufs: contains {
                dark_wake_resuspend_count: 0u64,
                demand_wake_delay_ms: ExponentialHistogram {
                    floor: 1u64,
                    initial_step: 1u64,
                    step_multiplier: 2u64,
                    counts: vec![1u64],
                    indexes: Some(vec![8]),
                    size: 19,
                },
            }
        });
    }

    #[fuchsia::test]
    async fn test_dark_wake_wakes_on_client_io_when_runtime_idle_unavailable() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(HostControllerEnableReg::OFFSET, 1);
            mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT);
        });
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_ACTIVE_LINK;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);

        let hardware = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
            answer_sleep_resume(&mut utp, &mut uic_regs);
        });

        let scope = fasync::Scope::new();
        let mut mgr = DeviceManager::new(HostQuirks::default());
        // Disable both runtime idle modes (`phy = None` and `runtime_sleep_disabled`) to
        // verify that demand wake after `SystemResume` still watches activity.
        mgr.disable_runtime_sleep("disabled for test");
        let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), None, ()));
        let worker = spawn_test_power_worker(&scope, Arc::clone(&power));

        assert_eq!(worker.suspend().await, Ok(()));
        assert_eq!(worker.resume().await, Ok(()));
        assert_eq!(
            power.lock().await.power(),
            DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: Admission::RequestWake,
                needs_reset: false,
            }
        );

        // Let the worker park in `wait_for_next_event` before client IO arrives.
        fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(10)))
            .await;

        let mut tx_fut = pin!(processor.begin_client_transaction().fuse());
        let mut timeout = pin!(
            fasync::Timer::new(zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(
                10
            )))
            .fuse()
        );
        let tx = select_biased! {
            res = tx_fut => res.expect("demand wake should complete client IO"),
            _ = timeout => panic!("PowerWorker stalled with runtime idle modes unavailable"),
        };
        assert_eq!(power.lock().await.power(), DevicePowerState::ACTIVE);
        drop(tx);

        worker.shutdown().await;
        {
            let mut p = power.lock().await;
            let _ = p.quiesce().await;
        }
        scope.cancel().await;
        drop(power);
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    fn test_link_idle_rechecks_once_when_ah8_settles_after_first_check() {
        fn run_ah8_recheck_case(
            link_idle_timeout: zx::MonotonicDuration,
            runtime_sleep_timeout: zx::MonotonicDuration,
            test: impl FnOnce(
                &mut fasync::TestExecutor,
                fasync::MonotonicInstant,
                &Arc<TestProcessor>,
                &mut MmioRegion<VmoMemory>,
                &Arc<Mutex<Vec<fufs_phy::PowerState>>>,
            ),
        ) {
            let mut exec = fasync::TestExecutor::new_with_fake_time();
            let t0 = fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get());
            exec.set_fake_time(t0);

            let (mmio_vmo, processor) = create_test_processor();
            processor
                .controller()
                .with_mmio(|mmio| mmio.store32(CapabilityReg::OFFSET, CAP_AUTO_HIBERNATE_SUPPORT));
            processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
            let mut uic_regs = uic_hardware(&mmio_vmo, HCS_ACTIVE_LINK);
            let (phy_proxy, phy_calls, phy_task) = fake_phy(0);

            let power = Arc::new(PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                Some(phy_proxy),
                (),
            ));
            let scope = fasync::Scope::new();
            let worker = spawn_test_power_worker_with_timeouts(
                &scope,
                Arc::clone(&power),
                link_idle_timeout,
                runtime_sleep_timeout,
            );

            let mut idle_wait = pin!(pending::<()>());
            assert!(exec.run_until_stalled(&mut idle_wait).is_pending());

            test(&mut exec, t0, &processor, &mut uic_regs, &phy_calls);

            let mut shutdown_fut = pin!(worker.shutdown());
            assert_eq!(exec.run_until_stalled(&mut shutdown_fut), Poll::Ready(()));
            let mut cancel_fut = pin!(scope.cancel());
            assert_eq!(exec.run_until_stalled(&mut cancel_fut), Poll::Ready(()));
            drop(power);
            let mut phy_task = pin!(phy_task);
            assert_eq!(exec.run_until_stalled(&mut phy_task), Poll::Ready(()));
        }

        let advance_deadline = |exec: &mut fasync::TestExecutor,
                                deadline: fasync::MonotonicInstant| {
            assert_eq!(fasync::TestExecutor::next_timer(), Some(deadline));
            exec.set_fake_time(deadline);
            assert!(exec.wake_expired_timers());
            let mut idle_wait = pin!(pending::<()>());
            assert!(exec.run_until_stalled(&mut idle_wait).is_pending());
        };

        let link_idle_timeout = zx::MonotonicDuration::from_millis(15);
        let runtime_sleep_timeout = zx::MonotonicDuration::from_seconds(1);

        // Case A: auto-hibernate is unsettled at check 1 (`HCS_ACTIVE_LINK`), then settles before
        // check 2 (`HCS_UIC_COMMAND_READY`), parking the PHY in `LinkIdle`.
        run_ah8_recheck_case(
            link_idle_timeout,
            runtime_sleep_timeout,
            |exec, t0, processor, uic_regs, phy_calls| {
                let t1 = fasync::MonotonicInstant::from_zx(t0.into_zx() + link_idle_timeout);
                let t2 = fasync::MonotonicInstant::from_zx(t0.into_zx() + link_idle_timeout * 2);

                // Check 1: HCS is still active, so stay `Active` and schedule one more check.
                advance_deadline(exec, t1);
                assert_eq!(processor.requests().power().mode, PowerState::Active);
                assert!(phy_calls.lock().is_empty());
                assert_eq!(fasync::TestExecutor::next_timer(), Some(t2));

                // Auto-hibernate settles before check 2, keeping `HCS.UCRDY` ready for UIC checks.
                uic_regs.store32(HostControllerStatusReg::OFFSET, HCS_UIC_COMMAND_READY);
                advance_deadline(exec, t2);
                assert_eq!(processor.requests().power().mode, PowerState::LinkIdle);
                assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::LinkIdle]);
            },
        );

        // Case B: auto-hibernate has not settled at either check, so the worker stops trying
        // `LinkIdle` and starts the `RuntimeSleep` timer.
        run_ah8_recheck_case(
            link_idle_timeout,
            runtime_sleep_timeout,
            |exec, t0, processor, _uic_regs, phy_calls| {
                for attempt in 1..=i64::from(LINK_IDLE_MAX_CHECKS) {
                    let deadline = fasync::MonotonicInstant::from_zx(
                        t0.into_zx() + link_idle_timeout * attempt,
                    );
                    advance_deadline(exec, deadline);
                }
                assert_eq!(processor.requests().power().mode, PowerState::Active);
                assert!(phy_calls.lock().is_empty());
                let after_checks =
                    t0.into_zx() + link_idle_timeout * i64::from(LINK_IDLE_MAX_CHECKS);
                assert_eq!(
                    fasync::TestExecutor::next_timer(),
                    Some(fasync::MonotonicInstant::from_zx(after_checks + runtime_sleep_timeout))
                );
            },
        );
    }

    #[fuchsia::test]
    fn test_link_idle_state_unavailable_is_sticky() {
        assert_eq!(
            LinkIdleState::Pending { checks: 1 }.with_availability(true),
            LinkIdleState::Pending { checks: 1 }
        );
        assert_eq!(LinkIdleState::Tried.with_availability(true), LinkIdleState::Tried);
        assert_eq!(LinkIdleState::Unavailable.with_availability(true), LinkIdleState::Unavailable);

        assert_eq!(
            LinkIdleState::Pending { checks: 1 }.with_availability(false),
            LinkIdleState::Unavailable
        );
        assert_eq!(LinkIdleState::Tried.with_availability(false), LinkIdleState::Unavailable);
        assert_eq!(LinkIdleState::Unavailable.with_availability(false), LinkIdleState::Unavailable);
    }
}
