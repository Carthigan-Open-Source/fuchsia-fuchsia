// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![deny(clippy::await_holding_lock)]
#![cfg_attr(test, recursion_limit = "256")]

//! Universal Flash Storage (UFS) host controller driver entry point and node topology.
//!
//! The same driver binary backs two components: `ufs-rust-pdev` (platform device composite with
//! `pdev`, `phy` and optional `ufs-interconnect` parents) and `ufs-rust-pci` (PCI composite with
//! a `pci` parent).
//!
//! # Module Layout
//!
//! - `controller`: `UfsController` owns the register block. No other module holds the MMIO
//!   region, so every register read and write in the driver goes through a `UfsController`
//!   method. It also runs UIC (link) commands and keeps `RegisterAccess`, which records whether
//!   the registers may be touched at all.
//! - `request_list`: the transfer slots, their DMA descriptors, and the driver's power state.
//!   Data only: it takes no lock and touches no register.
//! - `transfer_request_processor`: `TransferRequestProcessor` owns the request list behind a
//!   lock. It is the only code that reserves slots, rings the doorbell, and completes requests,
//!   and it decides whether a client request is admitted or must wait.
//! - `device_manager`: `DeviceManager` knows the device: initialization, descriptors, flags,
//!   attributes, and link configuration. It runs query, SCSI, and UIC operations through the
//!   processor and controller, and never holds MMIO registers.
//! - `power`, `power_worker`: `PowerControl` in `power` owns the `DeviceManager` and runs every
//!   power transition. `PowerWorker` in `power_worker` is the background task that asks for
//!   them.
//! - `block_device`, `bootslot`, `inline_crypto`, `server`, `rpmb`: where clients come in (block
//!   IO and inline encryption keys per logical unit, `fuchsia.hardware.bootslot`,
//!   `fuchsia.hardware.ufs`, and RPMB). They submit through the processor.
//!
//! # Threads and Tasks
//!
//! - Block server session and mapper threads submit IO synchronously. They block while no slot
//!   is free or while client IO is paused.
//! - One interrupt thread (`ufs-irq-0`) waits on the controller interrupt. It calls
//!   `TransferRequestProcessor::service_interrupt`, which reads and clears the interrupt status
//!   and completes finished requests on that thread.
//! - On the driver's async executor: the IO timeout task, the power worker, the FIDL servers,
//!   and the stream that serves the PHY driver's DME requests. When idle, the power worker tries
//!   `LinkIdle` up to twice at `LINK_IDLE_TIMEOUT` (4 ms, or twice `auto_hibernate_timer_us` if
//!   longer), then waits `RUNTIME_SLEEP_TIMEOUT` (1 s) for `RuntimeSleep`.
//!
//! # Register Access Rules
//!
//! The registers cannot be reached while the PHY has gated the controller's clocks
//! (`LinkIdle` or `HibernateSleep`) or while the host controller is powered down. Each kind of
//! caller is kept off them in its own way:
//!
//! - `RegisterAccess` (`Reachable`, `Blocked`, `Off`, `OffUnconfirmed`) lives under the
//!   controller lock. The register accessors assert `Reachable` in debug builds. The operations
//!   that block or restore access for a power transition live on `PowerGuard`.
//! - Client requests: a transition pauses client IO and drains in-flight transfers before it
//!   touches the hardware (`IoGuard`). A request that arrives meanwhile waits. It is never
//!   failed because of a power transition: a failed write makes the filesystem read-only.
//! - The interrupt thread: a transition pauses the `InterruptGate` before the registers go away.
//!   The thread parks in `InterruptGate::enter` and services the interrupt after resume, so no
//!   interrupt is dropped and no handler runs without clocks.
//! - UIC commands and the PHY's DME requests fail with an error while access is not
//!   `Reachable`. The timeout task has nothing to do then, because active requests drained
//!   first and a quarantined admin slot prevents suspend.
//!
//! DMA follows the same state. A request's pages are unpinned when the controller reports the
//! request complete. Requests the controller still owns when it is stopped stay pinned until
//! `HCE` reads 0. If that cannot be confirmed (`OffUnconfirmed`), their pages are quarantined
//! and never unpinned.
//!
//! # Guards and Proofs
//!
//! - `PowerControl::lock()` returns a `PowerGuard`: the right to run a power transition or to
//!   rely on the power state. One holder at a time. Operations that block, restore, or power off
//!   register access, plus power-state updates, live on `PowerGuard`.
//! - `PowerGuard::pause_client_io()` returns an `IoGuard`: client IO admission is held at
//!   `Wait` or `RequestWake` while it lives, and dropping it sets admission to what the recorded
//!   state calls for. Operations that require client IO to be paused live on it.
//! - `TransferRequestProcessor::requests()` returns `Requests`, a locked view of the request
//!   list. One decision reads one view.
//! - `CountGuard` counts a waiter or a client transaction for as long as it lives.
//!   `ClientTransactionGuard` holds one across a multi-command client sequence, so a transition
//!   does not start between its commands. Client queries and SCSI commands are sent through it,
//!   so a client path cannot skip admission.
//! - `ReservedSlot` owns a reserved transfer slot until it is scheduled. `AdminSlotGuard` adds
//!   the lock that allows one administrative command at a time.
//! - `UicBusyGuard` owns the UIC command registers for one command. `AutoHibernateHoldGuard`
//!   keeps hardware auto-hibernate off across a multi-command link sequence.
//! - `InterruptGate::enter()` returns an `InterruptGuard` for one interrupt pass. `pause()`
//!   waits until no pass is in progress.
//!
//! # Lock Order
//!
//! Take locks in this order, and never take an earlier lock while holding a later one.
//!
//! 1. `PowerControl` or the shared `UfsServer` / `UfsBootSlotServer` `write_lock` (async, never
//!    held together): power state transitions, or one client flag/attribute write and its cache
//!    update.
//! 2. `admin_lock` (async): one command at a time on the admin slot.
//! 3. `request_list` (sync): transfer slots, their DMA descriptors, and the device power state.
//! 4. `controller.state` (sync): host controller registers.
//!
//! Never call `InterruptGate::pause()` while holding lock 3 or 4: it waits for the interrupt
//! thread, which takes both. The RPMB `staging_vmo` lock (async) comes before `request_list`
//! and is never held with 1 or 2. Sync locks are also taken on the IO and interrupt threads,
//! so never hold one across `.await`.
//!
//! Spec references in this driver are to UFS 4.0 (JESD220F) and UFSHCI 4.0 (JESD223E).

// JEDEC UFS, UFSHCI, and SCSI protocol definitions.
pub mod constants;
pub mod descriptors;
pub mod query;
pub mod registers;
pub mod scsi;
pub mod uic;
pub mod upiu;

mod block_device;
mod bootslot;
mod controller;
mod device_manager;
mod dma_buffer;
mod inline_crypto;
mod inspect;
mod power;
mod power_stats;
mod power_worker;
mod quirks;
mod request_list;
mod rpmb;
mod server;
mod transfer;
mod transfer_request_processor;

use crate::block_device::{BlockServerCompleter, LunBlockServer, UfsBlockDevice};
use crate::bootslot::{UfsBootSlotServer, enabled_boot_lun_mask};
use crate::constants::{
    AUTO_HIBERNATE_MAX_TIMER_SCALE, AUTO_HIBERNATE_MAX_TIMER_VALUE, AUTO_HIBERNATE_TIMER_US,
    BOOT_ENABLE, BOOT_ENABLE_PERMANENT, COMMAND_TIMEOUT, INTERCONNECT_AVG_BANDWIDTH_BPS,
    INTERCONNECT_INSTANCE, INTERCONNECT_PEAK_BANDWIDTH_BPS, INTERCONNECT_TAG_UFS,
    IRQ_SCHEDULER_ROLE, LINK_IDLE_AHIT_MULTIPLIER, LINK_IDLE_TIMEOUT, LU_ENABLED, MIN_MMIO_SIZE,
    PCI_INSTANCE, PDEV_INSTANCE, PHY_INSTANCE, POWER_LEVEL_ON, RPMB_LUN, RUNTIME_SLEEP_TIMEOUT,
    WORKER_SCHEDULER_ROLE,
};
use crate::controller::{RegisterAccess, UfsController};
use crate::device_manager::{DeviceManager, DiscoveredUnit};
use crate::inline_crypto::UfsInlineCryptoServer;
use crate::power::{PowerControl, PowerGuard, PowerHooks, PowerStep};
use crate::power_stats::UfsPowerStatsServer;
use crate::power_worker::{PowerWorker, PowerWorkerParams};
use crate::query::Attribute;
use crate::quirks::HostQuirks;
use crate::rpmb::UfsRpmbServer;
use crate::server::UfsServer;
use crate::transfer_request_processor::TransferRequestProcessor;
use fdf_component::{
    DevfsAddArgs, Driver, DriverContext, DriverError, Incoming, Node, NodeBuilder, NodeClientEnd,
    NodeControllerClientEnd, ServiceOffer, driver_register,
};
use fdf_power::{Suspendable, SuspendableDriver};
use fidl::endpoints::{
    Proxy, RequestStream, ServerEnd, ServiceMarker, create_endpoints, create_proxy,
};
use fidl_fuchsia_device_fs as fdevfs;
use fidl_fuchsia_hardware_block_volume as fvolume;
use fidl_fuchsia_hardware_bootslot as fbootslot;
use fidl_fuchsia_hardware_inlineencryption as finlineencryption;
use fidl_fuchsia_hardware_interconnect as finterconnect;
use fidl_fuchsia_hardware_pci as fpci;
use fidl_fuchsia_hardware_platform_device as fpdev;
use fidl_fuchsia_hardware_power_stats as fpowerstats;
use fidl_fuchsia_hardware_rpmb as frpmb;
use fidl_fuchsia_hardware_ufs as fufs;
use fidl_fuchsia_hardware_ufs_phy::{self as fufs_phy, UfshciRequest};
use fidl_fuchsia_io as fio;
use fidl_fuchsia_power_system as fpower_system;
use fidl_fuchsia_scheduler as fscheduler;
use fidl_fuchsia_storage_block::BlockRequestStream;
use fuchsia_async as fasync;
use fuchsia_component::SVC_DIR;
use fuchsia_component::directory::Directory as _;
use fuchsia_component::server::{ServiceFs, ServiceObj};
use fuchsia_inspect::{Inspector, Node as InspectNode};
use futures::future::join_all;
use futures::{StreamExt, TryStreamExt};
use log::{debug, error, info, warn};
use mmio::Mmio;
use mmio::region::MmioRegion;
use mmio::vmo::{VmoMapping, VmoMemory};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{Builder, JoinHandle};

/// Metadata identifier for the per-node DML `driver_config` declared in `meta/ufs-rust-pdev.dml`.
const PDEV_CONFIG_METADATA_ID: &str = "fuchsia.hardware.ufs.Config";

/// Register access type of the production driver: the mapped MMIO VMO of the host controller.
pub type DriverMmio = MmioRegion<VmoMemory>;

/// Block server of one LUN; sessions run on worker threads (`block_server::callback_interface`).
type DriverBlockServer = LunBlockServer<DriverMmio>;

/// Outgoing FIDL services exposed to child nodes and clients (`Volume` is indexed by LUN).
pub enum OutgoingService {
    /// Administrative `fuchsia.hardware.ufs.Service` protocol.
    Ufs(fufs::ServiceRequest),
    /// Hardware boot-slot selection (`fuchsia.hardware.bootslot.Service`) protocol.
    BootSlot(fbootslot::ServiceRequest),
    /// Software Hibern8 residency (`fuchsia.hardware.power.stats.Service`) protocol.
    PowerStats(fpowerstats::ServiceRequest),
    /// Per-LUN `fuchsia.hardware.block.volume.Service` protocol indexed by LUN.
    Volume(u8, fvolume::ServiceRequest),
    /// Replay Protected Memory Block (`fuchsia.hardware.rpmb.Service`) protocol.
    Rpmb(frpmb::ServiceRequest),
}

/// DFv2 child nodes of a UFS Logical Unit, kept alive while the driver runs.
struct LogicalUnit {
    /// Intermediate `scsi-block-device-0-<lun>` node offering the block volume service.
    _scsi_node: Node,
    _scsi_controller: NodeControllerClientEnd,
    /// Leaf `block` node exported to devfs.
    _block_node: NodeClientEnd,
    _block_controller: NodeControllerClientEnd,
}

/// Client ends of the `ufs.rpmb` child node, kept alive while the driver runs.
struct RpmbNode {
    _node: NodeClientEnd,
    _controller: NodeControllerClientEnd,
}

/// Per-LUN state created during bring-up before FIDL service registration.
struct RegisteredLun {
    lun: u8,
    logical_unit: LogicalUnit,
    block_server: Arc<DriverBlockServer>,
    connector_server: ServerEnd<fdevfs::ConnectorMarker>,
}

/// Everything [`UfsDriver::bring_up_device`] creates once the device is initialized.
struct BoundDevice {
    inspector: Inspector,
    parent_node: Node,
    logical_units: Vec<LogicalUnit>,
    rpmb_node: Option<RpmbNode>,
    block_servers: Arc<HashMap<u8, Arc<DriverBlockServer>>>,
}

/// Parent bus of the host controller and the state to release on stop.
#[derive(Debug, Clone)]
pub enum Bus {
    /// Platform device; holds the interconnect path if a bandwidth vote was cast.
    Pdev { interconnect_path: Option<finterconnect::PathProxy> },
    /// PCI function.
    Pci { device: fpci::DeviceProxy },
}

/// Core UFS driver holding the device state and all owned resources.
///
/// [`Driver::stop`] tears down active work before `Self` is dropped. Field order governs drop
/// order: `power_worker` drops before `scope` so worker tasks finish first, and both drop before
/// the child nodes and `processor` that own the DMA buffers. The IRQ thread is joined only by
/// [`InterruptWorkers::stop`].
pub struct UfsDriver {
    /// Whether the framework created a power element (`start_args.power_element_args`). Tracked
    /// separately from `power_worker` because an unserved runner pins the element at level 1 and
    /// blocks system suspend even when storage power management is disabled.
    framework_suspend_enabled: bool,
    /// Whether system suspend and resume transitions are enabled (`config.suspend_enabled &&
    /// runtime_pm_enabled`). Tracked separately from `power_worker` because runtime idle power
    /// management runs whenever `storage_power_management_enabled` is true (outside QEMU), even
    /// when `suspend_enabled` is false and no CPU power dependency is registered.
    system_suspend_enabled: bool,
    power_worker: Option<PowerWorker>,
    /// Dedicated OS thread(s) servicing hardware interrupts. Stopped after `quiesce()` in `stop()`.
    interrupt_workers: InterruptWorkers,
    /// Hosts the I/O stall watchdog, devfs connector, PHY `Ufshci`, and FIDL server tasks.
    scope: fasync::Scope,
    _inspector: Inspector,
    _parent_node: Node,
    _logical_units: Vec<LogicalUnit>,
    _rpmb_node: Option<RpmbNode>,
    /// Quiesced in `stop()`.
    processor: Arc<TransferRequestProcessor<DriverMmio>>,
    /// Per-LUN block servers; their sessions are terminated in `stop()`.
    block_servers: Arc<HashMap<u8, Arc<DriverBlockServer>>>,
    /// Device, PHY, bus, and power state.
    power: Arc<PowerControl<DriverMmio, PlatformPower<DriverMmio>>>,
}

/// Per-controller settings from `fuchsia.hardware.ufs.Config` DML `driver_config`, falling back
/// to defaults when a property or the metadata is absent (including on PCI nodes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ControllerConfig {
    enable_auto_hibernate: bool,
    auto_hibernate_timer_us: u32,
    command_timeout_sec: u32,
}

impl Default for ControllerConfig {
    fn default() -> Self {
        Self {
            enable_auto_hibernate: true,
            auto_hibernate_timer_us: AUTO_HIBERNATE_TIMER_US,
            command_timeout_sec: COMMAND_TIMEOUT.into_seconds() as u32,
        }
    }
}

impl ControllerConfig {
    fn from_pdev_config(config: &ufs_rust_pdev_metadata::Config) -> Self {
        let defaults = Self::default();
        Self {
            enable_auto_hibernate: config
                .enable_auto_hibernate
                .unwrap_or(defaults.enable_auto_hibernate),
            auto_hibernate_timer_us: config
                .auto_hibernate_timer_us
                .unwrap_or(defaults.auto_hibernate_timer_us),
            command_timeout_sec: config.command_timeout_sec.unwrap_or(defaults.command_timeout_sec),
        }
    }

    /// Returns the Auto-Hibernate idle timer to program, or `0` when Auto-Hibernate is disabled.
    ///
    /// Clamps to the largest timer that `AHIT` can encode (`1023 * 10^5` us), so `LinkIdle`
    /// sizing matches the programmed register. Inspect keeps the raw configured value.
    fn effective_auto_hibernate_timer_us(&self) -> u32 {
        const MAX_TIMER_US: u32 =
            AUTO_HIBERNATE_MAX_TIMER_VALUE * 10u32.pow(AUTO_HIBERNATE_MAX_TIMER_SCALE);
        if self.enable_auto_hibernate { self.auto_hibernate_timer_us.min(MAX_TIMER_US) } else { 0 }
    }

    fn record_inspect(&self, node: &InspectNode) {
        node.record_bool("enable_auto_hibernate", self.enable_auto_hibernate);
        node.record_uint("auto_hibernate_timer_us", u64::from(self.auto_hibernate_timer_us));
        node.record_uint("command_timeout_sec", u64::from(self.command_timeout_sec));
    }
}

/// Hardware resources acquired from either a Platform Device (SoC) or PCI parent node.
struct HardwareResources {
    mmio: DriverMmio,
    interrupt: zx::Interrupt,
    bti: zx::Bti,
    phy_proxy: Option<fufs_phy::UfsPhyProxy>,
    inline_crypto: Option<finlineencryption::ControllerProxy>,
    bus: Bus,
    quirks: HostQuirks,
    io_coherent_dma: bool,
    controller_config: ControllerConfig,
}

/// Forwards every `Connect` request on a devfs connector `stream` to `connect_cb`.
async fn run_connector(
    mut stream: fdevfs::ConnectorRequestStream,
    mut connect_cb: impl FnMut(zx::Channel) + Send + 'static,
) {
    while let Ok(Some(request)) = stream.try_next().await {
        match request {
            fdevfs::ConnectorRequest::Connect { server, .. } => {
                connect_cb(server);
            }
        }
    }
}

/// Maps a UIC command error to the raw `zx.Status` returned on the PHY's `Ufshci` protocol.
///
/// Reports `BAD_STATE` when controller registers are unreachable (`IoError`, per
/// `fuchsia.hardware.ufs.phy/PowerState`), and `IO` rather than `INTERNAL` on a failed UIC command
/// (`UicError`).
fn ufs_error_to_raw_status(err: UfsError) -> i32 {
    match err {
        UfsError::Timeout => zx::Status::TIMED_OUT.into_raw(),
        UfsError::UicError { .. } | UfsError::PowerModeError { .. } => zx::Status::IO.into_raw(),
        UfsError::IoError => zx::Status::BAD_STATE.into_raw(),
        UfsError::NotSupported => zx::Status::NOT_SUPPORTED.into_raw(),
        UfsError::InvalidSlot(_)
        | UfsError::CheckCondition
        | UfsError::Busy
        | UfsError::InvalidParameter
        | UfsError::PhyError(_) => zx::Status::INTERNAL.into_raw(),
    }
}

/// Maps a `UfsPhy` FIDL result into [`UfsError::PhyError`].
///
/// Channel closure (with or without an epitaph) maps to `PEER_CLOSED` so closed-channel detection
/// does not depend on epitaph values. `UnsupportedMethod` maps to `NOT_SUPPORTED`, and other FIDL
/// transport errors map to `IO`.
pub fn map_phy_result<T>(result: Result<Result<T, i32>, fidl::Error>) -> Result<T, UfsError> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(raw)) => Err(UfsError::PhyError(zx::Status::err_from_raw(raw))),
        Err(e) if e.is_closed() => {
            warn!(err:% = e; "UFS PHY channel closed");
            Err(UfsError::PhyError(zx::Status::PEER_CLOSED))
        }
        Err(fidl::Error::UnsupportedMethod { .. }) => {
            Err(UfsError::PhyError(zx::Status::NOT_SUPPORTED))
        }
        Err(e) => {
            warn!(err:% = e; "UFS PHY FIDL transport error");
            Err(UfsError::PhyError(zx::Status::IO))
        }
    }
}

/// Logs a failed FIDL call returning `error zx.Status` and converts its error.
fn check_fidl<T>(
    call: &str,
    result: Result<Result<T, i32>, fidl::Error>,
) -> Result<T, DriverError> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(raw)) => {
            let status = zx::Status::err_from_raw(raw);
            error!(call, status:%; "FIDL call returned error");
            Err(status.into())
        }
        Err(e) => {
            error!(call, err:? = e; "FIDL call failed");
            Err(e.into())
        }
    }
}

/// Maps `size` bytes of the register VMO starting at `offset`.
fn map_mmio(vmo: zx::Vmo, offset: u64, size: u64) -> Result<DriverMmio, DriverError> {
    if size < MIN_MMIO_SIZE {
        error!(size, min_size = MIN_MMIO_SIZE; "MMIO region is smaller than minimum");
        return Err(zx::Status::OUT_OF_RANGE.into());
    }
    let offset = usize::try_from(offset).map_err(|_| zx::Status::OUT_OF_RANGE)?;
    let size = usize::try_from(size).map_err(|_| zx::Status::OUT_OF_RANGE)?;
    VmoMapping::map(offset, size, vmo).map_err(|status| {
        error!(status:%; "Failed to map MMIO");
        status.into()
    })
}

fn bandwidth_request(avg_bps: u64, peak_bps: u64) -> finterconnect::BandwidthRequest {
    finterconnect::BandwidthRequest {
        average_bandwidth_bps: Some(avg_bps),
        peak_bandwidth_bps: Some(peak_bps),
        tag: Some(INTERCONNECT_TAG_UFS),
        ..Default::default()
    }
}

/// Requests [`WORKER_SCHEDULER_ROLE`] via `fuchsia.scheduler.RoleManager` for the calling thread.
///
/// Applied to the driver executor and worker threads. Failures are logged and ignored.
async fn apply_worker_scheduler_role(context: &DriverContext) {
    let role_manager: fscheduler::RoleManagerProxy = match context.incoming.connect_protocol() {
        Ok(proxy) => proxy,
        Err(status) => {
            warn!(status:%; "No RoleManager, executor thread keeps default role");
            return;
        }
    };
    let thread = match fuchsia_runtime::with_thread_self(|thread| {
        thread.duplicate_handle(zx::Rights::SAME_RIGHTS)
    }) {
        Ok(thread) => thread,
        Err(status) => {
            warn!(status:%; "Failed to duplicate executor thread handle");
            return;
        }
    };
    let request = fscheduler::RoleManagerSetRoleRequest {
        target: Some(fscheduler::RoleTarget::Thread(thread)),
        role: Some(fscheduler::RoleName { role: WORKER_SCHEDULER_ROLE.to_string() }),
        ..Default::default()
    };
    match role_manager.set_role(request).await {
        Ok(Ok(_)) => info!(role = WORKER_SCHEDULER_ROLE; "Executor thread scheduler role set"),
        Ok(Err(raw)) => {
            warn!(
                status:% = zx::Status::err_from_raw(raw);
                "Failed to set executor thread scheduler role"
            );
        }
        Err(e) => warn!(err:? = e; "Failed to set executor thread scheduler role"),
    }
}

/// Serves DME get/set requests from the PHY driver.
///
/// The PHY configures itself through the host controller, so it calls back into this driver
/// while its own `Init` or `PrePowerModeChange` call is still in progress. On resume, the caller
/// already holds [`PowerGuard`], so requests go straight to `controller`; taking the lock here
/// would deadlock.
async fn handle_ufshci_stream<M: Mmio + Send + Sync + 'static>(
    mut stream: fufs_phy::UfshciRequestStream,
    controller: Arc<UfsController<M>>,
) -> Result<(), fidl::Error> {
    while let Some(request) = stream.try_next().await? {
        match request {
            UfshciRequest::DmeSet { mib_attribute, gen_selector_index, value, responder } => {
                let res = controller.dme_set(mib_attribute, gen_selector_index, value).await;
                responder.send(res.map_err(ufs_error_to_raw_status))?;
            }
            UfshciRequest::DmeGet { mib_attribute, gen_selector_index, responder } => {
                let res = controller.dme_get(mib_attribute, gen_selector_index).await;
                responder.send(res.map_err(ufs_error_to_raw_status))?;
            }
            UfshciRequest::_UnknownMethod { ordinal, .. } => {
                warn!(ordinal; "Unknown Ufshci ordinal");
            }
        }
    }
    Ok(())
}

impl UfsDriver {
    /// Acquires MMIO, BTI, IRQ, PHY and interconnect resources from the `pdev` parent.
    ///
    /// Returns `Ok(None)` if there is no platform device (the first call fails at the transport
    /// level), so the caller can try PCI. Any later failure is an error.
    async fn try_acquire_pdev_resources(
        context: &DriverContext,
    ) -> Result<Option<HardwareResources>, DriverError> {
        let pdev = match context
            .incoming
            .service::<fpdev::ServiceProxy>()
            .instance(PDEV_INSTANCE)
            .connect()
            .and_then(|service| service.connect_to_device().map_err(|_| zx::Status::NOT_FOUND))
        {
            Ok(pdev) => pdev,
            Err(status) => {
                info!(status:%; "No platform device, trying PCI");
                return Ok(None);
            }
        };
        let mmio = match pdev.get_mmio_by_id(0).await {
            Err(e) => {
                info!(err:? = e; "Platform device GetMmioById failed, trying PCI");
                return Ok(None);
            }
            result => check_fidl("GetMmioById", result)?,
        };
        info!("UfsDriver binding to Platform Device...");
        let (Some(vmo), Some(offset), Some(size)) = (mmio.vmo, mmio.offset, mmio.size) else {
            error!("Platform Device MMIO 0 lacks a VMO, offset or size");
            return Err(zx::Status::INTERNAL.into());
        };
        let mmio = map_mmio(vmo, offset, size)?;
        let bti = check_fidl("GetBtiById", pdev.get_bti_by_id(0).await)?;
        let interrupt = check_fidl("GetInterruptById", pdev.get_interrupt_by_id(0, 0).await)?;
        let pdev_config = Self::read_pdev_config(&pdev).await?;
        let io_coherent_dma = pdev_config.io_coherent_dma.unwrap_or(false);
        let bump_host_tactivate = pdev_config.bump_host_tactivate.unwrap_or(false);
        let post_link_startup_delay_us = pdev_config.post_link_startup_delay_us.unwrap_or(0);

        let phy_service = context
            .incoming
            .service::<fufs_phy::ServiceProxy>()
            .instance(PHY_INSTANCE)
            .connect()
            .ok();
        let phy_proxy = phy_service.as_ref().and_then(|service| service.connect_to_phy().ok());
        if phy_proxy.is_none() {
            warn!("Could not connect to the UFS PHY service");
        }
        let inline_crypto =
            Self::connect_phy_inline_crypto(&context.incoming, phy_service.as_ref()).await;

        // Last, so that no earlier failure leaks the vote.
        let interconnect_path = Self::vote_interconnect_bandwidth(context).await?;
        Ok(Some(HardwareResources {
            mmio,
            interrupt,
            bti,
            phy_proxy,
            inline_crypto,
            bus: Bus::Pdev { interconnect_path },
            quirks: HostQuirks::for_pdev()
                .with_bump_host_tactivate(bump_host_tactivate)
                .with_post_link_startup_delay_us(post_link_startup_delay_us),
            io_coherent_dma,
            controller_config: ControllerConfig::from_pdev_config(&pdev_config),
        }))
    }

    /// Reads optional per-node `fuchsia.hardware.ufs.Config` DML `driver_config` metadata from
    /// the platform device. Absent metadata (`NOT_FOUND`) returns defaults; any other transport,
    /// platform-device, or strict schema parse error fails driver start.
    async fn read_pdev_config(
        pdev: &fpdev::DeviceProxy,
    ) -> Result<ufs_rust_pdev_metadata::Config, DriverError> {
        let bytes = match pdev.get_metadata(PDEV_CONFIG_METADATA_ID).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(raw)) if zx::Status::err_from_raw(raw) == zx::Status::NOT_FOUND => {
                return Ok(ufs_rust_pdev_metadata::Config::default());
            }
            result => check_fidl("GetMetadata", result)?,
        };
        ufs_rust_pdev_metadata::Config::parse_bytes_strict(&bytes).map_err(|err| {
            error!(
                id = PDEV_CONFIG_METADATA_ID,
                err:%;
                "Failed to parse UFS driver_config metadata"
            );
            zx::Status::INVALID_ARGS.into()
        })
    }

    /// Votes for the operational interconnect bandwidth. The `ufs-interconnect` parent is
    /// optional: a transport error means it is absent and returns `Ok(None)`.
    async fn vote_interconnect_bandwidth(
        context: &DriverContext,
    ) -> Result<Option<finterconnect::PathProxy>, DriverError> {
        let Ok(path) = context
            .incoming
            .service::<finterconnect::PathServiceProxy>()
            .instance(INTERCONNECT_INSTANCE)
            .connect()
            .and_then(|service| service.connect_to_path().map_err(|_| zx::Status::NOT_FOUND))
        else {
            info!("No interconnect path, skipping the bandwidth vote");
            return Ok(None);
        };
        let req =
            bandwidth_request(INTERCONNECT_AVG_BANDWIDTH_BPS, INTERCONNECT_PEAK_BANDWIDTH_BPS);
        match path.set_bandwidth(&req).await {
            Err(e) => {
                info!(err:? = e; "Interconnect SetBandwidth failed, continuing without a vote");
                Ok(None)
            }
            result => {
                check_fidl("SetBandwidth", result)?;
                Ok(Some(path))
            }
        }
    }

    /// Acquires BAR 0, the IRQ (MSI-X, MSI or legacy) and the BTI from the `pci` parent, detects
    /// quirks and enables bus mastering.
    async fn acquire_pci_resources(
        context: &DriverContext,
    ) -> Result<HardwareResources, DriverError> {
        info!("UfsDriver binding to PCI...");
        let pci_service = context
            .incoming
            .service::<fpci::ServiceProxy>()
            .instance(PCI_INSTANCE)
            .connect()
            .map_err(|status| {
                error!(status:%; "Failed to connect to PCI device service");
                DriverError::from(status)
            })?;
        let pci = pci_service.connect_to_device().map_err(|e| {
            error!(err:? = e; "Failed to connect to PCI device");
            DriverError::from(zx::Status::NOT_FOUND)
        })?;

        let info = pci.get_device_info().await.map_err(|e| {
            error!(err:? = e; "Failed to get PCI device info");
            DriverError::from(e)
        })?;
        let quirks = HostQuirks::from_pci_ids(info.vendor_id, info.device_id);
        info!(
            vendor_id = info.vendor_id,
            device_id = info.device_id,
            quirks:?;
            "PCI device info"
        );

        let bar = check_fidl("GetBar", pci.get_bar(0).await)?;
        let fpci::BarResult::Vmo(vmo) = bar.result else {
            error!("PCI BAR 0 is not an MMIO BAR");
            return Err(zx::Status::WRONG_TYPE.into());
        };
        let mmio = map_mmio(vmo, 0, bar.size)?;

        let modes = pci.get_interrupt_modes().await.map_err(|e| {
            error!(err:? = e; "Failed to get PCI interrupt modes");
            DriverError::from(e)
        })?;
        let irq_mode = if modes.msix_count > 0 {
            fpci::InterruptMode::MsiX
        } else if modes.msi_count > 0 {
            fpci::InterruptMode::Msi
        } else if modes.has_legacy {
            fpci::InterruptMode::Legacy
        } else {
            error!("No interrupt modes are supported");
            return Err(zx::Status::NOT_SUPPORTED.into());
        };
        check_fidl("SetInterruptMode", pci.set_interrupt_mode(irq_mode, 1).await)?;
        let interrupt = check_fidl("MapInterrupt", pci.map_interrupt(0).await)?;
        let bti = check_fidl("GetBti", pci.get_bti(0).await)?;

        // Last, so that no earlier failure leaves bus mastering on.
        check_fidl("SetBusMastering", pci.set_bus_mastering(true).await)?;
        Ok(HardwareResources {
            mmio,
            interrupt,
            bti,
            phy_proxy: None,
            inline_crypto: None,
            bus: Bus::Pci { device: pci },
            quirks,
            io_coherent_dma: false,
            controller_config: ControllerConfig::default(),
        })
    }

    /// Acquires hardware resources from the platform device, or from PCI if there is none.
    async fn acquire_hardware_resources(
        context: &DriverContext,
    ) -> Result<HardwareResources, DriverError> {
        match Self::try_acquire_pdev_resources(context).await? {
            Some(resources) => Ok(resources),
            None => Self::acquire_pci_resources(context).await,
        }
    }

    /// Ties the driver's power element to the CPU execution state in Power Broker.
    ///
    /// Keeps storage at [`POWER_LEVEL_ON`] while the CPU is active so system suspend runs only
    /// after the CPU enters suspend.
    async fn configure_power_dependency(context: &DriverContext) -> Result<(), zx::Status> {
        let token = context
            .power_element_token()
            .ok_or(zx::Status::NOT_FOUND)?
            .duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        let cpu_mgr: fpower_system::CpuElementManagerProxy = context.incoming.connect_protocol()?;
        let req = fpower_system::CpuElementManagerAddExecutionStateDependencyRequest {
            dependency_token: Some(token),
            power_level: Some(POWER_LEVEL_ON),
            ..Default::default()
        };
        match cpu_mgr.add_execution_state_dependency(req).await {
            Ok(Ok(())) => {
                debug!("Registered CPU execution-state power dependency");
                Ok(())
            }
            Ok(Err(err)) => {
                error!(err:?; "CPU power manager rejected execution-state dependency");
                Err(zx::Status::INTERNAL)
            }
            Err(err) => {
                error!(err:%; "Failed to register CPU execution-state dependency");
                Err(zx::Status::INTERNAL)
            }
        }
    }

    /// Registers DFv2 `scsi-block-device-0-<lun>` and `block` child nodes for all enabled
    /// direct-access block LUNs with a supported logical block size. Non-direct-access logical
    /// units (such as host-managed zoned block devices) are skipped.
    async fn register_logical_units<'a>(
        device_manager: &DeviceManager,
        units: &[DiscoveredUnit],
        processor: &Arc<TransferRequestProcessor<DriverMmio>>,
        parent_node: &Node,
        service_fs: &mut ServiceFs<ServiceObj<'a, OutgoingService>>,
    ) -> Result<Vec<RegisteredLun>, DriverError> {
        let mut registered = Vec::new();

        for &DiscoveredUnit { lun, descriptor: ref unit } in units {
            if unit.lu_enable != LU_ENABLED {
                continue;
            }
            match processor.send_admin_inquiry(lun).await {
                Ok(inquiry) if !inquiry.is_direct_access() => {
                    info!(
                        lun,
                        peripheral_device_type = inquiry.peripheral_device_type;
                        "Skipping unsupported non-direct-access logical unit"
                    );
                    continue;
                }
                Ok(_) => {}
                Err(UfsError::Timeout) => {
                    // A timeout quarantines the admin slot, blocking future queries and suspend.
                    error!(lun; "INQUIRY timed out during bring-up");
                    return Err(DriverError::from(zx::Status::TIMED_OUT));
                }
                Err(e) => {
                    error!(lun, err:% = e; "INQUIRY failed, skipping LUN");
                    continue;
                }
            }
            let Some(block_size) = device_manager.logical_block_size(unit) else {
                error!(
                    lun,
                    logical_block_size = unit.logical_block_size;
                    "Unsupported bLogicalBlockSize, skipping LUN"
                );
                continue;
            };
            info!(
                lun,
                block_size,
                block_count = unit.logical_block_count.get();
                "Discovered LUN"
            );

            match processor.send_admin_test_unit_ready(lun).await {
                Ok(()) => {}
                Err(UfsError::Timeout) => {
                    // A timeout quarantines the admin slot, blocking future queries and suspend.
                    error!(lun; "TEST UNIT READY timed out during bring-up");
                    return Err(DriverError::from(zx::Status::TIMED_OUT));
                }
                Err(e) => {
                    warn!(lun, err:% = e; "TEST UNIT READY failed");
                }
            }

            let device_flags = UfsBlockDevice::<DriverMmio>::device_flags(unit);
            let block_server =
                UfsBlockDevice::new(lun, block_size, unit, device_flags, Arc::clone(processor))
                    .into_server();

            let device_name = format!("scsi-block-device-0-{lun}");
            let offer = ServiceOffer::<fvolume::ServiceMarker>::new()
                .add_default_named(service_fs, device_name.clone(), move |req| {
                    OutgoingService::Volume(lun, req)
                })
                .build_zircon_offer();

            let scsi_args = NodeBuilder::new(device_name).add_offer(offer).build();
            let (scsi_node, scsi_controller) =
                parent_node.add_owned_child(scsi_args).await.map_err(|status| {
                    error!(lun, status:%; "Failed to add scsi node");
                    DriverError::from(status)
                })?;

            let (connector, connector_server) = create_endpoints::<fdevfs::ConnectorMarker>();

            let block_args = NodeBuilder::new("block")
                .devfs_args(DevfsAddArgs {
                    connector: Some(fidl_next::ClientEnd::from_untyped(connector.into_channel())),
                    ..Default::default()
                })
                .build();

            let scsi_node = Node::from(scsi_node);
            let (block_node, block_controller) =
                scsi_node.add_owned_child(block_args).await.map_err(|status| {
                    error!(lun, status:%; "Failed to add block node");
                    DriverError::from(status)
                })?;

            let logical_unit = LogicalUnit {
                _scsi_node: scsi_node,
                _scsi_controller: scsi_controller,
                _block_node: block_node,
                _block_controller: block_controller,
            };
            registered.push(RegisteredLun { lun, logical_unit, block_server, connector_server });
        }

        if registered.is_empty() {
            error!("No usable logical units found");
            return Err(zx::Status::BAD_STATE.into());
        }
        // Completions of block requests are routed to their LUN's server from the interrupt path.
        processor.set_io_completer(Arc::new(BlockServerCompleter::new(
            registered.iter().map(|item| (item.lun, &item.block_server)),
        )));

        Ok(registered)
    }

    /// Probes the RPMB Well-Known LUN ([`crate::constants::RPMB_LUN`]) and, if it is ready,
    /// creates its server and the `ufs.rpmb` child node offering `fuchsia.hardware.rpmb.Service`.
    ///
    /// If `add_owned_child` fails, a warning is logged and `(Some(rpmb_server), None)` is still
    /// returned so `OutgoingService::Rpmb` remains served on the driver's outgoing directory.
    ///
    /// # Errors
    ///
    /// Returns [`DriverError`] if probing the RPMB LU or reading its device info times out and
    /// leaves the admin slot quarantined, which would block later queries and power transitions.
    async fn init_rpmb<H: PowerHooks>(
        parent_node: &Node,
        service_fs: &mut ServiceFs<ServiceObj<'static, OutgoingService>>,
        power: &PowerGuard<'_, DriverMmio, H>,
        processor: &Arc<TransferRequestProcessor<DriverMmio>>,
    ) -> Result<(Option<Arc<UfsRpmbServer>>, Option<RpmbNode>), DriverError> {
        if !UfsRpmbServer::probe_rpmb_lun(processor)
            .await
            .map_err(|err| DriverError::from(zx::Status::from(err)))?
        {
            return Ok((None, None));
        }
        let rpmb_server = match UfsRpmbServer::new(power, Arc::clone(processor)).await {
            Ok(server) => Arc::new(server),
            Err(status) => {
                warn!(status:%; "Failed to create RPMB server");
                return Ok((None, None));
            }
        };
        if power.is_admin_slot_timed_out() {
            error!("Admin slot timed out while initializing RPMB; aborting driver start");
            return Err(DriverError::from(zx::Status::TIMED_OUT));
        }

        let rpmb_offer = ServiceOffer::<frpmb::ServiceMarker>::new()
            .add_default_named(service_fs, "default", OutgoingService::Rpmb)
            .build_zircon_offer();
        let rpmb_args = NodeBuilder::new("ufs.rpmb").add_offer(rpmb_offer).build();
        let rpmb_node = match parent_node.add_owned_child(rpmb_args).await {
            Ok((node, controller)) => {
                info!("Registered ufs.rpmb child node and fuchsia.hardware.rpmb.Service");
                Some(RpmbNode { _node: node, _controller: controller })
            }
            Err(status) => {
                warn!(status:%; "Failed to add ufs.rpmb node");
                None
            }
        };
        Ok((Some(rpmb_server), rpmb_node))
    }

    /// Builds the optional `BootSlot` server when `boot_enable` is `BOOT_ENABLE` (`0x01`) or
    /// `BOOT_ENABLE_PERMANENT` (`0x02`) and registers the controller-level `svc` entries (`Ufs`,
    /// `PowerStats`, and, when enabled, `BootSlot`) on `service_fs`.
    fn add_controller_outgoing_services<M: Mmio>(
        service_fs: &mut ServiceFs<ServiceObj<'static, OutgoingService>>,
        boot_enable: u8,
        processor: &Arc<TransferRequestProcessor<M>>,
        flags: &Arc<crate::inspect::DeviceFlags>,
        write_lock: Arc<futures::lock::Mutex<()>>,
        units: &[DiscoveredUnit],
    ) -> Option<Arc<UfsBootSlotServer<M>>> {
        service_fs
            .dir("svc")
            .add_fidl_service_instance("default", OutgoingService::Ufs)
            .add_fidl_service_instance("default", OutgoingService::PowerStats);
        let bootslot_server =
            matches!(boot_enable, BOOT_ENABLE | BOOT_ENABLE_PERMANENT).then(|| {
                let mask = enabled_boot_lun_mask(units);
                info!(
                    boot_enable,
                    enabled_boot_lun_mask = mask;
                    "Registered fuchsia.hardware.bootslot.Service"
                );
                if mask != 0b11 {
                    warn!(
                        boot_enable,
                        enabled_boot_lun_mask = mask;
                        "BootSlot service published without both Boot LU A and B enabled"
                    );
                }
                Arc::new(UfsBootSlotServer::new(
                    Arc::clone(processor),
                    Arc::clone(flags),
                    write_lock,
                    mask,
                ))
            });
        if bootslot_server.is_some() {
            service_fs.dir("svc").add_fidl_service_instance("default", OutgoingService::BootSlot);
        } else {
            info!(
                boot_enable;
                "Omitting fuchsia.hardware.bootslot.Service (boot feature not enabled)"
            );
        }
        bootslot_server
    }

    /// Publishes the outgoing directory and serves the `ufs`, `power_stats`, optional `bootslot`,
    /// per-LUN `volume`, `rpmb`, and devfs `block` connector services on `scope`.
    #[expect(clippy::too_many_arguments)]
    fn serve_outgoing_services(
        context: &mut DriverContext,
        scope: &fasync::Scope,
        mut service_fs: ServiceFs<ServiceObj<'static, OutgoingService>>,
        ufs_server: Arc<UfsServer>,
        power_stats_server: UfsPowerStatsServer,
        bootslot_server: Option<Arc<UfsBootSlotServer>>,
        rpmb_server: Option<Arc<UfsRpmbServer>>,
        block_servers: Arc<HashMap<u8, Arc<DriverBlockServer>>>,
        inline_crypto_servers: HashMap<
            u8,
            Arc<UfsInlineCryptoServer<DriverMmio, PlatformPower<DriverMmio>>>,
        >,
        connector_servers: Vec<(u8, ServerEnd<fdevfs::ConnectorMarker>)>,
    ) -> Result<(), DriverError> {
        context.serve_outgoing(&mut service_fs).map_err(|err| {
            error!(err:?; "Failed to serve outgoing directory");
            err
        })?;

        for (lun, connector_server) in connector_servers {
            if let Some(server) = block_servers.get(&lun).cloned() {
                let scope_handle = scope.to_handle();
                let stream = connector_server.into_stream();
                scope.spawn(run_connector(stream, move |channel| {
                    let stream =
                        BlockRequestStream::from_channel(fasync::Channel::from_channel(channel));
                    let server = Arc::clone(&server);
                    scope_handle.spawn(async move {
                        let _ = server.handle_requests(stream).await;
                    });
                }));
            }
        }

        let inline_crypto_servers = Arc::new(inline_crypto_servers);
        scope.spawn(async move {
            service_fs
                .for_each_concurrent(None, move |request| {
                    let ufs_server = Arc::clone(&ufs_server);
                    let power_stats_server = power_stats_server.clone();
                    let bootslot_server = bootslot_server.clone();
                    let block_servers = Arc::clone(&block_servers);
                    let inline_crypto_servers = Arc::clone(&inline_crypto_servers);
                    let rpmb_server = rpmb_server.clone();
                    async move {
                        match request {
                            OutgoingService::Ufs(fufs::ServiceRequest::Device(stream)) => {
                                let _ = ufs_server.serve(stream).await;
                            }
                            OutgoingService::PowerStats(fpowerstats::ServiceRequest::Device(
                                stream,
                            )) => {
                                power_stats_server.serve(stream).await;
                            }
                            OutgoingService::BootSlot(fbootslot::ServiceRequest::Device(
                                stream,
                            )) => {
                                if let Some(bootslot_server) = bootslot_server {
                                    bootslot_server.serve(stream).await;
                                }
                            }
                            OutgoingService::Volume(lun, volume_request) => match volume_request {
                                fvolume::ServiceRequest::InlineEncryption(stream) => {
                                    serve_inline_encryption_request(
                                        inline_crypto_servers.get(&lun),
                                        stream,
                                    )
                                    .await;
                                }
                                other => {
                                    if let Some(block_server) = block_servers.get(&lun) {
                                        handle_volume_request(block_server, other).await;
                                    }
                                }
                            },
                            OutgoingService::Rpmb(frpmb::ServiceRequest::Device(stream)) => {
                                if let Some(rpmb_server) = rpmb_server {
                                    rpmb_server.serve(stream).await;
                                }
                            }
                        }
                    }
                })
                .await;
        });
        Ok(())
    }

    /// Requests bus interconnect bandwidth on platform devices that provide a path.
    async fn set_bus_bandwidth(bus: &Bus, avg_bps: u64, peak_bps: u64) -> Result<(), UfsError> {
        if let Bus::Pdev { interconnect_path: Some(path) } = bus {
            check_fidl(
                "SetBandwidth",
                path.set_bandwidth(&bandwidth_request(avg_bps, peak_bps)).await,
            )
            .map_err(|_| UfsError::IoError)?;
        }
        Ok(())
    }

    pub async fn restore_bus_bandwidth(bus: &Bus) -> Result<(), UfsError> {
        Self::set_bus_bandwidth(
            bus,
            INTERCONNECT_AVG_BANDWIDTH_BPS,
            INTERCONNECT_PEAK_BANDWIDTH_BPS,
        )
        .await
    }

    pub async fn drop_bus_bandwidth(bus: &Bus) -> Result<(), UfsError> {
        Self::set_bus_bandwidth(bus, 0, 0).await
    }

    /// Releases the parent bus after the controller is stopped: drops the interconnect vote
    /// (pdev) or disables bus mastering (PCI).
    async fn release_bus(bus: &Bus) {
        match bus {
            Bus::Pdev { .. } => {
                let _ = Self::drop_bus_bandwidth(bus).await;
            }
            Bus::Pci { device } => {
                let _ = check_fidl("SetBusMastering", device.set_bus_mastering(false).await);
            }
        }
    }

    /// Starts teardown: signals stop so an unbounded suspend drain gives way to `stop()`, shuts
    /// down the power worker, locks [`PowerControl`], and closes new submissions.
    ///
    /// Returns the [`PowerGuard`], taken before submissions close so they never close under a
    /// running power transition. `stop()` holds it until the scope is cancelled, so no transition
    /// starts afterwards.
    async fn close_for_stop<'a, M: Mmio, H: PowerHooks>(
        power_worker: Option<&PowerWorker>,
        power: &'a PowerControl<M, H>,
    ) -> PowerGuard<'a, M, H> {
        if let Some(worker) = power_worker {
            worker.shutdown().await;
        } else {
            power.processor.request_stop();
        }
        let guard = power.lock().await;
        power.processor.close_submissions();
        guard
    }

    /// Wakes a sleeping PHY before driver teardown disables the host controller.
    ///
    /// When register access is [`RegisterAccess::Blocked`], the PHY is in `LinkIdle` or
    /// `HibernateSleep` while `HCE = 1` still owns DMA, so PHY clocks and the bus vote must return
    /// to `Active` before `quiesce` touches controller registers. Other `RegisterAccess` states
    /// leave the PHY alone so teardown neither wakes `PowerDown` rails nor overwrites `Off` with
    /// `OffUnconfirmed`.
    ///
    /// Takes the [`PowerGuard`] from [`Self::close_for_stop`]: holding it keeps the power worker
    /// from changing the power state for the rest of teardown.
    async fn prepare_phy_for_stop<M: Mmio, H: PowerHooks>(power: &mut PowerGuard<'_, M, H>) {
        if power.register_access() == RegisterAccess::Blocked {
            // Best-effort: quiesce only needs register access, whereas waking PHY clocks below is
            // required for MMIO.
            let _ = power.restore_bus_bandwidth().await;
            let wake_res =
                power.set_phy_power_state(fufs_phy::PowerState::Active, PowerStep::PhyActive).await;
            match wake_res {
                Ok(_) => power.allow_register_access_for_reset(),
                Err(err) => {
                    error!(
                        err:%;
                        "Failed to wake PHY before controller teardown; quarantining DMA memory"
                    );
                    power.mark_unreachable_unquiesced();
                }
            }
        }
    }

    /// Reads the driver's structured configuration, falling back to safe defaults if no config
    /// VMO was provided.
    fn take_config(context: &mut DriverContext) -> ufs_rust_config::Config {
        match context.take_config::<ufs_rust_config::Config>() {
            Ok(config) => config,
            Err(status) => {
                info!(status:%; "Could not read UFS structured config, using defaults");
                ufs_rust_config::Config {
                    suspend_enabled: false,
                    storage_power_management_enabled: false,
                }
            }
        }
    }

    fn apply_timeout_config<M: Mmio>(
        processor: &TransferRequestProcessor<M>,
        config: &ControllerConfig,
    ) {
        if config.command_timeout_sec > 0 {
            processor.set_timeout(zx::MonotonicDuration::from_seconds(i64::from(
                config.command_timeout_sec,
            )));
        }
    }

    /// Brings up the controller, link and device, then registers the child nodes. Stops the
    /// controller on failure.
    async fn initialize_with_resources(
        context: &mut DriverContext,
        resources: HardwareResources,
        config: ufs_rust_config::Config,
        runtime_pm_enabled: bool,
        system_suspend_enabled: bool,
    ) -> Result<Self, DriverError> {
        let framework_suspend_enabled = context.has_power_element_args();
        let HardwareResources {
            mmio,
            interrupt,
            bti,
            phy_proxy,
            inline_crypto,
            bus,
            quirks,
            io_coherent_dma,
            controller_config,
        } = resources;
        let scope = fasync::Scope::new();

        let controller = Arc::new(UfsController::new(mmio));
        let processor =
            match TransferRequestProcessor::new(&bti, Arc::clone(&controller), io_coherent_dma) {
                Ok(processor) => Arc::new(processor),
                Err(status) => {
                    error!(status:%; "Failed to create transfer request processor");
                    scope.cancel().await;
                    return Err(status.into());
                }
            };
        let device_manager = DeviceManager::new(quirks);
        Self::apply_timeout_config(&processor, &controller_config);
        let power = Arc::new(PowerControl::new(
            device_manager,
            Arc::clone(&processor),
            phy_proxy.clone(),
            PlatformPower::new(Arc::clone(&controller), bus, phy_proxy.clone(), scope.to_handle()),
        ));

        // Publish Inspect before bring-up so `power_step` and `bring_up_retries` are live from the
        // first PHY vote onward. `controller.record_inspect` reads MMIO, so it runs after
        // `bring_up_initial`.
        let mut guard = power.lock().await;
        let inspector = Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        if let Err(status) =
            inspect::publish_ufs_inspect(&context.incoming, &inspector, scope.to_handle())
        {
            warn!(status:%; "Failed to publish UFS Inspect tree");
        }
        ufs_node.record_child("config", |node| {
            config.record_inspect(node);
            controller_config.record_inspect(node);
            node.record_uint(
                "post_link_startup_delay_us",
                u64::from(guard.quirks.post_link_startup_delay_us),
            );
        });
        processor.record_inspect(&ufs_node);
        guard.auto_hibernate_timer_us = 0;
        guard.init_inspect(&ufs_node);

        // From here on every failure goes through the single cleanup block below.
        //
        // No PHY `Active` vote has been made yet, so register access starts `Off` and teardown
        // before bring-up touches no registers.
        guard.mark_off();
        // Pause the interrupt gate so an interrupt that is already pending waits until
        // `bring_up_initial` initializes the transfer list and unmasks `IE` (see
        // https://fxbug.dev/588492141).
        guard.pause_interrupts_for_bring_up();
        let mut interrupt_workers = InterruptWorkers::default();
        let result = async {
            interrupt_workers = spawn_interrupt_thread(interrupt, Arc::clone(&processor))?;
            let processor_for_timeout = Arc::clone(&processor);
            scope.spawn(async move { processor_for_timeout.run_io_timeout_task().await });
            if let Some(phy) = phy_proxy.as_ref() {
                match phy.get_properties().await {
                    Ok(props) => {
                        let supports_suspend_resume =
                            props.supports_suspend_resume.unwrap_or(false);
                        // UfsPhy.supports_suspend_resume gates full rail/controller PowerDown;
                        // link-hibernate SystemSleep works without it.
                        guard.power_down_supported = supports_suspend_resume;
                    }
                    Err(e) => {
                        warn!(
                            err:% = e;
                            "Failed to query PHY power capabilities; defaulting to link sleep"
                        );
                    }
                }
            }
            let units = guard
                .bring_up_initial()
                .await
                .map_err(|err| DriverError::from(zx::Status::from(err)))?;
            controller.record_inspect(&ufs_node);
            Self::bring_up_device(
                context,
                &power,
                &mut guard,
                units,
                &controller_config,
                inline_crypto,
                &processor,
                &scope,
                inspector,
                ufs_node,
            )
            .await
        }
        .await;
        let bound = match result {
            Ok(bound) => bound,
            Err(err) => {
                interrupt_workers.stop().await;
                // Stop DMA before cancelling background tasks and releasing the processor's
                // buffers.
                let _ = guard.quiesce().await;
                drop(guard);
                scope.cancel().await;
                return Err(err);
            }
        };
        drop(guard);

        let power_worker = runtime_pm_enabled.then(|| {
            let link_idle_timeout = Self::link_idle_timeout_for_config(&controller_config);
            PowerWorker::spawn(
                &scope,
                PowerWorkerParams {
                    power: Arc::clone(&power),
                    link_idle_timeout,
                    runtime_sleep_timeout: RUNTIME_SLEEP_TIMEOUT,
                },
            )
        });

        info!(luns = bound.logical_units.len(); "Bind Success");
        Ok(Self {
            framework_suspend_enabled,
            system_suspend_enabled,
            power_worker,
            interrupt_workers,
            scope,
            _inspector: bound.inspector,
            _parent_node: bound.parent_node,
            _logical_units: bound.logical_units,
            _rpmb_node: bound.rpmb_node,
            processor,
            block_servers: bound.block_servers,
            power,
        })
    }

    /// Sizes the `LinkIdle` timeout from `config` (at least [`LINK_IDLE_TIMEOUT`]).
    ///
    /// Uses at least [`LINK_IDLE_AHIT_MULTIPLIER`] * `auto_hibernate_timer_us` when enabled so
    /// the link hibernates before the worker reads `HCS`.
    fn link_idle_timeout_for_config(config: &ControllerConfig) -> zx::MonotonicDuration {
        let ahit_based = zx::MonotonicDuration::from_micros(i64::from(
            config.effective_auto_hibernate_timer_us(),
        )) * LINK_IDLE_AHIT_MULTIPLIER;
        LINK_IDLE_TIMEOUT.max(ahit_based)
    }

    /// Runs best-effort post-bring-up admin queries (`bBootLunEn`, feature configuration).
    ///
    /// # Errors
    ///
    /// Returns [`DriverError`] (`TIMED_OUT`) if any query times out and leaves the admin slot
    /// quarantined, which would block later queries and power transitions.
    async fn configure_post_bring_up<M: Mmio, H: PowerHooks>(
        power: &mut PowerGuard<'_, M, H>,
        processor: &TransferRequestProcessor<M>,
        units: &[DiscoveredUnit],
    ) -> Result<(), DriverError> {
        match power.read_attribute(processor, Attribute::BootLunEn, 0).await {
            Ok(boot_lun) => info!(boot_lun; "bBootLunEn read"),
            Err(e) => warn!(err:% = e; "Failed to read bBootLunEn"),
        }

        power.configure_features(processor, units).await;
        if power.is_admin_slot_timed_out() {
            error!("Admin slot timed out during post-bring-up queries; aborting driver start");
            return Err(DriverError::from(zx::Status::TIMED_OUT));
        }
        Ok(())
    }

    /// Post-bring-up feature configuration and child node registration. QEMU skips auto-hibernate.
    async fn bring_up_device(
        context: &mut DriverContext,
        power_ctrl: &Arc<PowerControl<DriverMmio, PlatformPower<DriverMmio>>>,
        power: &mut PowerGuard<'_, DriverMmio, PlatformPower<DriverMmio>>,
        units: Vec<DiscoveredUnit>,
        controller_config: &ControllerConfig,
        inline_crypto_proxy: Option<finlineencryption::ControllerProxy>,
        processor: &Arc<TransferRequestProcessor<DriverMmio>>,
        scope: &fasync::Scope,
        inspector: Inspector,
        ufs_node: InspectNode,
    ) -> Result<BoundDevice, DriverError> {
        let quirks = power.quirks;
        let ah8_timer_us = controller_config.effective_auto_hibernate_timer_us();
        Self::configure_post_bring_up(power, processor, &units).await?;
        let inline_crypto_proxy =
            Self::enable_inline_crypto(processor.controller(), inline_crypto_proxy, quirks).await;
        if !quirks.qemu {
            if ah8_timer_us == 0 {
                info!("UFS Auto-Hibernate (AH8) disabled by driver config");
            }
            let _ = power.configure_auto_hibernate(ah8_timer_us);
        }

        // Register LUN block devices, initialize RPMB and serve the outgoing FIDL protocols.
        let mut service_fs = ServiceFs::new();
        let parent_node = context.take_node().map_err(|err| {
            error!(err:?; "Failed to take DFv2 parent node");
            err
        })?;
        let registered =
            Self::register_logical_units(power, &units, processor, &parent_node, &mut service_fs)
                .await?;
        let mut logical_units = Vec::with_capacity(registered.len());
        let mut block_servers = HashMap::with_capacity(registered.len());
        let mut inline_crypto_servers = HashMap::new();
        let mut connector_servers = Vec::with_capacity(registered.len());
        let mut bound_luns = Vec::with_capacity(registered.len() + 1);
        for item in registered {
            if let Some(proxy) = inline_crypto_proxy.as_ref() {
                inline_crypto_servers.insert(
                    item.lun,
                    Arc::new(UfsInlineCryptoServer::new(
                        item.lun,
                        Arc::clone(&item.block_server),
                        proxy.clone(),
                        Arc::clone(power_ctrl),
                    )),
                );
            }
            logical_units.push(item.logical_unit);
            block_servers.insert(item.lun, item.block_server);
            connector_servers.push((item.lun, item.connector_server));
            bound_luns.push(item.lun);
        }
        power.record_logical_unit_count(logical_units.len());
        inspector.root().record(ufs_node);
        let block_servers = Arc::new(block_servers);

        let (rpmb_server, rpmb_node) =
            Self::init_rpmb(&parent_node, &mut service_fs, power, processor).await?;
        if rpmb_server.is_some() {
            bound_luns.push(RPMB_LUN);
        }
        power.bound_luns = bound_luns;
        power.inline_crypto = inline_crypto_proxy;
        let ufs_server = Arc::new(UfsServer::new(Arc::clone(processor), Arc::clone(power.flags())));
        let power_stats_server =
            UfsPowerStatsServer::new(Arc::clone(processor.controller().hibernate_stats()));
        let bootslot_server = Self::add_controller_outgoing_services(
            &mut service_fs,
            power.device_descriptor().boot_enable,
            processor,
            power.flags(),
            ufs_server.write_lock(),
            &units,
        );
        Self::serve_outgoing_services(
            context,
            scope,
            service_fs,
            ufs_server,
            power_stats_server,
            bootslot_server,
            rpmb_server,
            Arc::clone(&block_servers),
            inline_crypto_servers,
            connector_servers,
        )?;
        Ok(BoundDevice { inspector, parent_node, logical_units, rpmb_node, block_servers })
    }

    /// Probes whether the PHY service exposes the optional `inline_crypto` member and connects to
    /// it only when present.
    ///
    /// Opening the member with `PROTOCOL_NODE` and awaiting `Node.Query` avoids racing a pipelined
    /// `Directory.Open` rejection against controller bring-up, and avoids opening a backend
    /// connection when the member is absent.
    async fn connect_phy_inline_crypto(
        incoming: &Incoming,
        phy_service: Option<&fufs_phy::ServiceProxy>,
    ) -> Option<finlineencryption::ControllerProxy> {
        let service = phy_service?;
        let path = format!(
            "{SVC_DIR}/{}/{PHY_INSTANCE}/inline_crypto",
            fufs_phy::ServiceMarker::SERVICE_NAME,
        );
        let (node, server_end) = create_proxy::<fio::NodeMarker>();
        if incoming.open(&path, fio::Flags::PROTOCOL_NODE, server_end.into_channel()).is_err() {
            return None;
        }
        if node.query().await.is_err() {
            return None;
        }
        service.connect_to_inline_crypto().ok()
    }

    /// Queries `Controller::GetProperties()` and enables UFSHCI inline encryption once on non-QEMU
    /// hardware when the backend advertises `supports_restore_keys == Some(true)`.
    ///
    /// Drops the proxy without setting `HCE.CGEN` (so no `Device` service is exported) if
    /// `GetProperties()` returns `Some(false)`, `None`, or any FIDL error, because Rust FIDL
    /// latches transport and decode errors on the client and backends without key restoration
    /// cannot preserve active keys across `PowerDown` resets.
    async fn enable_inline_crypto<M: Mmio>(
        controller: &UfsController<M>,
        inline_crypto_proxy: Option<finlineencryption::ControllerProxy>,
        quirks: HostQuirks,
    ) -> Option<finlineencryption::ControllerProxy> {
        let proxy = inline_crypto_proxy?;
        if quirks.qemu {
            return None;
        }
        match proxy.get_properties().await {
            Ok(props) if props.supports_restore_keys == Some(true) => {}
            Ok(props) => {
                warn!(
                    supports_restore_keys:? = props.supports_restore_keys;
                    "Inline encryption backend does not support RestoreKeys; disabling crypto"
                );
                return None;
            }
            Err(err) => {
                warn!(
                    err:%;
                    "Failed to query inline encryption properties; disabling inline crypto"
                );
                return None;
            }
        }
        if controller.enable_inline_crypto() == 0 {
            warn!("Inline encryption unavailable on UFSHCI controller");
            return None;
        }
        controller.is_crypto_enabled().then_some(proxy)
    }

    /// Disposes of `inline_crypto_proxy` during driver stop.
    ///
    /// When `quiesced` is true (`HCE == 0`), dropping the proxy closes the channel so the
    /// backend evicts active keyslots. When `quiesced` is false, leaks the channel handle so
    /// backend auto-eviction cannot race live DMA or unpowered MMIO.
    fn finalize_crypto_on_stop(
        quiesced: bool,
        inline_crypto_proxy: Option<finlineencryption::ControllerProxy>,
    ) {
        if !quiesced && let Some(proxy) = inline_crypto_proxy {
            match proxy.into_channel() {
                Ok(channel) => std::mem::forget(channel.into_zx_channel()),
                Err(proxy) => {
                    warn!("Inline crypto proxy still shared on stop; leaking proxy");
                    std::mem::forget(proxy);
                }
            }
        }
    }

    /// Executes [`Driver::stop`] teardown up to bus release and returns the locked [`PowerGuard`].
    async fn stop_driver<'a, M, H>(
        power_worker: Option<&PowerWorker>,
        power: &'a PowerControl<M, H>,
        processor: &TransferRequestProcessor<M>,
        block_servers: &HashMap<u8, Arc<LunBlockServer<M>>>,
        interrupt_workers: InterruptWorkers,
        scope: fasync::ScopeHandle,
    ) -> PowerGuard<'a, M, H>
    where
        M: Mmio + Send + Sync + 'static,
        H: PowerHooks,
    {
        // Shut down the power worker so suspend and resume transitions stop, lock `power` for the
        // rest of teardown, and close new submissions so callers fail fast while active slots
        // finish. Clients parked on client IO admission fail here too.
        let mut power = Self::close_for_stop(power_worker, power).await;
        // Reject new block and mapper sessions and close the key registry immediately, but defer
        // `terminate()` until after `quiesce()` completes wedged slots and releases any mapper
        // buffer pool capacity they hold, matching C++ `Ufs::Stop()`.
        for server in block_servers.values() {
            server.session_manager().begin_shutdown();
        }
        // Drain remaining in-flight transfers while interrupts are still running.
        if let Err(err) = processor.drain_inflight(processor.command_timeout()).await {
            warn!(err:?; "Timed out draining in-flight UFS requests before quiesce");
        }
        // Wake a clock-gated PHY if needed and disable the controller (`HCE = 0`) so DMA stops and
        // stuck slots fail (unpinning PMTs only when `HCE = 0` is confirmed, otherwise
        // quarantining them).
        Self::prepare_phy_for_stop(&mut power).await;
        let quiesced = match power.quiesce().await {
            Ok(()) => true,
            Err(e) => {
                error!(err:? = e; "Failed to quiesce UFS controller");
                false
            }
        };
        // Stop the interrupt thread now that no more completions can arrive, before `terminate()`
        // marks each session manager shut down.
        interrupt_workers.stop().await;
        // Terminate open block and mapper sessions off the async executor so `scope` keeps polling
        // aborted session futures until detached workers and FIFO threads drop their references.
        join_all(block_servers.values().map(|server| {
            let server = Arc::clone(server);
            fasync::unblock(move || server.session_manager().terminate())
        }))
        .await;
        // Cancel the async scope to stop the timeout task and FIDL/devfs servers.
        scope.cancel().await;
        // Release or leak the inline encryption backend channel after scope teardown drops all
        // `UfsInlineCryptoServer` clones.
        Self::finalize_crypto_on_stop(quiesced, power.inline_crypto.take());
        power
    }
}

/// Serves `inline_encryption` requests for one LUN, returning `NOT_FOUND` when inline encryption
/// is disabled.
async fn serve_inline_encryption_request<M: Mmio + Send + Sync + 'static, H: PowerHooks>(
    server: Option<&Arc<UfsInlineCryptoServer<M, H>>>,
    stream: finlineencryption::DeviceRequestStream,
) {
    if let Some(server) = server {
        Arc::clone(server).serve(stream).await;
    } else {
        let _ = stream.control_handle().shutdown_with_epitaph(zx::Status::NOT_FOUND);
    }
}

/// Dispatches `volume` and `mapper` requests for a single logical unit's block server.
async fn handle_volume_request<M: Mmio + Send + Sync + 'static>(
    block_server: &LunBlockServer<M>,
    request: fvolume::ServiceRequest,
) {
    match request {
        fvolume::ServiceRequest::Volume(stream) => {
            if let Err(err) = block_server.handle_requests(stream).await {
                warn!(err:?; "Volume request stream failed");
            }
        }
        fvolume::ServiceRequest::Mapper(stream) => {
            if let Err(err) = block_server.handle_mapper_requests(stream).await {
                warn!(err:?; "Mapper request stream failed");
            }
        }
        fvolume::ServiceRequest::InlineEncryption(_) | fvolume::ServiceRequest::Token(_) => {}
    }
}

impl Driver for UfsDriver {
    const NAME: &'static str = "ufs";

    async fn start(mut context: DriverContext) -> Result<Self, DriverError> {
        info!("UfsDriver starting...");
        apply_worker_scheduler_role(&context).await;
        let config = Self::take_config(&mut context);
        let resources = Self::acquire_hardware_resources(&context).await?;
        // QEMU's emulated controller supports no power management (see `HostQuirks::qemu`).
        // Runtime link-idle and sleep need only storage power management; the CPU power
        // dependency exists only for system suspend.
        let runtime_pm_enabled = config.storage_power_management_enabled && !resources.quirks.qemu;
        let system_suspend_enabled = config.suspend_enabled && runtime_pm_enabled;
        let bus = resources.bus.clone();
        match Self::initialize_with_resources(
            &mut context,
            resources,
            config,
            runtime_pm_enabled,
            system_suspend_enabled,
        )
        .await
        {
            Ok(driver) => {
                // `driver_manager` registration is one-shot, so run it only after bring-up
                // succeeds; fail `start()` on error because `driver_manager` waits for it.
                if system_suspend_enabled
                    && let Err(status) = Self::configure_power_dependency(&context).await
                {
                    error!(status:%; "Failed to register CPU power dependency");
                    driver.stop().await;
                    return Err(status.into());
                }
                Ok(driver)
            }
            Err(err) => {
                Self::release_bus(&bus).await;
                Err(err)
            }
        }
    }

    async fn stop(self) {
        let power = Self::stop_driver(
            self.power_worker.as_ref(),
            &self.power,
            &self.processor,
            &self.block_servers,
            self.interrupt_workers,
            self.scope.to_handle(),
        )
        .await;
        // Release the parent bus (interconnect vote or PCI bus mastering).
        power.run_power_step(PowerStep::BusDrop, Self::release_bus(&power.hooks().bus)).await;
    }
}

impl SuspendableDriver for UfsDriver {
    async fn suspend(&self) {
        if self.system_suspend_enabled
            && let Some(worker) = &self.power_worker
        {
            // The framework cannot act on a failed suspend, and the power worker already logs the
            // failure with its cause.
            let _ = worker.suspend().await;
        }
    }

    async fn resume(&self) {
        if self.system_suspend_enabled
            && let Some(worker) = &self.power_worker
        {
            // The framework cannot act on a failed resume; `worker.resume()` only arms demand wake
            // and returns `Err` only if the power worker has already stopped.
            let _ = worker.resume().await;
        }
    }

    fn suspend_enabled(&self) -> bool {
        self.framework_suspend_enabled
    }
}

driver_register!(Suspendable<UfsDriver>);

/// Dedicated interrupt worker threads that wait on hardware interrupts via `zx::Interrupt::wait`
/// without hopping through the driver's async executor.
#[derive(Default)]
struct InterruptWorkers {
    /// Interrupt handles and worker thread join handles.
    inner: InterruptWorkersInner,
    /// Set by [`InterruptWorkers::take_and_destroy`] to signal worker threads to exit cleanly.
    stop_requested: Arc<AtomicBool>,
    /// Interrupt gate stopped by [`InterruptWorkers::take_and_destroy`] so the parked interrupt
    /// thread exits cleanly.
    interrupt_gate: Option<Arc<crate::controller::InterruptGate>>,
}

#[derive(Default)]
struct InterruptWorkersInner {
    /// Duplicate interrupt handles destroyed by [`InterruptWorkers::take_and_destroy`] to unblock
    /// each worker thread's `zx::Interrupt::wait` with `zx::Status::CANCELED`.
    interrupts: Vec<zx::Interrupt>,
    threads: Vec<JoinHandle<()>>,
}

impl InterruptWorkers {
    /// Destroys the interrupt objects so any blocked `wait()` returns `zx::Status::CANCELED`,
    /// stops the interrupt gate so the parked thread unparks, and returns the thread join handles.
    fn take_and_destroy(self) -> Vec<JoinHandle<()>> {
        self.stop_requested.store(true, Ordering::Release);
        if let Some(interrupt_gate) = &self.interrupt_gate {
            interrupt_gate.stop();
        }
        for irq in self.inner.interrupts {
            if let Err(status) = irq.destroy() {
                warn!(status:%; "Failed to destroy UFS interrupt on stop");
            }
        }
        self.inner.threads
    }

    /// Destroys all interrupts and joins the worker threads off the async executor.
    async fn stop(self) {
        let threads = self.take_and_destroy();
        if !threads.is_empty() {
            fasync::unblock(move || {
                for handle in threads {
                    let _ = handle.join();
                }
            })
            .await;
        }
    }
}

/// Spawns a dedicated OS thread that waits on `interrupt` and services completions directly
/// without hopping through the driver's async executor.
fn spawn_interrupt_thread<M, K>(
    interrupt: zx::Interrupt<K>,
    processor: Arc<TransferRequestProcessor<M>>,
) -> Result<InterruptWorkers, DriverError>
where
    M: Mmio + Send + Sync + 'static,
    K: zx::InterruptKind + Send + 'static,
{
    let irq_for_stop = interrupt.duplicate_handle(zx::Rights::SAME_RIGHTS).map_err(|status| {
        error!(status:%; "Failed to duplicate UFS interrupt handle");
        DriverError::from(status)
    })?;
    let irq_for_stop = zx::Interrupt::from(zx::NullableHandle::from(irq_for_stop));
    let interrupt_gate = Arc::clone(processor.controller().interrupt_gate());
    let stop_requested = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_requested);
    let handle = Builder::new()
        .name("ufs-irq-0".to_string())
        .spawn(move || {
            if let Err(e) = fuchsia_scheduler::set_role_for_this_thread(IRQ_SCHEDULER_ROLE) {
                warn!(err:? = e; "Failed to set UFS irq thread scheduler role");
            }
            loop {
                match interrupt.wait() {
                    Ok(_) => {}
                    Err(zx::Status::CANCELED) => return,
                    Err(status) => {
                        if !worker_stop.load(Ordering::Acquire) {
                            error!(status:%; "UFS irq wait failed");
                        }
                        break;
                    }
                }
                if worker_stop.load(Ordering::Acquire) {
                    return;
                }
                let Some(_interrupt_guard) = processor.controller().interrupt_gate().enter() else {
                    return;
                };
                let _ = processor.service_interrupt();
            }
            if !worker_stop.load(Ordering::Acquire) {
                error!("UFS irq loop exited; in-flight requests will time out");
            }
        })
        .map_err(|e| {
            error!(err:% = e; "Failed to spawn UFS irq thread");
            DriverError::from(zx::Status::NO_RESOURCES)
        })?;
    Ok(InterruptWorkers {
        inner: InterruptWorkersInner { interrupts: vec![irq_for_stop], threads: vec![handle] },
        stop_requested,
        interrupt_gate: Some(interrupt_gate),
    })
}

/// UFS driver error mapping to `zx::Status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UfsError {
    /// Requested transfer slot index is out of bounds.
    #[error("Invalid transfer slot: {0}")]
    InvalidSlot(u32),
    /// Controller, UIC, or UTP operation timed out.
    #[error("UFS operation timed out")]
    Timeout,
    /// UIC command failed with the given opcode and `UICCMDARG2` result code.
    #[error("UIC command {opcode:#x} failed with code {code:#x}")]
    UicError {
        /// UIC command opcode (`DME_*`).
        opcode: u8,
        /// `UICCMDARG2` configuration result code.
        code: u32,
    },
    /// UIC power-mode or hibernate transition failed with `HCS.UPMCRS` status.
    #[error("UIC command {opcode:#x} failed with UPMCRS {status:#x}")]
    PowerModeError {
        /// UIC command opcode (`DME_*`).
        opcode: u8,
        /// `HCS.UPMCRS` power-mode change request status code.
        status: u32,
    },
    /// `UfsPhy` FIDL call failed with the given status.
    #[error("UFS PHY error: {0}")]
    PhyError(zx::Status),
    /// Target device returned SCSI `CHECK CONDITION`.
    #[error("SCSI Check Condition")]
    CheckCondition,
    /// Target device returned SCSI `BUSY` or `TASK SET FULL`.
    #[error("SCSI Busy or Task Set Full")]
    Busy,
    /// General hardware or transport I/O error.
    #[error("UFS I/O error")]
    IoError,
    /// Caller supplied an out-of-range or malformed parameter.
    #[error("Invalid parameter")]
    InvalidParameter,
    /// Requested capability or operation is not supported by the controller or device.
    #[error("Operation not supported")]
    NotSupported,
}

impl From<UfsError> for zx::Status {
    fn from(err: UfsError) -> Self {
        match err {
            UfsError::InvalidSlot(_) => zx::Status::OUT_OF_RANGE,
            UfsError::Timeout => zx::Status::TIMED_OUT,
            UfsError::UicError { .. } | UfsError::PowerModeError { .. } => zx::Status::INTERNAL,
            UfsError::PhyError(status) => status,
            UfsError::CheckCondition => zx::Status::IO_REFUSED,
            UfsError::IoError | UfsError::Busy => zx::Status::IO,
            UfsError::InvalidParameter => zx::Status::INVALID_ARGS,
            UfsError::NotSupported => zx::Status::NOT_SUPPORTED,
        }
    }
}

/// Platform-level power hooks (bus interconnect votes and `UfsPhy` init) owned by
/// [`PowerControl`].
pub struct PlatformPower<M: Mmio> {
    controller: Arc<UfsController<M>>,
    pub bus: Bus,
    phy_proxy: Option<fufs_phy::UfsPhyProxy>,
    scope: fasync::ScopeHandle,
    /// Child scope owning the `Ufshci` callback task spawned for the active `UfsPhy.Init`.
    ufshci_scope: Option<fasync::Scope>,
}

impl<M: Mmio> PlatformPower<M> {
    pub fn new(
        controller: Arc<UfsController<M>>,
        bus: Bus,
        phy_proxy: Option<fufs_phy::UfsPhyProxy>,
        scope: fasync::ScopeHandle,
    ) -> Self {
        Self { controller, bus, phy_proxy, scope, ufshci_scope: None }
    }
}

impl<M: Mmio + Send + Sync + 'static> PowerHooks for PlatformPower<M> {
    /// Initializes the attached PHY and spawns its DME callback server on a child scope.
    ///
    /// The callback server outlives `Init` because the PHY keeps the channel for
    /// `PrePowerModeChange`. The child scope is cancelled before the next `Init`, on `Init`
    /// failure, and on [`Driver::stop`].
    fn init_phy(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
        async {
            if let Some(old) = self.ufshci_scope.take() {
                old.cancel().await;
            }
            let Some(phy) = self.phy_proxy.as_ref() else {
                return Ok(());
            };
            info!("UFS PHY detected, performing PHY initialization...");
            let child = self.scope.new_child();
            let (client_end, server_end) = create_endpoints::<fufs_phy::UfshciMarker>();
            let controller_for_phy = Arc::clone(&self.controller);
            let stream = server_end.into_stream();
            child.spawn(async move {
                if let Err(e) = handle_ufshci_stream(stream, controller_for_phy).await {
                    warn!(err:? = e; "UFSHCI stream closed");
                }
            });
            match map_phy_result(phy.init(client_end).await) {
                Ok(()) => {
                    info!("UFS PHY initialization successful");
                    self.ufshci_scope = Some(child);
                    Ok(())
                }
                Err(err) => {
                    error!(err:%; "UfsPhy.Init failed");
                    child.cancel().await;
                    Err(err)
                }
            }
        }
    }

    fn drop_bus_bandwidth(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
        UfsDriver::drop_bus_bandwidth(&self.bus)
    }

    fn restore_bus_bandwidth(&mut self) -> impl Future<Output = Result<(), UfsError>> + Send {
        UfsDriver::restore_bus_bandwidth(&self.bus)
    }
}

#[cfg(test)]
mod testing;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::RPMB_LUN;
    use crate::descriptors::{
        DescriptorType, DeviceDescriptor, GeometryDescriptor, UnitDescriptor,
    };
    use crate::power::{Admission, PowerControl, PowerState};
    use crate::registers::{
        CapabilityReg, HostControllerEnableReg, HostControllerIdentificationReg,
        HostControllerStatusReg, InterruptEnableReg, InterruptStatusReg, PowerModeStatus,
    };
    use crate::request_list::SlotState;
    use crate::scsi::{
        PERIPHERAL_DEVICE_TYPE_DIRECT_ACCESS, PERIPHERAL_DEVICE_TYPE_HOST_MANAGED_ZONED,
        ScsiOpcode, ScsiStatus, StartStopPowerCondition,
    };
    use crate::testing::fake_ufs::{
        FAKE_HW_TIMEOUT, FakeMmio, FakeUtp, HCS_ACTIVE_LINK, HCS_DEVICE_PRESENT,
        complete_uic_command, hcs_power_mode_status, map_vmo, uic_hardware, uic_opcode, wait_until,
    };
    use crate::testing::{
        ADMIN_SLOT, MMIO_SIZE, OCS_SUCCESS, PAGE_SIZE, answer_inquiry, answer_system_suspend,
        answer_tur, create_test_processor, create_unstarted_test_processor, expire_deadline,
        fake_utp, io_callback, scsi_response, slot_pinned, slot_state, wait_async,
        wait_for_any_doorbell,
    };
    use crate::transfer_request_processor::DataTransfer;
    use crate::uic::UicCommandOpcode;
    use crate::upiu::CommandUpiu;
    use fidl::endpoints::create_proxy_and_stream;
    use fidl_fuchsia_storage_block as fblock;
    use fidl_next::fuchsia::create_channel;
    use fidl_next::{Request, Responder, ServerDispatcher};
    use fidl_next_fuchsia_driver_framework::{
        Node as FidlNextNode, NodeServerHandler, node as fdf_node,
    };
    use fuchsia_sync::Mutex;
    use futures::channel::oneshot;
    use futures::{FutureExt, poll, select};
    use mapping::{Extent, Extents, MappingCommand, PENDING_COMMANDS_CAPACITY, RawMappingCommand};
    use mmio::{ReadableRegister, Register, WritableRegister};
    use std::future::Future;
    use std::mem::size_of;
    use std::pin::pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc as sync_mpsc;
    use std::task::Poll;
    use std::thread;
    use std::time::{Duration, Instant};
    use vmo_fifo::{Alignment, SyncSender};
    use zerocopy::IntoBytes;
    use zerocopy::byteorder::big_endian::U64;

    #[fuchsia::test]
    fn test_ufs_error_to_status() {
        assert_eq!(zx::Status::from(UfsError::InvalidSlot(40)), zx::Status::OUT_OF_RANGE);
        assert_eq!(zx::Status::from(UfsError::Timeout), zx::Status::TIMED_OUT);
        assert_eq!(
            zx::Status::from(UfsError::UicError { opcode: 0x16, code: 1 }),
            zx::Status::INTERNAL
        );
        assert_eq!(
            zx::Status::from(UfsError::PowerModeError { opcode: 0x02, status: 5 }),
            zx::Status::INTERNAL
        );
        assert_eq!(
            zx::Status::from(UfsError::PhyError(zx::Status::PEER_CLOSED)),
            zx::Status::PEER_CLOSED
        );
        assert_eq!(zx::Status::from(UfsError::CheckCondition), zx::Status::IO_REFUSED);
        assert_eq!(zx::Status::from(UfsError::Busy), zx::Status::IO);
        assert_eq!(zx::Status::from(UfsError::IoError), zx::Status::IO);
        assert_eq!(zx::Status::from(UfsError::InvalidParameter), zx::Status::INVALID_ARGS);
        assert_eq!(zx::Status::from(UfsError::NotSupported), zx::Status::NOT_SUPPORTED);

        assert_eq!(ufs_error_to_raw_status(UfsError::Timeout), zx::Status::TIMED_OUT.into_raw());
        assert_eq!(
            ufs_error_to_raw_status(UfsError::UicError { opcode: 0x01, code: 1 }),
            zx::Status::IO.into_raw()
        );
        assert_eq!(
            ufs_error_to_raw_status(UfsError::PowerModeError { opcode: 0x02, status: 5 }),
            zx::Status::IO.into_raw()
        );
        assert_eq!(ufs_error_to_raw_status(UfsError::IoError), zx::Status::BAD_STATE.into_raw());
        assert_eq!(
            ufs_error_to_raw_status(UfsError::PhyError(zx::Status::IO)),
            zx::Status::INTERNAL.into_raw()
        );
        assert_eq!(
            ufs_error_to_raw_status(UfsError::InvalidParameter),
            zx::Status::INTERNAL.into_raw()
        );
    }

    #[fuchsia::test]
    fn test_ufs_error_display() {
        assert_eq!(UfsError::InvalidSlot(7).to_string(), "Invalid transfer slot: 7");
        assert_eq!(
            UfsError::UicError { opcode: 0x16, code: 0x1 }.to_string(),
            "UIC command 0x16 failed with code 0x1"
        );
        assert_eq!(
            UfsError::PowerModeError { opcode: 0x02, status: 0x5 }.to_string(),
            "UIC command 0x2 failed with UPMCRS 0x5"
        );
        assert_eq!(
            UfsError::PhyError(zx::Status::PEER_CLOSED).to_string(),
            "UFS PHY error: PEER_CLOSED"
        );
    }

    fn make_driver_processor() -> (zx::Vmo, Arc<TransferRequestProcessor<DriverMmio>>) {
        let bti = fake_bti::FakeBti::create().unwrap();
        let vmo = zx::Vmo::create(MMIO_SIZE as u64).unwrap();
        vmo.write(&HCS_ACTIVE_LINK.to_le_bytes(), HostControllerStatusReg::OFFSET as u64).unwrap();
        let mmio = map_vmo(&vmo, MMIO_SIZE);
        let controller = Arc::new(UfsController::new(mmio));
        let processor = Arc::new(TransferRequestProcessor::new(&bti, controller, false).unwrap());
        processor.init().unwrap();
        (vmo, processor)
    }

    /// Minimal `fidl_next` `Node` server for unit tests; accepts `AddChild` requests (including
    /// on owned child nodes) and optionally counts `AddChild` calls on the root node.
    struct FakeNodeServer {
        add_child_calls: Option<Arc<AtomicUsize>>,
        child_tasks: Vec<fasync::Task<()>>,
    }

    impl NodeServerHandler for FakeNodeServer {
        async fn add_child(
            &mut self,
            request: Request<fdf_node::AddChild>,
            responder: Responder<fdf_node::AddChild>,
        ) {
            if let Some(calls) = &self.add_child_calls {
                calls.fetch_add(1, Ordering::AcqRel);
            }
            if let Some(child_server) = request.payload().node {
                let dispatcher = ServerDispatcher::new(child_server);
                self.child_tasks.push(fasync::Task::local(async move {
                    let _: Result<_, _> = dispatcher
                        .run(FakeNodeServer { add_child_calls: None, child_tasks: Vec::new() })
                        .await;
                }));
            }
            let _: Result<(), _> = responder.respond(()).await;
        }

        async fn provide_resource(
            &mut self,
            _request: Request<fdf_node::ProvideResource>,
            responder: Responder<fdf_node::ProvideResource>,
        ) {
            let _: Result<(), _> = responder.respond(()).await;
        }
    }

    fn spawn_fake_node(add_child_calls: Option<Arc<AtomicUsize>>) -> (Node, fasync::Task<()>) {
        let (client, server) = create_channel::<FidlNextNode>();
        let dispatcher = ServerDispatcher::new(server);
        let task = fasync::Task::local(async move {
            let _: Result<_, _> =
                dispatcher.run(FakeNodeServer { add_child_calls, child_tasks: Vec::new() }).await;
        });
        (Node::from(client), task)
    }

    fn make_device_manager_and_units(specs: &[(u8, u8)]) -> (DeviceManager, Vec<DiscoveredUnit>) {
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.set_descriptors(
            DeviceDescriptor::default(),
            GeometryDescriptor {
                min_addr_block_size: 8,
                max_in_buffer_size: 64,
                max_out_buffer_size: 64,
                ..Default::default()
            },
        );
        let units = specs
            .iter()
            .map(|&(lun, logical_block_size)| DiscoveredUnit {
                lun,
                descriptor: UnitDescriptor {
                    length: size_of::<UnitDescriptor>() as u8,
                    descriptor_idn: DescriptorType::Unit as u8,
                    lu_enable: LU_ENABLED,
                    logical_block_size,
                    logical_block_count: U64::new(1024),
                    ..Default::default()
                },
            })
            .collect();
        (mgr, units)
    }

    #[fuchsia::test]
    async fn test_register_logical_units_uses_admin_slot_and_fails_on_timeout() {
        // A non-timeout `TEST UNIT READY` error runs once on `ADMIN_SLOT`, warns, and still
        // registers the direct-access LUN.
        {
            let (mmio_vmo, processor) = make_driver_processor();
            let mut utp = FakeUtp::new(&mmio_vmo, MMIO_SIZE, &processor);
            let hardware = thread::spawn(move || {
                answer_inquiry(&mut utp, 0, PERIPHERAL_DEVICE_TYPE_DIRECT_ACCESS);
                let slot = wait_for_any_doorbell(&utp);
                assert_eq!(slot, ADMIN_SLOT);
                assert_eq!(
                    utp.request::<CommandUpiu>(slot).cdb[0],
                    ScsiOpcode::TestUnitReady as u8
                );
                let mut resp = scsi_response(slot, 0);
                resp.header.response = 1;
                utp.complete(slot, resp.as_bytes(), OCS_SUCCESS);
                utp
            });
            let (parent_node, node_task) = spawn_fake_node(None);
            let (mgr, units) = make_device_manager_and_units(&[(0, 12)]);
            let mut service_fs = ServiceFs::new();
            let registered = UfsDriver::register_logical_units(
                &mgr,
                &units,
                &processor,
                &parent_node,
                &mut service_fs,
            )
            .await
            .expect("non-timeout TUR error should warn and still register LUN");
            assert_eq!(registered.len(), 1);
            assert_eq!(registered[0].lun, 0);
            let utp = hardware.join().unwrap();
            assert_eq!(utp.doorbell(), 0);
            drop(registered);
            drop(parent_node);
            node_task.await;
        }

        // An `INQUIRY` timeout quarantines `ADMIN_SLOT` and fails registration with `TIMED_OUT`.
        {
            let (mmio_vmo, processor) = make_driver_processor();
            processor.set_timeout(zx::MonotonicDuration::from_millis(5));
            let utp = FakeUtp::new(&mmio_vmo, MMIO_SIZE, &processor);
            let (node_client, _node_server) = create_channel::<FidlNextNode>();
            let parent_node = Node::from(node_client);
            let (mgr, units) = make_device_manager_and_units(&[(0, 12)]);
            let mut service_fs = ServiceFs::new();
            let mut reg_fut = Box::pin(UfsDriver::register_logical_units(
                &mgr,
                &units,
                &processor,
                &parent_node,
                &mut service_fs,
            ));
            assert!(poll!(reg_fut.as_mut()).is_pending());
            assert_eq!(utp.request::<CommandUpiu>(ADMIN_SLOT).cdb[0], ScsiOpcode::Inquiry as u8);
            expire_deadline(&processor, ADMIN_SLOT);
            processor.handle_expired_slots().await;
            let err =
                reg_fut.await.err().expect("INQUIRY timeout must fail register_logical_units");
            assert!(matches!(err, DriverError::Status(zx::Status::TIMED_OUT)));
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);
        }

        // A `TEST UNIT READY` timeout (after `INQUIRY` succeeds) quarantines `ADMIN_SLOT` and
        // fails registration with `TIMED_OUT`.
        {
            let (mmio_vmo, processor) = make_driver_processor();
            processor.set_timeout(zx::MonotonicDuration::from_millis(5));
            let mut utp = FakeUtp::new(&mmio_vmo, MMIO_SIZE, &processor);
            let (node_client, _node_server) = create_channel::<FidlNextNode>();
            let parent_node = Node::from(node_client);
            let (mgr, units) = make_device_manager_and_units(&[(0, 12)]);
            let mut service_fs = ServiceFs::new();
            let mut reg_fut = Box::pin(UfsDriver::register_logical_units(
                &mgr,
                &units,
                &processor,
                &parent_node,
                &mut service_fs,
            ));
            assert!(poll!(reg_fut.as_mut()).is_pending());
            answer_inquiry(&mut utp, 0, PERIPHERAL_DEVICE_TYPE_DIRECT_ACCESS);
            assert!(poll!(reg_fut.as_mut()).is_pending());
            assert_eq!(
                utp.request::<CommandUpiu>(ADMIN_SLOT).cdb[0],
                ScsiOpcode::TestUnitReady as u8
            );
            expire_deadline(&processor, ADMIN_SLOT);
            processor.handle_expired_slots().await;
            let err = reg_fut.await.err().expect("TUR timeout must fail register_logical_units");
            assert!(matches!(err, DriverError::Status(zx::Status::TIMED_OUT)));
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);
        }
    }

    #[fuchsia::test]
    async fn test_register_logical_units_skips_unsupported_device_types() {
        let (mmio_vmo, processor) = make_driver_processor();
        let mut utp = FakeUtp::new(&mmio_vmo, MMIO_SIZE, &processor);
        let hardware = thread::spawn(move || {
            // LUN 0: direct-access block device (0x00).
            answer_inquiry(&mut utp, 0, PERIPHERAL_DEVICE_TYPE_DIRECT_ACCESS);
            answer_tur(&mut utp, 0);
            // LUN 1: host-managed zoned block device (0x14); skipped without TEST UNIT READY.
            answer_inquiry(&mut utp, 1, PERIPHERAL_DEVICE_TYPE_HOST_MANAGED_ZONED);
            // LUN 2: qualifier 001b (not connected, 0x20); skipped per UFS 4.0 section 11.3.2.4.
            answer_inquiry(&mut utp, 2, 0x20 | PERIPHERAL_DEVICE_TYPE_DIRECT_ACCESS);
            // LUN 3: non-direct-access type (0x05) with non-zero peripheral qualifier; skipped.
            answer_inquiry(&mut utp, 3, 0x25);
            utp
        });
        let add_child_calls = Arc::new(AtomicUsize::new(0));
        let (parent_node, node_task) = spawn_fake_node(Some(Arc::clone(&add_child_calls)));
        // Give LUN 1 an invalid bLogicalBlockSize (0) to verify INQUIRY runs before geometry checks.
        let (mgr, units) = make_device_manager_and_units(&[(0, 12), (1, 0), (2, 12), (3, 12)]);
        let mut service_fs = ServiceFs::new();
        let registered = UfsDriver::register_logical_units(
            &mgr,
            &units,
            &processor,
            &parent_node,
            &mut service_fs,
        )
        .await
        .expect("direct-access LUNs should register while unsupported types are skipped");
        let luns: Vec<u8> = registered.iter().map(|entry| entry.lun).collect();
        assert_eq!(luns, vec![0]);
        assert_eq!(add_child_calls.load(Ordering::Acquire), 1);
        let utp = hardware.join().unwrap();
        assert_eq!(utp.doorbell(), 0);
        drop(registered);
        drop(parent_node);
        node_task.await;
    }

    #[fuchsia::test]
    async fn test_register_logical_units_fails_when_all_luns_unsupported() {
        let (mmio_vmo, processor) = make_driver_processor();
        let mut utp = FakeUtp::new(&mmio_vmo, MMIO_SIZE, &processor);
        let hardware = thread::spawn(move || {
            answer_inquiry(&mut utp, 0, PERIPHERAL_DEVICE_TYPE_HOST_MANAGED_ZONED);
            answer_inquiry(&mut utp, 1, 0x1e);
            utp
        });
        let add_child_calls = Arc::new(AtomicUsize::new(0));
        let (parent_node, node_task) = spawn_fake_node(Some(Arc::clone(&add_child_calls)));
        let (mgr, units) = make_device_manager_and_units(&[(0, 12), (1, 12)]);
        let mut service_fs = ServiceFs::new();
        let err = UfsDriver::register_logical_units(
            &mgr,
            &units,
            &processor,
            &parent_node,
            &mut service_fs,
        )
        .await
        .err()
        .expect("zero usable LUNs must fail registration");
        assert!(matches!(err, DriverError::Status(zx::Status::BAD_STATE)));
        assert_eq!(add_child_calls.load(Ordering::Acquire), 0);
        let utp = hardware.join().unwrap();
        assert_eq!(utp.doorbell(), 0);
        drop(parent_node);
        node_task.await;
    }

    #[fuchsia::test]
    async fn test_register_logical_units_skips_lun_on_non_timeout_inquiry_error() {
        let (mmio_vmo, processor) = make_driver_processor();
        let mut utp = FakeUtp::new(&mmio_vmo, MMIO_SIZE, &processor);
        let hardware = thread::spawn(move || {
            let slot = wait_for_any_doorbell(&utp);
            assert_eq!(slot, ADMIN_SLOT);
            let cmd: CommandUpiu = utp.request(slot);
            assert_eq!(cmd.header.lun, 0);
            assert_eq!(cmd.cdb[0], ScsiOpcode::Inquiry as u8);
            let mut resp = scsi_response(slot, 0);
            resp.header.response = 1;
            utp.complete(slot, resp.as_bytes(), OCS_SUCCESS);

            answer_inquiry(&mut utp, 1, PERIPHERAL_DEVICE_TYPE_DIRECT_ACCESS);
            answer_tur(&mut utp, 1);
            utp
        });
        let (parent_node, node_task) = spawn_fake_node(None);
        let (mgr, units) = make_device_manager_and_units(&[(0, 12), (1, 12)]);
        let mut service_fs = ServiceFs::new();
        let registered = UfsDriver::register_logical_units(
            &mgr,
            &units,
            &processor,
            &parent_node,
            &mut service_fs,
        )
        .await
        .expect("healthy sibling LUN should still register");
        let luns: Vec<u8> = registered.iter().map(|entry| entry.lun).collect();
        assert_eq!(luns, vec![1]);
        let utp = hardware.join().unwrap();
        assert_eq!(utp.doorbell(), 0);
        drop(registered);
        drop(parent_node);
        node_task.await;
    }

    #[fuchsia::test]
    async fn test_init_rpmb_admin_timeout_quarantine_and_late_reclaim() {
        #[derive(Clone, Copy)]
        enum RpmbTimeoutCase {
            ProbeTimeout,
            DescriptorTimeout,
            DescriptorLateReclaim,
        }

        for case in [
            RpmbTimeoutCase::ProbeTimeout,
            RpmbTimeoutCase::DescriptorTimeout,
            RpmbTimeoutCase::DescriptorLateReclaim,
        ] {
            let (vmo, processor) = make_driver_processor();
            processor.set_timeout(zx::MonotonicDuration::from_millis(5));

            let mut utp = FakeUtp::new(&vmo, MMIO_SIZE, &processor);
            let stalled_ringed = Arc::new(AtomicBool::new(false));
            let stalled_ringed_hw = Arc::clone(&stalled_ringed);
            let hardware = thread::spawn(move || {
                // Wait for `probe_rpmb_lun`'s `TEST UNIT READY` on `ADMIN_SLOT`.
                let slot = wait_for_any_doorbell(&utp);
                assert_eq!(slot, ADMIN_SLOT);
                let cmd: CommandUpiu = utp.request(slot);
                assert_eq!(cmd.header.lun, RPMB_LUN);
                assert_eq!(cmd.cdb[0], ScsiOpcode::TestUnitReady as u8);
                if matches!(case, RpmbTimeoutCase::ProbeTimeout) {
                    stalled_ringed_hw.store(true, Ordering::Release);
                    return utp;
                }
                utp.complete(slot, scsi_response(slot, 0).as_bytes(), OCS_SUCCESS);

                // Wait for `UfsRpmbServer::read_device_info`'s `RpmbUnitDescriptor` query on
                // `ADMIN_SLOT`, then leave it pending so it times out.
                assert!(utp.wait_for_doorbell(ADMIN_SLOT));
                stalled_ringed_hw.store(true, Ordering::Release);
                utp
            });

            let add_child_calls = Arc::new(AtomicUsize::new(0));
            let (parent_node, node_task) = spawn_fake_node(Some(Arc::clone(&add_child_calls)));
            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                None,
                (),
            );
            let power_guard = power.lock().await;
            let mut service_fs = ServiceFs::new();
            let mut init_fut = Box::pin(UfsDriver::init_rpmb(
                &parent_node,
                &mut service_fs,
                &power_guard,
                &processor,
            ));
            // Poll until the stalled admin command (`probe_rpmb_lun` or `read_device_info`)
            // rings `ADMIN_SLOT`.
            while !stalled_ringed.load(Ordering::Acquire) {
                assert!(poll!(init_fut.as_mut()).is_pending());
                fasync::Timer::new(zx::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert!(poll!(init_fut.as_mut()).is_pending());

            let mut utp = hardware.join().unwrap();
            expire_deadline(&processor, ADMIN_SLOT);
            processor.handle_expired_slots().await;
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);

            if matches!(case, RpmbTimeoutCase::DescriptorLateReclaim) {
                // The device completes the command late, before `init_rpmb` checks whether the
                // admin slot timed out.
                utp.clear_doorbell(ADMIN_SLOT);
                let (server, node) = init_fut.await.expect(
                    "a late completion before the admin-slot check must not fail init_rpmb",
                );
                assert!(server.is_some());
                assert!(node.is_some());
                assert!(!power_guard.is_admin_slot_timed_out());
                assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Free);
                assert_eq!(add_child_calls.load(Ordering::Acquire), 1);
                drop(node);
            } else {
                let err = init_fut.await.err().expect("RPMB admin timeout must fail init_rpmb");
                assert!(matches!(err, DriverError::Status(zx::Status::TIMED_OUT)));
                assert!(power_guard.is_admin_slot_timed_out());
                assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);
                assert_eq!(add_child_calls.load(Ordering::Acquire), 0);
            }

            drop(power_guard);
            drop(power);
            drop(parent_node);
            node_task.await;
        }
    }

    #[fuchsia::test]
    async fn test_dedicated_interrupt_worker_completes_io_and_stops() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let irq = zx::VirtualInterrupt::create_virtual().unwrap();
        let irq_trigger = irq.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

        let workers = spawn_interrupt_thread(irq, Arc::clone(&processor)).unwrap();

        let (completion, rx) = io_callback();
        let cdb = ScsiOpcode::build_test_unit_ready_cdb();
        processor.submit_io(0, cdb, None, completion);
        assert_eq!(utp.doorbell(), 1);

        // Complete the request without the fake's interrupt hook: the dedicated worker must pick
        // it up from the real (virtual) interrupt.
        utp.write_completion(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
        let mut is = InterruptStatusReg::from_raw(0);
        is.set_utp_transfer_request_completion_status(true);
        WritableRegister::write(&is, &mut utp.regs);
        irq_trigger.trigger(zx::BootInstant::get()).unwrap();

        assert_eq!(rx.await.unwrap().io_status(), Ok(()));
        workers.stop().await;
    }

    #[fuchsia::test]
    async fn test_interrupt_during_hibernate_sleep_parks_and_services_on_resume() {
        let bti = fake_bti::FakeBti::create().unwrap();
        let mmio_vmo = zx::Vmo::create(crate::testing::MMIO_SIZE as u64).unwrap();
        let phy_powered = Arc::new(AtomicBool::new(true));
        let mmio = crate::testing::fake_ufs::FakeMmio::new(&mmio_vmo, crate::testing::MMIO_SIZE)
            .with_power_domain(Arc::clone(&phy_powered));
        let controller = Arc::new(UfsController::new(mmio));
        let processor = Arc::new(TransferRequestProcessor::new(&bti, controller, false).unwrap());
        processor.init().unwrap();
        let mut utp = fake_utp(&mmio_vmo, &processor);

        let irq = zx::VirtualInterrupt::create_virtual().unwrap();
        let irq_trigger = irq.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let proc = fuchsia_runtime::process_self();
        let existing_koids: std::collections::HashSet<_> =
            proc.threads().unwrap().into_iter().collect();
        let workers = spawn_interrupt_thread(irq, Arc::clone(&processor)).unwrap();
        let mut interrupt_thread = None;
        assert!(
            wait_until(|| {
                if interrupt_thread.is_none() {
                    interrupt_thread = proc.threads().unwrap().into_iter().find_map(|koid| {
                        (!existing_koids.contains(&koid))
                            .then(|| {
                                proc.get_child(&koid, zx::Rights::SAME_RIGHTS)
                                    .ok()
                                    .filter(|th| th.get_name().is_ok_and(|n| n == "ufs-irq-0"))
                            })
                            .flatten()
                    });
                }
                interrupt_thread.as_ref().is_some_and(|th| {
                    th.info().is_ok_and(|i| {
                        i.state == zx::ThreadState::Blocked(zx::ThreadBlockType::Interrupt)
                    })
                })
            }),
            "interrupt thread did not enter interrupt.wait()"
        );
        let interrupt_thread = interrupt_thread.unwrap();

        let (completion, rx) = io_callback();
        processor.submit_io(0, ScsiOpcode::build_test_unit_ready_cdb(), None, completion);
        assert_eq!(utp.doorbell(), 1);

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            None,
            (),
        );
        let mut guard = power.lock().await;

        // Simulate HibernateSleep blocking MMIO while a completion interrupt arrives concurrently.
        guard.block_register_access();
        phy_powered.store(false, Ordering::Release);

        utp.write_completion(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
        let mut is = InterruptStatusReg::from_raw(0);
        is.set_utp_transfer_request_completion_status(true);
        WritableRegister::write(&is, &mut utp.regs);
        irq_trigger.trigger(zx::BootInstant::get()).unwrap();

        assert!(
            wait_until(|| {
                interrupt_thread
                    .info()
                    .is_ok_and(|i| i.state == zx::ThreadState::Blocked(zx::ThreadBlockType::Futex))
            }),
            "interrupt thread did not park on InterruptGate while registers are unreachable"
        );
        assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        assert!(InterruptStatusReg::read(&utp.regs).utp_transfer_request_completion_status());

        // Waking from HibernateSleep must unpark the worker and deliver the pending completion
        // without needing a second interrupt trigger.
        phy_powered.store(true, Ordering::Release);
        guard.allow_register_access();
        assert_eq!(rx.await.unwrap().io_status(), Ok(()));
        assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        workers.stop().await;
    }

    #[fuchsia::test]
    async fn test_stop_drains_inflight_write_before_quiesce() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let irq = zx::VirtualInterrupt::create_virtual().unwrap();
        let irq_trigger = irq.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let workers = spawn_interrupt_thread(irq, Arc::clone(&processor)).unwrap();

        let data_vmo = Arc::new(zx::Vmo::create(PAGE_SIZE).unwrap());
        let (completion, rx) = io_callback();
        let cdb = ScsiOpcode::build_write_10_cdb(0, 1);
        processor.submit_io(
            0,
            cdb,
            Some(DataTransfer::write(Arc::clone(&data_vmo), 0, PAGE_SIZE as u32)),
            completion,
        );
        assert_eq!(processor.busy_slot_count(), 1);
        assert!(slot_pinned(&processor, 0));

        // Step 2 of stop(): close new submissions while in-flight completions remain active.
        processor.close_submissions();
        let (late_completion, late_rx) = io_callback();
        processor.submit_io(0, ScsiOpcode::build_test_unit_ready_cdb(), None, late_completion);
        assert_eq!(late_rx.await.unwrap().io_status(), Err(zx::Status::IO));

        // Complete the in-flight write on the dedicated IRQ worker while drain_inflight awaits.
        let hardware = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            utp.write_completion(0, scsi_response(0, 0).as_bytes(), OCS_SUCCESS);
            let mut is = InterruptStatusReg::from_raw(0);
            is.set_utp_transfer_request_completion_status(true);
            WritableRegister::write(&is, &mut utp.regs);
            irq_trigger.trigger(zx::BootInstant::get()).unwrap();
            utp
        });

        assert_eq!(processor.drain_inflight(COMMAND_TIMEOUT).await, Ok(()));
        let _utp = hardware.join().unwrap();
        assert_eq!(rx.await.unwrap().io_status(), Ok(()));
        assert_eq!(processor.busy_slot_count(), 0);
        assert!(!slot_pinned(&processor, 0));

        let power = crate::testing::test_power(&processor);
        let mut guard = power.lock().await;
        assert_eq!(guard.quiesce().await, Ok(()));
        workers.stop().await;
    }

    #[fuchsia::test]
    async fn test_close_for_stop_waits_for_suspend_then_fails_parked_clients() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);

        // The fake hardware holds the first suspend command until teardown is waiting.
        let (suspend_started_tx, suspend_started_rx) = oneshot::channel();
        let (finish_suspend_tx, finish_suspend_rx) = sync_mpsc::channel();
        let hardware = thread::spawn(move || {
            assert!(utp.wait_for_doorbell(ADMIN_SLOT), "suspend did not start");
            suspend_started_tx.send(()).unwrap();
            finish_suspend_rx.recv().unwrap();
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::PowerDown);
        });

        let scope = fasync::Scope::new();
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), None, ()));
        let worker = PowerWorker::spawn(
            &scope,
            PowerWorkerParams {
                power: Arc::clone(&power),
                link_idle_timeout: LINK_IDLE_TIMEOUT,
                runtime_sleep_timeout: RUNTIME_SLEEP_TIMEOUT,
            },
        );
        let mut suspend_fut = pin!(worker.suspend());
        assert!(futures::poll!(suspend_fut.as_mut()).is_pending());
        suspend_started_rx.await.unwrap();

        // A block client parks on client IO admission when suspend pauses it.
        let (completion, rx) = io_callback();
        let submitter = {
            let processor = Arc::clone(&processor);
            thread::spawn(move || {
                processor.submit_io(0, ScsiOpcode::build_test_unit_ready_cdb(), None, completion);
            })
        };
        assert!(wait_async(|| processor.requests().blocked_on_admission() == 1).await);

        // Teardown waits for the suspend and leaves submissions open, so the suspend's remaining
        // commands still run.
        let mut close_fut = pin!(UfsDriver::close_for_stop(Some(&worker), &power));
        assert!(futures::poll!(close_fut.as_mut()).is_pending());
        assert!(!processor.request_list().lock().is_closing());
        finish_suspend_tx.send(()).unwrap();
        assert_eq!(suspend_fut.await, Ok(()));
        hardware.join().unwrap();

        let guard = close_fut.await;
        let state = guard.power();
        assert_eq!(state.mode, PowerState::PowerDown);
        assert!(!state.needs_reset);
        // Closing submissions fails the parked client instead of leaving it waiting.
        assert_eq!(rx.await.unwrap().io_status(), Err(zx::Status::IO));
        submitter.join().unwrap();

        // The power worker has shut down, so no later transition can run.
        assert_eq!(worker.resume().await, Err(zx::Status::IO));
        let mut guard = guard;
        assert_eq!(guard.quiesce().await, Ok(()));
        drop(guard);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_close_for_stop_abandons_suspend_drain_when_data_slot_is_stuck() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let mut hce = HostControllerEnableReg::from_raw(0);
        hce.set_host_controller_enable(true);
        WritableRegister::write(&hce, &mut utp.regs);

        // Submit a data write on slot 0 and leave it incomplete so system suspend blocks in the
        // in-flight drain.
        let data_vmo = Arc::new(zx::Vmo::create(PAGE_SIZE).unwrap());
        let (completion, rx) = io_callback();
        processor.submit_io(
            0,
            ScsiOpcode::build_write_10_cdb(0, 1),
            Some(DataTransfer::write(data_vmo, 0, PAGE_SIZE as u32)),
            completion,
        );
        assert!(slot_pinned(&processor, 0));

        let scope = fasync::Scope::new();
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = true;
        let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), None, ()));
        let worker = PowerWorker::spawn(
            &scope,
            PowerWorkerParams {
                power: Arc::clone(&power),
                link_idle_timeout: LINK_IDLE_TIMEOUT,
                runtime_sleep_timeout: RUNTIME_SLEEP_TIMEOUT,
            },
        );

        let mut suspend_fut = pin!(worker.suspend());
        assert!(futures::poll!(suspend_fut.as_mut()).is_pending());
        assert!(wait_async(|| processor.requests().power().admission == Admission::Wait).await);
        assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Free);

        // Park a second client on admission while suspend drains; aborting the drain on teardown
        // must keep admission closed until `close_submissions()` fails it with `IoError`.
        let mut parked_txn = pin!(processor.begin_client_transaction());
        assert!(futures::poll!(parked_txn.as_mut()).is_pending());

        // Teardown must abandon the unbounded suspend drain rather than hanging in
        // `close_for_stop()`, leaving hardware untouched so `quiesce()` can reclaim the slot.
        let close_res = select! {
            guard = UfsDriver::close_for_stop(Some(&worker), &power).fuse() => Some(guard),
            () = fasync::Timer::new(zx::MonotonicInstant::after(
                zx::MonotonicDuration::from_seconds(10),
            ))
            .fuse() => None,
        };
        let Some(mut guard) = close_res else {
            scope.cancel().await;
            panic!("close_for_stop hung while system suspend waited on a stuck slot");
        };
        assert_eq!(suspend_fut.await, Err(zx::Status::IO));
        assert!(matches!(parked_txn.await, Err(UfsError::IoError)));
        assert_eq!(guard.power().mode, PowerState::Active);
        assert_eq!(guard.power().admission, Admission::Wait);
        assert!(!guard.arm_demand_wake());
        assert!(!guard.power().needs_reset);
        assert!(processor.request_list().lock().is_closing());
        assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Free);
        assert!(slot_pinned(&processor, 0));

        assert_eq!(guard.quiesce().await, Ok(()));
        assert!(!HostControllerEnableReg::read(&utp.regs).host_controller_enable());
        assert!(!slot_pinned(&processor, 0));
        assert_eq!(rx.await.unwrap().io_status(), Err(zx::Status::IO));

        drop(guard);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_stop_quiesce_aborts_unresponsive_inflight_slot() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let mut hce = HostControllerEnableReg::from_raw(0);
        hce.set_host_controller_enable(true);
        WritableRegister::write(&hce, &mut utp.regs);

        let data_vmo = Arc::new(zx::Vmo::create(PAGE_SIZE).unwrap());
        let (completion, rx) = io_callback();
        processor.submit_io(
            0,
            ScsiOpcode::build_write_10_cdb(0, 1),
            Some(DataTransfer::write(data_vmo, 0, PAGE_SIZE as u32)),
            completion,
        );
        assert!(slot_pinned(&processor, 0));

        processor.close_submissions();
        assert_eq!(
            processor.drain_inflight(zx::MonotonicDuration::from_millis(5)).await,
            Err(UfsError::Timeout)
        );
        // DMA buffer remains pinned until HCE=0 quiesce disables DMA.
        assert!(slot_pinned(&processor, 0));

        let power = crate::testing::test_power(&processor);
        let mut guard = power.lock().await;
        assert_eq!(guard.quiesce().await, Ok(()));
        assert!(!HostControllerEnableReg::read(&utp.regs).host_controller_enable());
        assert!(!slot_pinned(&processor, 0));
        assert_eq!(rx.await.unwrap().io_status(), Err(zx::Status::IO));
        assert_eq!(processor.io_stats().write_errors.load(Ordering::Relaxed), 0);
    }

    #[fuchsia::test]
    async fn test_ufshci_stream_forwards_dme_and_fails_when_powered_off() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut uic_regs = uic_hardware(&mmio_vmo, HCS_ACTIVE_LINK);
        let (ufshci_proxy, ufshci_stream) = create_proxy_and_stream::<fufs_phy::UfshciMarker>();
        let controller = Arc::clone(processor.controller());
        let stream_task = fasync::Task::spawn(async move {
            handle_ufshci_stream(ufshci_stream, controller).await.unwrap();
        });

        let hardware = thread::spawn(move || {
            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeGet as u32),
                "DME_GET not forwarded"
            );
            complete_uic_command(&mut uic_regs, 0, 0x1234_5678, |_| {});

            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeSet as u32),
                "DME_SET not forwarded"
            );
            complete_uic_command(&mut uic_regs, 0, 0, |_| {});

            assert!(
                wait_until(|| uic_opcode(&uic_regs) == UicCommandOpcode::DmeGet as u32),
                "failing DME_GET not forwarded"
            );
            complete_uic_command(&mut uic_regs, 1, 0, |_| {});
        });

        assert_eq!(ufshci_proxy.dme_get(0x1571, 0).await.unwrap(), Ok(0x1234_5678));
        assert_eq!(ufshci_proxy.dme_set(0x1568, 0, 2).await.unwrap(), Ok(()));
        assert_eq!(ufshci_proxy.dme_get(0x1571, 0).await.unwrap(), Err(zx::Status::IO.into_raw()));
        hardware.join().unwrap();

        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            None,
            (),
        );
        let mut guard = power.lock().await;
        guard.block_register_access();
        assert_eq!(
            ufshci_proxy.dme_get(0x1571, 0).await.unwrap(),
            Err(zx::Status::BAD_STATE.into_raw())
        );
        guard.allow_register_access();

        guard.power_off_after(|_| {});
        assert_eq!(
            ufshci_proxy.dme_get(0x1571, 0).await.unwrap(),
            Err(zx::Status::BAD_STATE.into_raw())
        );
        assert_eq!(
            ufshci_proxy.dme_set(0x1568, 0, 2).await.unwrap(),
            Err(zx::Status::BAD_STATE.into_raw())
        );

        drop(ufshci_proxy);
        stream_task.await;
    }

    #[fuchsia::test]
    async fn test_inflight_dme_fails_with_bad_state_when_unreachable() {
        let bti = fake_bti::FakeBti::create().unwrap();
        let phy_powered = Arc::new(AtomicBool::new(true));
        let mmio_vmo = zx::Vmo::create(crate::testing::MMIO_SIZE as u64).unwrap();
        let mmio = crate::testing::fake_ufs::FakeMmio::new(&mmio_vmo, crate::testing::MMIO_SIZE)
            .with_power_domain(Arc::clone(&phy_powered));
        let controller = Arc::new(UfsController::new(mmio));
        let processor =
            Arc::new(TransferRequestProcessor::new(&bti, Arc::clone(&controller), false).unwrap());
        let power =
            PowerControl::new(DeviceManager::new(HostQuirks::default()), processor, None, ());
        let mut guard = power.lock().await;
        let _uic_regs = uic_hardware(&mmio_vmo, HCS_ACTIVE_LINK);
        let (ufshci_proxy, ufshci_stream) = create_proxy_and_stream::<fufs_phy::UfshciMarker>();
        let stream_controller = Arc::clone(&controller);
        let stream_task = fasync::Task::spawn(async move {
            handle_ufshci_stream(ufshci_stream, stream_controller).await.unwrap();
        });

        let mut dme_fut = pin!(ufshci_proxy.dme_get(0x1571, 0));
        assert!(futures::poll!(dme_fut.as_mut()).is_pending());
        assert!(
            wait_async(|| controller.uic_busy()).await,
            "DME_GET did not claim uic_busy before completion"
        );

        guard.mark_unreachable_unquiesced();
        phy_powered.store(false, Ordering::Release);
        assert_eq!(dme_fut.await.unwrap(), Err(zx::Status::BAD_STATE.into_raw()));
        assert_eq!(controller.with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
        assert!(!controller.uic_busy());

        drop(ufshci_proxy);
        stream_task.await;
    }

    #[fuchsia::test]
    fn test_apply_timeout_config_updates_processor_and_preserves_default_on_zero() {
        let (_mmio_vmo, processor) = create_test_processor();
        assert_eq!(processor.command_timeout(), COMMAND_TIMEOUT);

        let custom = ControllerConfig { command_timeout_sec: 15, ..ControllerConfig::default() };
        UfsDriver::apply_timeout_config(&processor, &custom);
        let fifteen_sec = zx::MonotonicDuration::from_seconds(15);
        assert_eq!(processor.command_timeout(), fifteen_sec);

        // A zero `command_timeout_sec` preserves the existing timeout rather than arming a 0s
        // deadline.
        let zero_sec = ControllerConfig { command_timeout_sec: 0, ..custom };
        UfsDriver::apply_timeout_config(&processor, &zero_sec);
        assert_eq!(processor.command_timeout(), fifteen_sec);
    }

    #[fuchsia::test]
    async fn test_enable_inline_crypto_and_phy_member_probe() {
        enum FakePhyService {
            Phy(fufs_phy::UfsPhyRequestStream),
            InlineCrypto(finlineencryption::ControllerRequestStream),
        }

        async fn run_case(with_inline_crypto_member: bool) {
            let (mmio_vmo, processor) = create_test_processor();
            let controller = processor.controller();
            let power = Arc::new(crate::testing::test_power(&processor));
            power.lock().await.reset_and_enable().await.unwrap();
            // Leave `CAP.CS == 0` and `CCAP == 0` so probing must gate the `CCAP == 0` fallback.
            assert_eq!(
                controller.with_mmio(|m| crate::registers::CryptoCapabilityReg::read(m).0),
                0
            );
            assert!(
                !controller.with_mmio(|m| CapabilityReg::read(m).crypto_support()),
                "CAP.CS should start at 0"
            );

            let (dir_client, dir_server) = create_endpoints::<fio::DirectoryMarker>();
            let crypto_connects = Arc::new(AtomicUsize::new(0));
            let crypto_connects_srv = Arc::clone(&crypto_connects);
            let mut incoming_fs = ServiceFs::new();
            {
                let mut svc = incoming_fs.dir("svc");
                let mut phy_svc = svc.dir(fufs_phy::ServiceMarker::SERVICE_NAME);
                let mut instance = phy_svc.dir(PHY_INSTANCE);
                instance.add_fidl_service_at("phy", FakePhyService::Phy);
                if with_inline_crypto_member {
                    instance.add_fidl_service_at("inline_crypto", FakePhyService::InlineCrypto);
                }
            }
            incoming_fs.serve_connection(dir_server).unwrap();
            let incoming_scope = fasync::Scope::new();
            incoming_scope.spawn(async move {
                incoming_fs
                    .for_each_concurrent(None, move |req| {
                        let crypto_connects = Arc::clone(&crypto_connects_srv);
                        async move {
                            match req {
                                FakePhyService::Phy(_stream) => {}
                                FakePhyService::InlineCrypto(mut stream) => {
                                    crypto_connects.fetch_add(1, Ordering::AcqRel);
                                    while let Some(Ok(req)) = stream.next().await {
                                        match req {
                                            finlineencryption::ControllerRequest::GetProperties {
                                                responder,
                                            } => {
                                                let props =
                                                    finlineencryption::ControllerProperties {
                                                        supports_restore_keys: Some(true),
                                                        ..Default::default()
                                                    };
                                                let _ = responder.send(&props);
                                            }
                                            finlineencryption::ControllerRequest::ProgramKeySlot {
                                                responder,
                                                ..
                                            } => {
                                                let _ = responder.send(Ok(0));
                                            }
                                            finlineencryption::ControllerRequest::EvictKeySlot {
                                                responder,
                                                ..
                                            } => {
                                                let _ = responder.send(Ok(()));
                                            }
                                            other => {
                                                panic!("Unexpected Controller request: {other:?}");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    })
                    .await;
            });

            let incoming = Incoming::from(dir_client);
            let phy_service =
                incoming.service::<fufs_phy::ServiceProxy>().instance(PHY_INSTANCE).connect().ok();
            assert!(phy_service.is_some());

            let probed =
                UfsDriver::connect_phy_inline_crypto(&incoming, phy_service.as_ref()).await;
            let active_proxy =
                UfsDriver::enable_inline_crypto(controller, probed, HostQuirks::for_pdev()).await;

            let unit = UnitDescriptor { logical_block_count: U64::new(16), ..Default::default() };
            let block_server = UfsBlockDevice::new(
                0,
                PAGE_SIZE as u32,
                &unit,
                UfsBlockDevice::<FakeMmio>::device_flags(&unit),
                Arc::clone(&processor),
            )
            .into_server();
            let inline_crypto_server = active_proxy.as_ref().map(|proxy| {
                Arc::new(UfsInlineCryptoServer::new(
                    0,
                    Arc::clone(&block_server),
                    proxy.clone(),
                    Arc::clone(&power),
                ))
            });

            let (dev_proxy, dev_stream) =
                create_proxy_and_stream::<finlineencryption::DeviceMarker>();
            let serve_task = fasync::Task::local(async move {
                serve_inline_encryption_request(inline_crypto_server.as_ref(), dev_stream).await;
            });

            let hce = controller.with_mmio(|mmio| HostControllerEnableReg::read(mmio));
            if with_inline_crypto_member {
                assert!(active_proxy.is_some());
                assert!(controller.is_crypto_enabled());
                assert!(hce.crypto_general_enable());
                let token = dev_proxy.program_key(&[0x42u8; 64], 4096).await.unwrap().unwrap();
                assert!(token.basic_info().is_ok());
                // The `PROTOCOL_NODE` probe must not open a second backend connection.
                assert_eq!(crypto_connects.load(Ordering::Acquire), 1);
            } else {
                assert!(active_proxy.is_none());
                assert!(!controller.is_crypto_enabled());
                assert!(!hce.crypto_general_enable());
                let err = dev_proxy.program_key(&[0x42u8; 64], 4096).await.unwrap_err();
                assert!(
                    matches!(
                        err,
                        fidl::Error::ClientChannelClosed { ref epitaph, .. }
                            if Result::<(), zx::Status>::from(epitaph).err()
                                == Some(zx::Status::NOT_FOUND)
                    ),
                    "expected NOT_FOUND when inline_crypto member is absent, got {err:?}"
                );
                assert_eq!(crypto_connects.load(Ordering::Acquire), 0);
            }

            drop(dev_proxy);
            serve_task.await;
            drop(active_proxy);
            drop(phy_service);
            drop(incoming);
            incoming_scope.cancel().await;
            let _ = mmio_vmo;
        }

        run_case(false).await;
        run_case(true).await;

        // QEMU skips inline crypto even if a backend proxy is provided.
        let (_mmio_vmo, processor) = create_test_processor();
        let controller = processor.controller();
        crate::testing::test_power(&processor).lock().await.reset_and_enable().await.unwrap();
        let (open_proxy, _server_end) = create_proxy::<finlineencryption::ControllerMarker>();
        let qemu_quirks = HostQuirks { qemu: true, ..Default::default() };
        let qemu_proxy =
            UfsDriver::enable_inline_crypto(controller, Some(open_proxy), qemu_quirks).await;
        assert!(qemu_proxy.is_none());
        assert!(!controller.is_crypto_enabled());
    }

    #[fuchsia::test]
    async fn test_enable_inline_crypto_requires_supports_restore_keys() {
        // 1. A backend that closes on `GetProperties` leaves `HCE.CGEN = 0` and exports no
        //    `Device` service (`NOT_FOUND`).
        {
            let (_mmio_vmo, processor) = create_test_processor();
            let controller = processor.controller();
            let power = Arc::new(crate::testing::test_power(&processor));
            power.lock().await.reset_and_enable().await.unwrap();

            let (proxy, mut stream) =
                create_proxy_and_stream::<finlineencryption::ControllerMarker>();
            let backend = fasync::Task::local(async move {
                if let Some(Ok(finlineencryption::ControllerRequest::GetProperties { responder })) =
                    stream.next().await
                {
                    drop(responder);
                }
            });

            let active_proxy =
                UfsDriver::enable_inline_crypto(controller, Some(proxy), HostQuirks::for_pdev())
                    .await;
            backend.await;
            assert!(active_proxy.is_none());
            assert!(!controller.is_crypto_enabled());
            assert!(
                !controller
                    .with_mmio(|mmio| HostControllerEnableReg::read(mmio).crypto_general_enable())
            );

            let unit = UnitDescriptor { logical_block_count: U64::new(16), ..Default::default() };
            let block_server = UfsBlockDevice::new(
                0,
                4096,
                &unit,
                fblock::DeviceFlag::empty(),
                Arc::clone(&processor),
            )
            .into_server();
            let inline_crypto = active_proxy.map(|proxy| {
                Arc::new(UfsInlineCryptoServer::new(0, block_server, proxy, Arc::clone(&power)))
            });
            let (dev_proxy, dev_stream) =
                create_proxy_and_stream::<finlineencryption::DeviceMarker>();
            let serve_task = fasync::Task::local(async move {
                serve_inline_encryption_request(inline_crypto.as_ref(), dev_stream).await;
            });
            let err = dev_proxy.program_key(&[0x42u8; 64], 4096).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    fidl::Error::ClientChannelClosed { ref epitaph, .. }
                        if Result::<(), zx::Status>::from(epitaph).err()
                            == Some(zx::Status::NOT_FOUND)
                ),
                "expected NOT_FOUND when backend closes on GetProperties, got {err:?}"
            );
            drop(dev_proxy);
            serve_task.await;
        }

        // 2. A malformed FIDL reply on `GetProperties` (even without closing the channel) poisons
        //    the Rust FIDL client, so the driver drops the proxy and leaves `HCE.CGEN = 0`.
        {
            let (_mmio_vmo, processor) = create_test_processor();
            let controller = processor.controller();
            crate::testing::test_power(&processor).lock().await.reset_and_enable().await.unwrap();

            let (proxy, server_end) = create_proxy::<finlineencryption::ControllerMarker>();
            let channel = server_end.into_channel();
            let backend = fasync::Task::local(async move {
                fasync::OnSignals::new(&channel, zx::Signals::CHANNEL_READABLE).await.unwrap();
                let mut buf = zx::MessageBuf::new();
                channel.read(&mut buf).unwrap();
                let req = buf.bytes();
                assert!(req.len() >= 16);
                // Reply with the same txid and an invalid FIDL magic byte without closing.
                let mut bad_reply = [0u8; 16];
                bad_reply[..4].copy_from_slice(&req[..4]);
                bad_reply[7] = 0xFF;
                channel.write(&bad_reply, &mut []).unwrap();
                channel
            });

            let active_proxy =
                UfsDriver::enable_inline_crypto(controller, Some(proxy), HostQuirks::for_pdev())
                    .await;
            let _channel = backend.await;
            assert!(active_proxy.is_none());
            assert!(!controller.is_crypto_enabled());
            assert!(
                !controller
                    .with_mmio(|mmio| HostControllerEnableReg::read(mmio).crypto_general_enable())
            );
        }

        // 3. `GetProperties` enables `HCE.CGEN = 1` only when `supports_restore_keys == Some(true)`
        //    and leaves inline crypto disabled for `Some(false)` and `None`.
        for supports_restore_keys in [None, Some(false), Some(true)] {
            let (_mmio_vmo, processor) = create_test_processor();
            let controller = processor.controller();
            crate::testing::test_power(&processor).lock().await.reset_and_enable().await.unwrap();

            let (proxy, mut stream) =
                create_proxy_and_stream::<finlineencryption::ControllerMarker>();
            let server = fasync::Task::local(async move {
                if let Some(Ok(finlineencryption::ControllerRequest::GetProperties { responder })) =
                    stream.next().await
                {
                    let props = finlineencryption::ControllerProperties {
                        supports_restore_keys,
                        ..Default::default()
                    };
                    responder.send(&props).unwrap();
                }
            });
            let active_proxy =
                UfsDriver::enable_inline_crypto(controller, Some(proxy), HostQuirks::for_pdev())
                    .await;
            let expected_enabled = supports_restore_keys == Some(true);
            assert_eq!(active_proxy.is_some(), expected_enabled);
            assert_eq!(controller.is_crypto_enabled(), expected_enabled);
            assert_eq!(
                controller
                    .with_mmio(|mmio| HostControllerEnableReg::read(mmio).crypto_general_enable()),
                expected_enabled
            );
            drop(active_proxy);
            server.await;
        }
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_wakes_phy_before_hce_touch() {
        use crate::power::tests::{FakeBringUpLink, spawn_bring_up_hardware};
        use std::sync::atomic::AtomicUsize;
        let phy_powered = Arc::new(AtomicBool::new(false));
        let (mmio_vmo, processor) = create_unstarted_test_processor(Some(Arc::clone(&phy_powered)));
        let controller = Arc::clone(processor.controller());
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let uic_regs = uic_hardware(&mmio_vmo, hcs);
        let phy_powered_for_server = Arc::clone(&phy_powered);
        let phy_events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let phy_events_for_server = Arc::clone(&phy_events);
        let init_calls = Arc::new(AtomicUsize::new(0));
        let init_calls_for_server = Arc::clone(&init_calls);

        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_task = fasync::Task::local(async move {
            while let Some(Ok(request)) = phy_stream.next().await {
                match request {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        let is_active = state == fufs_phy::PowerState::Active;
                        phy_powered_for_server.store(is_active, Ordering::Release);
                        phy_events_for_server.lock().push("set_active");
                        responder.send(Ok(())).unwrap();
                    }
                    fufs_phy::UfsPhyRequest::Init { responder, .. } => {
                        init_calls_for_server.fetch_add(1, Ordering::AcqRel);
                        phy_events_for_server.lock().push("init");
                        if phy_powered_for_server.load(Ordering::Acquire) {
                            responder.send(Ok(())).unwrap();
                        } else {
                            responder.send(Err(zx::Status::BAD_STATE.into_raw())).unwrap();
                        }
                    }
                    fufs_phy::UfsPhyRequest::PrePowerModeChange { responder, .. } => {
                        phy_events_for_server.lock().push("pre_power_mode_change");
                        responder.send(Ok(())).unwrap();
                    }
                    other => panic!("Unexpected UfsPhy request {other:?}"),
                }
            }
        });

        let utp = fake_utp(&mmio_vmo, &processor);
        let done = Arc::new(AtomicBool::new(false));
        let hw = spawn_bring_up_hardware(
            utp,
            uic_regs,
            [FakeBringUpLink::healthy(); 2],
            Arc::clone(&init_calls),
            Arc::clone(&done),
        );

        let scope = fasync::Scope::new();
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            Some(phy_proxy.clone()),
            PlatformPower::new(
                Arc::clone(&controller),
                Bus::Pdev { interconnect_path: None },
                Some(phy_proxy),
                scope.to_handle(),
            ),
        );
        let mut guard = power.lock().await;
        guard.mark_off();
        let units = guard
            .bring_up_initial()
            .await
            .expect("bring_up_initial must wake PHY before touching HCE or Init");
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].lun, 0);
        done.store(true, Ordering::Release);
        let trace = hw.join().unwrap();
        assert_eq!(controller.with_mmio(|m| m.unpowered_accesses()), 0);
        assert_eq!(&*phy_events.lock(), &["set_active", "init", "pre_power_mode_change"]);
        assert!(!guard.quirks.increment_host_pa_tactivate);
        assert_eq!(trace.link_startups, 1);
        assert_eq!(trace.command_attempts, vec![0]);

        drop(guard);
        drop(power);
        scope.cancel().await;
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_detects_hcmid_host_quirk() {
        use crate::power::tests::{FakeBringUpLink, spawn_bring_up_hardware};
        use std::sync::atomic::AtomicUsize;

        let (mmio_vmo, processor) = create_unstarted_test_processor(None);
        let controller = Arc::clone(processor.controller());
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
        uic_regs.store32(
            HostControllerIdentificationReg::OFFSET,
            u32::from(crate::constants::GOOGLE_UFSHCI_MANUFACTURER_ID),
        );
        let utp = fake_utp(&mmio_vmo, &processor);
        let done = Arc::new(AtomicBool::new(false));
        let hw = spawn_bring_up_hardware(
            utp,
            uic_regs,
            [FakeBringUpLink::healthy(); 2],
            Arc::new(AtomicUsize::new(1)),
            Arc::clone(&done),
        );

        let scope = fasync::Scope::new();
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::for_pdev()),
            Arc::clone(&processor),
            None,
            PlatformPower::new(
                Arc::clone(&controller),
                Bus::Pdev { interconnect_path: None },
                None,
                scope.to_handle(),
            ),
        );
        let mut guard = power.lock().await;
        guard.mark_off();
        assert!(!guard.quirks.increment_host_pa_tactivate);
        let units = guard.bring_up_initial().await.expect("bring_up_initial should succeed");
        assert_eq!(units.len(), 1);
        done.store(true, Ordering::Release);
        let _trace = hw.join().unwrap();
        assert!(guard.quirks.increment_host_pa_tactivate);

        drop(guard);
        drop(power);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_bump_host_tactivate_config_bring_up_and_restore() {
        use crate::constants::{GOOGLE_UFSHCI_MANUFACTURER_ID, PA_TACTIVATE};
        use crate::power::tests::{FakeBringUpLink, spawn_bring_up_hardware};
        use std::sync::atomic::AtomicUsize;

        const SYNOPSYS_DEFAULT_HCMID: u16 = 0x05e6;
        // `spawn_bring_up_hardware` reports reset-default `PA_TACTIVATE == 2`.
        for (hcmid, bump_host_tactivate, expected_quirk, expected_writes, expected_inspect) in [
            (SYNOPSYS_DEFAULT_HCMID, false, false, vec![], 2u64),
            (SYNOPSYS_DEFAULT_HCMID, true, true, vec![3, 3], 3u64),
            (GOOGLE_UFSHCI_MANUFACTURER_ID, true, true, vec![3, 3], 3u64),
        ] {
            let (mmio_vmo, processor) = create_unstarted_test_processor(None);
            let controller = Arc::clone(processor.controller());
            let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
            let mut uic_regs = uic_hardware(&mmio_vmo, hcs);
            uic_regs.store32(HostControllerIdentificationReg::OFFSET, u32::from(hcmid));
            let utp = fake_utp(&mmio_vmo, &processor);
            let done = Arc::new(AtomicBool::new(false));
            let hw = spawn_bring_up_hardware(
                utp,
                uic_regs,
                [FakeBringUpLink::healthy(); 2],
                Arc::new(AtomicUsize::new(1)),
                Arc::clone(&done),
            );

            let inspector = Inspector::default();
            let ufs_node = inspector.root().create_child("ufs");
            let mut manager = DeviceManager::new(
                HostQuirks::for_pdev().with_bump_host_tactivate(bump_host_tactivate),
            );
            manager.init_inspect(&ufs_node);
            let scope = fasync::Scope::new();
            let power = PowerControl::new(
                manager,
                Arc::clone(&processor),
                None,
                PlatformPower::new(
                    Arc::clone(&controller),
                    Bus::Pdev { interconnect_path: None },
                    None,
                    scope.to_handle(),
                ),
            );
            let mut guard = power.lock().await;
            guard.mark_off();
            assert_eq!(guard.bring_up_initial().await.map(|u| u.len()), Ok(1));
            assert_eq!(guard.quirks.increment_host_pa_tactivate, expected_quirk);

            // Simulate `PowerDown` resume after link reset restoring volatile UniPro defaults.
            assert_eq!(guard.restore_config().await, Ok(()));
            assert_eq!(guard.quirks.increment_host_pa_tactivate, expected_quirk);

            done.store(true, Ordering::Release);
            let trace = hw.join().unwrap();
            let tactivate_writes: Vec<u32> = trace
                .attempt_cmds
                .iter()
                .filter_map(|&(_, opcode, attr, arg3)| {
                    (opcode == UicCommandOpcode::DmeSet as u32 && attr == PA_TACTIVATE)
                        .then_some(arg3)
                })
                .collect();
            assert_eq!(
                tactivate_writes, expected_writes,
                "hcmid={hcmid:#06x} bump_host_tactivate={bump_host_tactivate}"
            );
            inspector.root().record(ufs_node);
            diagnostics_assertions::assert_data_tree!(inspector, root: contains {
                ufs: contains {
                    controller: contains {
                        unipro: contains {
                            host_t_activate: expected_inspect,
                        },
                    },
                },
            });

            drop(guard);
            drop(power);
            scope.cancel().await;
        }
    }

    /// Spawns a local fake `UfsPhy` server that replies `Ok(())` to `SetPowerState` and
    /// `PrePowerModeChange` and delegates each `Init` call index (`0, 1, ...`) to `on_init`:
    /// `Some(res)` sends `res`, while `None` closes the channel without replying.
    fn fake_phy_with_init(
        mut on_init: impl FnMut(usize) -> Option<Result<(), zx::Status>> + 'static,
    ) -> (fufs_phy::UfsPhyProxy, Arc<std::sync::atomic::AtomicUsize>, fasync::Task<()>) {
        use std::sync::atomic::AtomicUsize;

        let init_calls = Arc::new(AtomicUsize::new(0));
        let init_calls_srv = Arc::clone(&init_calls);
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_task = fasync::Task::local(async move {
            while let Some(Ok(request)) = phy_stream.next().await {
                match request {
                    fufs_phy::UfsPhyRequest::SetPowerState { responder, .. } => {
                        let _ = responder.send(Ok(()));
                    }
                    fufs_phy::UfsPhyRequest::PrePowerModeChange { responder, .. } => {
                        let _ = responder.send(Ok(()));
                    }
                    fufs_phy::UfsPhyRequest::Init { responder, .. } => {
                        let call = init_calls_srv.fetch_add(1, Ordering::AcqRel);
                        match on_init(call) {
                            Some(res) => {
                                let _ = responder.send(res.map_err(zx::Status::into_raw));
                            }
                            None => {
                                drop(responder);
                                break;
                            }
                        }
                    }
                    other => panic!("Unexpected UfsPhy request {other:?}"),
                }
            }
        });
        (phy_proxy, init_calls, phy_task)
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_retries_once_on_phy_init_failure() {
        use crate::power::tests::{FakeBringUpLink, spawn_bring_up_hardware};
        use diagnostics_assertions::assert_data_tree;

        // `UfsPhy.Init` fails once, resets the host controller, and succeeds on retry.
        let (mmio_vmo, processor) = create_unstarted_test_processor(None);
        let controller = Arc::clone(processor.controller());
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let uic_regs = uic_hardware(&mmio_vmo, hcs);
        let (phy_proxy, init_calls, phy_task) =
            fake_phy_with_init(|call| Some(if call == 0 { Err(zx::Status::IO) } else { Ok(()) }));

        let utp = fake_utp(&mmio_vmo, &processor);
        let done = Arc::new(AtomicBool::new(false));
        let hw = spawn_bring_up_hardware(
            utp,
            uic_regs,
            [FakeBringUpLink::healthy(); 2],
            Arc::clone(&init_calls),
            Arc::clone(&done),
        );

        let inspector = Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let scope = fasync::Scope::new();
        let power = PowerControl::new(
            mgr,
            Arc::clone(&processor),
            Some(phy_proxy.clone()),
            PlatformPower::new(
                Arc::clone(&controller),
                Bus::Pdev { interconnect_path: None },
                Some(phy_proxy),
                scope.to_handle(),
            ),
        );
        let mut guard = power.lock().await;
        guard.mark_off();
        let units = guard
            .bring_up_initial()
            .await
            .expect("second attempt after UfsPhy.Init failure should succeed");
        assert_eq!(units.len(), 1);
        done.store(true, Ordering::Release);
        let trace = hw.join().unwrap();
        assert_eq!(init_calls.load(Ordering::Acquire), 2);
        assert_eq!(trace.link_startups, 1);
        assert_eq!(trace.command_attempts, vec![1]);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                bring_up_retries: 1u64,
            }
        });
        drop(guard);
        drop(power);
        scope.cancel().await;
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_platform_power_init_phy_cancels_previous_ufshci_stream() {
        use std::collections::VecDeque;

        let (_mmio_vmo, processor) = create_test_processor();
        let controller = Arc::clone(processor.controller());
        // Mark registers unreachable so live `handle_ufshci_stream` tasks reply immediately with
        // `BAD_STATE` without waiting for UIC hardware completion, while cancelled tasks close the
        // channel (`ClientChannelClosed`).
        {
            let gate = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                None,
                (),
            );
            gate.lock().await.block_register_access();
        }
        let retained: Arc<Mutex<Vec<fufs_phy::UfshciProxy>>> = Arc::new(Mutex::new(Vec::new()));
        let retained_srv = Arc::clone(&retained);
        let mut results = VecDeque::from([Ok(()), Ok(()), Err(zx::Status::IO.into_raw()), Ok(())]);
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_task = fasync::Task::local(async move {
            while let Some(Ok(request)) = phy_stream.next().await {
                match request {
                    fufs_phy::UfsPhyRequest::Init { ufs_hci, responder } => {
                        // Retain every `ClientEnd` without dropping it so only driver-side task
                        // cancellation closes stale channels.
                        retained_srv.lock().push(ufs_hci.into_proxy());
                        let res = results.pop_front().unwrap_or(Ok(()));
                        responder.send(res).unwrap();
                    }
                    other => panic!("Unexpected UfsPhy request {other:?}"),
                }
            }
        });

        let scope = fasync::Scope::new();
        let mut hooks = PlatformPower::new(
            Arc::clone(&controller),
            Bus::Pdev { interconnect_path: None },
            Some(phy_proxy),
            scope.to_handle(),
        );

        // Call 1: callback stream 0 is live and serves `dme_get` (BAD_STATE while powered off).
        assert_eq!(hooks.init_phy().await, Ok(()));
        let p0 = retained.lock()[0].clone();
        assert_eq!(p0.dme_get(0x1560, 0).await.unwrap(), Err(zx::Status::BAD_STATE.into_raw()));

        // Call 2: cancels stream 0 before serving stream 1.
        assert_eq!(hooks.init_phy().await, Ok(()));
        assert!(matches!(
            p0.dme_get(0x1560, 0).await,
            Err(fidl::Error::ClientChannelClosed { .. })
        ));
        let p1 = retained.lock()[1].clone();
        assert_eq!(p1.dme_get(0x1560, 0).await.unwrap(), Err(zx::Status::BAD_STATE.into_raw()));

        // Call 3 (Init error): cancels both previous stream 1 and failed stream 2.
        assert_eq!(hooks.init_phy().await, Err(UfsError::PhyError(zx::Status::IO)));
        assert!(matches!(
            p1.dme_get(0x1560, 0).await,
            Err(fidl::Error::ClientChannelClosed { .. })
        ));
        let p2 = retained.lock()[2].clone();
        assert!(matches!(
            p2.dme_get(0x1560, 0).await,
            Err(fidl::Error::ClientChannelClosed { .. })
        ));

        // Call 4 + driver stop (`scope.cancel()`): cancels the live callback stream on stop.
        assert_eq!(hooks.init_phy().await, Ok(()));
        let p3 = retained.lock()[3].clone();
        assert_eq!(p3.dme_get(0x1560, 0).await.unwrap(), Err(zx::Status::BAD_STATE.into_raw()));
        scope.cancel().await;
        assert!(matches!(
            p3.dme_get(0x1560, 0).await,
            Err(fidl::Error::ClientChannelClosed { .. })
        ));

        drop(hooks);
        phy_task.await;
    }

    #[fuchsia::test]
    async fn test_initial_bring_up_phy_error_classification_and_status() {
        use crate::registers::{HostControllerStatusReg, PowerModeStatus};
        use diagnostics_assertions::assert_data_tree;

        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;

        // (reply_status: None = close channel for transport PEER_CLOSED; Some(s) keeps channel
        // open so `Active` recovery succeeds and `bring_up_initial` reaches
        // `is_recoverable_error`, expected_status, expected_retries, expected_init_calls,
        // expected_access)
        let cases = [
            (None, zx::Status::PEER_CLOSED, 0u64, 1usize, RegisterAccess::OffUnconfirmed),
            (
                Some(zx::Status::PEER_CLOSED),
                zx::Status::PEER_CLOSED,
                0u64,
                1usize,
                RegisterAccess::Off,
            ),
            (Some(zx::Status::BAD_STATE), zx::Status::BAD_STATE, 1u64, 2usize, RegisterAccess::Off),
            (Some(zx::Status::IO), zx::Status::IO, 1u64, 2usize, RegisterAccess::Off),
        ];

        for (
            reply_status,
            expected_status,
            expected_retries,
            expected_init_calls,
            expected_access,
        ) in cases
        {
            let (_mmio_vmo, processor) = create_unstarted_test_processor(None);
            let controller = Arc::clone(processor.controller());
            controller.with_mmio_unchecked(|mmio| {
                mmio.store32(HostControllerStatusReg::OFFSET, hcs);
            });
            let (phy_proxy, init_calls, phy_task) =
                fake_phy_with_init(move |_| reply_status.map(Err));

            let inspector = Inspector::default();
            let ufs_node = inspector.root().create_child("ufs");
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.init_inspect(&ufs_node);
            inspector.root().record(ufs_node);
            let scope = fasync::Scope::new();
            let power = PowerControl::new(
                mgr,
                Arc::clone(&processor),
                Some(phy_proxy.clone()),
                PlatformPower::new(
                    Arc::clone(&controller),
                    Bus::Pdev { interconnect_path: None },
                    Some(phy_proxy),
                    scope.to_handle(),
                ),
            );
            let mut guard = power.lock().await;
            guard.mark_off();
            let err =
                guard.bring_up_initial().await.expect_err("Init error must fail bring_up_initial");
            assert_eq!(err, UfsError::PhyError(expected_status));
            assert_eq!(guard.register_access(), expected_access);
            assert_eq!(init_calls.load(Ordering::Acquire), expected_init_calls);
            assert_data_tree!(inspector, root: {
                ufs: contains {
                    bring_up_retries: expected_retries,
                }
            });

            drop(guard);
            drop(power);
            scope.cancel().await;
            phy_task.await;
        }
    }

    #[fuchsia::test]
    async fn test_start_returns_phy_init_error_status() {
        use fdf_component::testing::harness::TestHarness;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mmio_vmo = Arc::new(zx::Vmo::create(crate::testing::MMIO_SIZE as u64).unwrap());
        let init_calls = Arc::new(AtomicUsize::new(0));
        let init_calls_srv = Arc::clone(&init_calls);
        let phy_events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let phy_events_srv = Arc::clone(&phy_events);
        let scope = fasync::Scope::new();
        let pdev_scope = scope.to_handle();
        let phy_scope = scope.to_handle();

        let mut service_fs = ServiceFs::new();
        service_fs
            .dir("svc")
            .add_fidl_service_instance(
                PDEV_INSTANCE,
                move |fpdev::ServiceRequest::Device(mut stream)| {
                    let mmio_vmo = mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                    pdev_scope.spawn(async move {
                        while let Some(Ok(req)) = stream.next().await {
                            match req {
                                fpdev::DeviceRequest::GetMmioById { responder, .. } => {
                                    let vmo =
                                        mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                                    let _ = responder.send(Ok(fpdev::Mmio {
                                        offset: Some(0),
                                        size: Some(crate::testing::MMIO_SIZE as u64),
                                        vmo: Some(vmo),
                                        ..Default::default()
                                    }));
                                }
                                fpdev::DeviceRequest::GetBtiById { responder, .. } => {
                                    let bti = fake_bti::FakeBti::create().unwrap();
                                    let handle =
                                        bti.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                                    let _ = responder.send(Ok(handle));
                                }
                                fpdev::DeviceRequest::GetInterruptById { responder, .. } => {
                                    let irq = zx::VirtualInterrupt::create_virtual().unwrap();
                                    let _ = responder.send(Ok(zx::Interrupt::from(
                                        zx::NullableHandle::from(irq),
                                    )));
                                }
                                fpdev::DeviceRequest::GetMetadata { id, responder } => {
                                    assert_eq!(id, PDEV_CONFIG_METADATA_ID);
                                    let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                                }
                                other => panic!("Unexpected pdev request: {other:?}"),
                            }
                        }
                    });
                },
            )
            .add_fidl_service_instance(PHY_INSTANCE, move |req: fufs_phy::ServiceRequest| {
                if let fufs_phy::ServiceRequest::Phy(mut stream) = req {
                    let init_calls_srv = Arc::clone(&init_calls_srv);
                    let phy_events_srv = Arc::clone(&phy_events_srv);
                    phy_scope.spawn(async move {
                        while let Some(Ok(req)) = stream.next().await {
                            match req {
                                fufs_phy::UfsPhyRequest::GetProperties { responder } => {
                                    phy_events_srv.lock().push("get_properties");
                                    let _ = responder.send(&Default::default());
                                }
                                fufs_phy::UfsPhyRequest::SetPowerState { responder, .. } => {
                                    phy_events_srv.lock().push("set_power_state");
                                    let _ = responder.send(Ok(()));
                                }
                                fufs_phy::UfsPhyRequest::Init { responder, .. } => {
                                    phy_events_srv.lock().push("init");
                                    init_calls_srv.fetch_add(1, Ordering::AcqRel);
                                    let _ =
                                        responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                                }
                                other => panic!("Unexpected UfsPhy request: {other:?}"),
                            }
                        }
                    });
                }
            });

        let mut harness = TestHarness::<UfsDriver>::new().set_driver_incoming(service_fs);
        let status = harness
            .start_driver()
            .await
            .err()
            .expect("UfsDriver::start must propagate UfsPhy.Init failure");
        assert_eq!(status, zx::Status::NOT_SUPPORTED);
        assert_eq!(init_calls.load(Ordering::Acquire), 1);
        assert_eq!(
            &*phy_events.lock(),
            &["get_properties", "set_power_state", "init", "set_power_state"]
        );

        drop(harness);
        scope.cancel().await;
    }

    fn encode_pdev_config(
        entries: Vec<(&str, fidl_fuchsia_driver_metadata::DictionaryValue)>,
    ) -> Vec<u8> {
        use fidl_fuchsia_driver_metadata as fdr;
        let dict = fdr::Dictionary {
            entries: Some(
                entries
                    .into_iter()
                    .map(|(key, value)| fdr::DictionaryEntry { key: key.to_string(), value })
                    .collect(),
            ),
            ..Default::default()
        };
        fidl::persist(&dict).unwrap()
    }

    #[fuchsia::test]
    async fn test_start_pdev_driver_config_io_coherent_dma() {
        use fdf_component::testing::harness::TestHarness;
        use fidl_fuchsia_driver_metadata as fdr;

        // Verify a FIDL transport error on GetMetadata is propagated.
        let (closed_pdev, server_end) = fidl::endpoints::create_proxy::<fpdev::DeviceMarker>();
        drop(server_end);
        assert!(UfsDriver::read_pdev_config(&closed_pdev).await.is_err());

        for (metadata, expected_status, expected_policy) in [
            (
                Err(zx::Status::NOT_FOUND),
                zx::Status::NOT_SUPPORTED,
                Some(zx::CachePolicy::UnCached),
            ),
            (
                Ok(encode_pdev_config(vec![])),
                zx::Status::NOT_SUPPORTED,
                Some(zx::CachePolicy::UnCached),
            ),
            (
                Ok(encode_pdev_config(vec![(
                    "io_coherent_dma",
                    fdr::DictionaryValue::Boolean(true),
                )])),
                zx::Status::NOT_SUPPORTED,
                Some(zx::CachePolicy::Cached),
            ),
            (Err(zx::Status::IO), zx::Status::IO, None),
            (Ok(vec![0xff, 0x00, 0x01]), zx::Status::INVALID_ARGS, None),
            (
                Ok(encode_pdev_config(vec![("unknown_key", fdr::DictionaryValue::Boolean(true))])),
                zx::Status::INVALID_ARGS,
                None,
            ),
        ] {
            let mmio_vmo = Arc::new(zx::Vmo::create(crate::testing::MMIO_SIZE as u64).unwrap());
            let bti = Arc::new(fake_bti::FakeBti::create().unwrap());
            let bti_for_pdev = Arc::clone(&bti);
            let bti_for_phy = Arc::clone(&bti);
            let observed_policy = Arc::new(Mutex::new(None));
            let observed_policy_srv = Arc::clone(&observed_policy);
            let metadata = metadata.map_err(zx::Status::into_raw);
            let scope = fasync::Scope::new();
            let pdev_scope = scope.to_handle();
            let phy_scope = scope.to_handle();

            let mut service_fs = ServiceFs::new();
            service_fs
                .dir("svc")
                .add_fidl_service_instance(
                    PDEV_INSTANCE,
                    move |fpdev::ServiceRequest::Device(mut stream)| {
                        let mmio_vmo = mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                        let bti = Arc::clone(&bti_for_pdev);
                        let metadata = metadata.clone();
                        pdev_scope.spawn(async move {
                            while let Some(Ok(req)) = stream.next().await {
                                match req {
                                    fpdev::DeviceRequest::GetMmioById { responder, .. } => {
                                        let vmo = mmio_vmo
                                            .duplicate_handle(zx::Rights::SAME_RIGHTS)
                                            .unwrap();
                                        let _ = responder.send(Ok(fpdev::Mmio {
                                            offset: Some(0),
                                            size: Some(crate::testing::MMIO_SIZE as u64),
                                            vmo: Some(vmo),
                                            ..Default::default()
                                        }));
                                    }
                                    fpdev::DeviceRequest::GetBtiById { responder, .. } => {
                                        let handle =
                                            bti.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                                        let _ = responder.send(Ok(handle));
                                    }
                                    fpdev::DeviceRequest::GetInterruptById {
                                        responder, ..
                                    } => {
                                        let irq = zx::VirtualInterrupt::create_virtual().unwrap();
                                        let _ = responder.send(Ok(zx::Interrupt::from(
                                            zx::NullableHandle::from(irq),
                                        )));
                                    }
                                    fpdev::DeviceRequest::GetMetadata { id, responder } => {
                                        assert_eq!(id, PDEV_CONFIG_METADATA_ID);
                                        let _ = responder.send(metadata.as_deref().map_err(|&e| e));
                                    }
                                    other => panic!("Unexpected pdev request: {other:?}"),
                                }
                            }
                        });
                    },
                )
                .add_fidl_service_instance(PHY_INSTANCE, move |req: fufs_phy::ServiceRequest| {
                    if let fufs_phy::ServiceRequest::Phy(mut stream) = req {
                        let bti = Arc::clone(&bti_for_phy);
                        let observed_policy = Arc::clone(&observed_policy_srv);
                        phy_scope.spawn(async move {
                            while let Some(Ok(req)) = stream.next().await {
                                match req {
                                    fufs_phy::UfsPhyRequest::GetProperties { responder } => {
                                        let _ = responder.send(&Default::default());
                                    }
                                    fufs_phy::UfsPhyRequest::SetPowerState {
                                        responder, ..
                                    } => {
                                        let _ = responder.send(Ok(()));
                                    }
                                    fufs_phy::UfsPhyRequest::Init { responder, .. } => {
                                        let pinned = bti.get_pinned_vmo();
                                        let (vmo, _) = pinned
                                            .find_phys(fake_bti::FakeBti::phys_addr())
                                            .expect("descriptor VMO must be pinned");
                                        *observed_policy.lock() =
                                            Some(vmo.info().unwrap().cache_policy());
                                        let _ = responder
                                            .send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                                    }
                                    other => panic!("Unexpected UfsPhy request: {other:?}"),
                                }
                            }
                        });
                    }
                });

            let mut harness = TestHarness::<UfsDriver>::new().set_driver_incoming(service_fs);
            let status = harness.start_driver().await.err().expect("start_driver should stop");
            assert_eq!(status, expected_status);
            assert_eq!(*observed_policy.lock(), expected_policy);

            drop(harness);
            scope.cancel().await;
        }
    }

    #[fuchsia::test]
    async fn test_pdev_driver_config_bump_host_tactivate() {
        use fdf_component::testing::harness::TestHarness;
        use fidl_fuchsia_driver_metadata as fdr;

        struct PdevResourcesProbe {
            quirks: HostQuirks,
            io_coherent_dma: bool,
        }

        impl Driver for PdevResourcesProbe {
            const NAME: &'static str = "ufs-pdev-resources-probe";

            async fn start(context: DriverContext) -> Result<Self, DriverError> {
                let resources = UfsDriver::try_acquire_pdev_resources(&context)
                    .await?
                    .expect("expected platform device resources");
                Ok(Self { quirks: resources.quirks, io_coherent_dma: resources.io_coherent_dma })
            }

            async fn stop(self) {}
        }

        for (metadata, expected_bump, expected_coherent, expected_delay_us) in [
            (Err(zx::Status::NOT_FOUND), false, false, 0),
            (Ok(encode_pdev_config(vec![])), false, false, 0),
            (
                Ok(encode_pdev_config(vec![(
                    "bump_host_tactivate",
                    fdr::DictionaryValue::Boolean(false),
                )])),
                false,
                false,
                0,
            ),
            (
                Ok(encode_pdev_config(vec![(
                    "bump_host_tactivate",
                    fdr::DictionaryValue::Boolean(true),
                )])),
                true,
                false,
                0,
            ),
            (
                Ok(encode_pdev_config(vec![
                    ("io_coherent_dma", fdr::DictionaryValue::Boolean(true)),
                    ("bump_host_tactivate", fdr::DictionaryValue::Boolean(true)),
                    ("post_link_startup_delay_us", fdr::DictionaryValue::Int64(5_000)),
                ])),
                true,
                true,
                5_000,
            ),
            (
                Ok(encode_pdev_config(vec![(
                    "post_link_startup_delay_us",
                    fdr::DictionaryValue::Int64(0),
                )])),
                false,
                false,
                0,
            ),
        ] {
            let mmio_vmo = Arc::new(zx::Vmo::create(crate::testing::MMIO_SIZE as u64).unwrap());
            let metadata = metadata.map_err(zx::Status::into_raw);
            let scope = fasync::Scope::new();
            let pdev_scope = scope.to_handle();

            let mut service_fs = ServiceFs::new();
            service_fs.dir("svc").add_fidl_service_instance(
                PDEV_INSTANCE,
                move |fpdev::ServiceRequest::Device(mut stream)| {
                    let mmio_vmo = mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                    let metadata = metadata.clone();
                    pdev_scope.spawn(async move {
                        while let Some(Ok(req)) = stream.next().await {
                            match req {
                                fpdev::DeviceRequest::GetMmioById { responder, .. } => {
                                    let vmo =
                                        mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                                    let _ = responder.send(Ok(fpdev::Mmio {
                                        offset: Some(0),
                                        size: Some(crate::testing::MMIO_SIZE as u64),
                                        vmo: Some(vmo),
                                        ..Default::default()
                                    }));
                                }
                                fpdev::DeviceRequest::GetBtiById { responder, .. } => {
                                    let bti = fake_bti::FakeBti::create().unwrap();
                                    let handle =
                                        bti.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                                    let _ = responder.send(Ok(handle));
                                }
                                fpdev::DeviceRequest::GetInterruptById { responder, .. } => {
                                    let irq = zx::VirtualInterrupt::create_virtual().unwrap();
                                    let _ = responder.send(Ok(zx::Interrupt::from(
                                        zx::NullableHandle::from(irq),
                                    )));
                                }
                                fpdev::DeviceRequest::GetMetadata { id, responder } => {
                                    assert_eq!(id, PDEV_CONFIG_METADATA_ID);
                                    let _ = responder.send(metadata.as_deref().map_err(|&e| e));
                                }
                                other => panic!("Unexpected pdev request: {other:?}"),
                            }
                        }
                    });
                },
            );

            let mut harness =
                TestHarness::<PdevResourcesProbe>::new().set_driver_incoming(service_fs);
            let dut = harness.start_driver().await.expect("try_acquire_pdev_resources failed");
            let (quirks, io_coherent_dma) =
                dut.run_on_driver(async |probe| (probe.quirks, probe.io_coherent_dma)).await;
            assert_eq!(quirks.increment_host_pa_tactivate, expected_bump);
            assert_eq!(quirks.post_link_startup_delay_us, expected_delay_us);
            assert_eq!(io_coherent_dma, expected_coherent);

            dut.stop_driver().await;
            scope.cancel().await;
        }
    }

    #[fuchsia::test]
    fn test_controller_config_defaults_and_overrides() {
        let defaults = ControllerConfig::default();
        assert_eq!(
            defaults,
            ControllerConfig {
                enable_auto_hibernate: true,
                auto_hibernate_timer_us: AUTO_HIBERNATE_TIMER_US,
                command_timeout_sec: COMMAND_TIMEOUT.into_seconds() as u32,
            }
        );
        assert_eq!(defaults.effective_auto_hibernate_timer_us(), AUTO_HIBERNATE_TIMER_US);

        let empty = ufs_rust_pdev_metadata::Config::default();
        assert_eq!(ControllerConfig::from_pdev_config(&empty), defaults);

        let disabled = ControllerConfig::from_pdev_config(&ufs_rust_pdev_metadata::Config {
            enable_auto_hibernate: Some(false),
            auto_hibernate_timer_us: Some(5_000),
            command_timeout_sec: Some(25),
            ..Default::default()
        });
        assert_eq!(
            disabled,
            ControllerConfig {
                enable_auto_hibernate: false,
                auto_hibernate_timer_us: 5_000,
                command_timeout_sec: 25,
            }
        );
        assert_eq!(disabled.effective_auto_hibernate_timer_us(), 0);

        let custom_timer = ControllerConfig::from_pdev_config(&ufs_rust_pdev_metadata::Config {
            enable_auto_hibernate: Some(true),
            auto_hibernate_timer_us: Some(7_500),
            ..Default::default()
        });
        assert_eq!(custom_timer.effective_auto_hibernate_timer_us(), 7_500);
        assert_eq!(custom_timer.command_timeout_sec, defaults.command_timeout_sec);

        // Timers above the `AHIT` maximum (`1023 * 10^5` us) clamp for `AHIT` and `LinkIdle`
        // sizing, while the raw configured value stays in the config (and Inspect).
        let oversized_timer = ControllerConfig::from_pdev_config(&ufs_rust_pdev_metadata::Config {
            enable_auto_hibernate: Some(true),
            auto_hibernate_timer_us: Some(u32::MAX),
            ..Default::default()
        });
        assert_eq!(oversized_timer.auto_hibernate_timer_us, u32::MAX);
        assert_eq!(oversized_timer.effective_auto_hibernate_timer_us(), 102_300_000);
        assert_eq!(
            UfsDriver::link_idle_timeout_for_config(&oversized_timer),
            zx::MonotonicDuration::from_micros(102_300_000) * LINK_IDLE_AHIT_MULTIPLIER
        );
    }

    #[fuchsia::test]
    async fn test_start_pdev_driver_config_controller_settings() {
        use fdf_component::testing::harness::TestHarness;
        use fidl_fuchsia_driver_metadata as fdr;
        use fidl_fuchsia_inspect as finspect;

        let defaults = ControllerConfig::default();
        for (metadata, expected, expected_delay_us) in [
            (Err(zx::Status::NOT_FOUND), defaults, 0u32),
            (Ok(encode_pdev_config(vec![])), defaults, 0u32),
            (
                Ok(encode_pdev_config(vec![
                    ("enable_auto_hibernate", fdr::DictionaryValue::Boolean(false)),
                    ("auto_hibernate_timer_us", fdr::DictionaryValue::Int64(5_000)),
                    ("command_timeout_sec", fdr::DictionaryValue::Int64(25)),
                    ("post_link_startup_delay_us", fdr::DictionaryValue::Int64(500)),
                ])),
                ControllerConfig {
                    enable_auto_hibernate: false,
                    auto_hibernate_timer_us: 5_000,
                    command_timeout_sec: 25,
                },
                500u32,
            ),
        ] {
            let metadata = metadata.map_err(zx::Status::into_raw);
            let mmio_vmo = Arc::new(zx::Vmo::create(crate::testing::MMIO_SIZE as u64).unwrap());
            let tree = Arc::new(Mutex::new(None));
            let tree_srv = Arc::clone(&tree);
            let hierarchy = Arc::new(Mutex::new(None));
            let hierarchy_srv = Arc::clone(&hierarchy);
            let scope = fasync::Scope::new();
            let inspect_scope = scope.to_handle();
            let pdev_scope = scope.to_handle();
            let phy_scope = scope.to_handle();

            let mut service_fs = ServiceFs::new();
            service_fs
                .dir("svc")
                .add_fidl_service(move |mut stream: finspect::InspectSinkRequestStream| {
                    let tree = Arc::clone(&tree_srv);
                    inspect_scope.spawn(async move {
                        while let Some(Ok(req)) = stream.next().await {
                            if let finspect::InspectSinkRequest::Publish { payload, .. } = req {
                                *tree.lock() = payload.tree.map(|tree| tree.into_proxy());
                            }
                        }
                    });
                })
                .add_fidl_service_instance(
                    PDEV_INSTANCE,
                    move |fpdev::ServiceRequest::Device(mut stream)| {
                        let mmio_vmo = mmio_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                        let metadata = metadata.clone();
                        pdev_scope.spawn(async move {
                            while let Some(Ok(req)) = stream.next().await {
                                match req {
                                    fpdev::DeviceRequest::GetMmioById { responder, .. } => {
                                        let vmo = mmio_vmo
                                            .duplicate_handle(zx::Rights::SAME_RIGHTS)
                                            .unwrap();
                                        let _ = responder.send(Ok(fpdev::Mmio {
                                            offset: Some(0),
                                            size: Some(crate::testing::MMIO_SIZE as u64),
                                            vmo: Some(vmo),
                                            ..Default::default()
                                        }));
                                    }
                                    fpdev::DeviceRequest::GetBtiById { responder, .. } => {
                                        let bti = fake_bti::FakeBti::create().unwrap();
                                        let handle =
                                            bti.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                                        let _ = responder.send(Ok(handle));
                                    }
                                    fpdev::DeviceRequest::GetInterruptById {
                                        responder, ..
                                    } => {
                                        let irq = zx::VirtualInterrupt::create_virtual().unwrap();
                                        let _ = responder.send(Ok(zx::Interrupt::from(
                                            zx::NullableHandle::from(irq),
                                        )));
                                    }
                                    fpdev::DeviceRequest::GetMetadata { id, responder } => {
                                        assert_eq!(id, PDEV_CONFIG_METADATA_ID);
                                        let _ = responder.send(metadata.as_deref().map_err(|&e| e));
                                    }
                                    other => panic!("Unexpected pdev request: {other:?}"),
                                }
                            }
                        });
                    },
                )
                .add_fidl_service_instance(PHY_INSTANCE, move |req: fufs_phy::ServiceRequest| {
                    if let fufs_phy::ServiceRequest::Phy(mut stream) = req {
                        let tree = Arc::clone(&tree);
                        let hierarchy = Arc::clone(&hierarchy_srv);
                        phy_scope.spawn(async move {
                            while let Some(Ok(req)) = stream.next().await {
                                match req {
                                    fufs_phy::UfsPhyRequest::GetProperties { responder } => {
                                        let _ = responder.send(&Default::default());
                                    }
                                    fufs_phy::UfsPhyRequest::SetPowerState {
                                        responder, ..
                                    } => {
                                        let _ = responder.send(Ok(()));
                                    }
                                    fufs_phy::UfsPhyRequest::Init { responder, .. } => {
                                        // The driver is parked in this call after it recorded
                                        // the config it runs with.
                                        assert!(
                                            wait_async(|| tree.lock().is_some()).await,
                                            "Inspect tree must be published before PHY Init"
                                        );
                                        let tree = tree.lock().take().unwrap();
                                        let snapshot =
                                            fuchsia_inspect::reader::read(&tree).await.unwrap();
                                        *hierarchy.lock() = Some(snapshot);
                                        let _ = responder
                                            .send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                                    }
                                    other => panic!("Unexpected UfsPhy request: {other:?}"),
                                }
                            }
                        });
                    }
                });

            let mut harness = TestHarness::<UfsDriver>::new().set_driver_incoming(service_fs);
            let status = harness.start_driver().await.err().expect("start_driver should stop");
            assert_eq!(status, zx::Status::NOT_SUPPORTED);
            let hierarchy = hierarchy.lock().take().expect("PHY Init must be reached");
            diagnostics_assertions::assert_data_tree!(hierarchy, root: contains {
                ufs: contains {
                    config: contains {
                        enable_auto_hibernate: expected.enable_auto_hibernate,
                        auto_hibernate_timer_us: u64::from(expected.auto_hibernate_timer_us),
                        command_timeout_sec: u64::from(expected.command_timeout_sec),
                        post_link_startup_delay_us: u64::from(expected_delay_us),
                    },
                },
            });

            drop(harness);
            scope.cancel().await;
        }
    }

    #[fuchsia::test]
    async fn test_prepare_phy_for_stop_wakes_sleep_and_quarantines_on_phy_failure() {
        // 1. LinkIdle / RuntimeSleep / SystemSleep + working PHY: wakes PHY to Active before
        //    quiesce touches UFSHCI MMIO.
        for low_power_state in
            [PowerState::LinkIdle, PowerState::RuntimeSleep, PowerState::SystemSleep]
        {
            let bti = fake_bti::FakeBti::create().unwrap();
            let mmio_vmo = zx::Vmo::create(crate::testing::MMIO_SIZE as u64).unwrap();
            mmio_vmo
                .write(
                    &HCS_ACTIVE_LINK.to_le_bytes(),
                    crate::registers::HostControllerStatusReg::OFFSET as u64,
                )
                .unwrap();
            mmio_vmo.write(&1u32.to_le_bytes(), HostControllerEnableReg::OFFSET as u64).unwrap();
            let phy_powered = Arc::new(AtomicBool::new(true));
            let mmio =
                crate::testing::fake_ufs::FakeMmio::new(&mmio_vmo, crate::testing::MMIO_SIZE)
                    .with_power_domain(Arc::clone(&phy_powered));
            let controller = Arc::new(UfsController::new(mmio));
            let processor =
                Arc::new(TransferRequestProcessor::new(&bti, controller, false).unwrap());
            processor.init().unwrap();
            let utp = fake_utp(&mmio_vmo, &processor);

            let phy_powered_srv = Arc::clone(&phy_powered);
            let phy_calls = Arc::new(Mutex::new(Vec::new()));
            let phy_calls_srv = Arc::clone(&phy_calls);
            let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
            let phy_task = fasync::Task::local(async move {
                while let Some(Ok(req)) = phy_stream.next().await {
                    match req {
                        fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                            phy_calls_srv.lock().push(state);
                            phy_powered_srv
                                .store(state == fufs_phy::PowerState::Active, Ordering::Release);
                            responder.send(Ok(())).unwrap();
                        }
                        other => panic!("Unexpected UfsPhy request {other:?}"),
                    }
                }
            });

            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                Some(phy_proxy),
                (),
            );
            let mut guard = power.lock().await;
            // Suspend blocks register access before the PHY powers down, as `enter_sleep` does.
            guard.block_register_access();
            phy_powered.store(false, Ordering::Release);
            guard.set_state(low_power_state, false);
            UfsDriver::prepare_phy_for_stop(&mut guard).await;
            assert_eq!(&*phy_calls.lock(), &[fufs_phy::PowerState::Active]);
            // `prepare_phy_for_stop` must keep interrupts masked so status bits latched across
            // sleep cannot fire on the interrupt thread before `quiesce` disables `HCE`.
            assert_eq!(InterruptEnableReg::read(&utp.regs).0, 0);
            assert_eq!(guard.quiesce().await, Ok(()));
            assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            assert!(!HostControllerEnableReg::read(&utp.regs).host_controller_enable());
            assert_eq!(processor.quarantined_pmt_count(), 0);
            drop(guard);
            drop(power);
            phy_task.await;
        }

        // 2. SystemSleep + failing PHY: zero unclocked MMIO accesses and PMT quarantined.
        {
            let bti = fake_bti::FakeBti::create().unwrap();
            let mmio_vmo = zx::Vmo::create(crate::testing::MMIO_SIZE as u64).unwrap();
            mmio_vmo
                .write(
                    &HCS_ACTIVE_LINK.to_le_bytes(),
                    crate::registers::HostControllerStatusReg::OFFSET as u64,
                )
                .unwrap();
            mmio_vmo.write(&1u32.to_le_bytes(), HostControllerEnableReg::OFFSET as u64).unwrap();
            let phy_powered = Arc::new(AtomicBool::new(true));
            let mmio =
                crate::testing::fake_ufs::FakeMmio::new(&mmio_vmo, crate::testing::MMIO_SIZE)
                    .with_power_domain(Arc::clone(&phy_powered));
            let controller = Arc::new(UfsController::new(mmio));
            let processor =
                Arc::new(TransferRequestProcessor::new(&bti, controller, false).unwrap());
            processor.init().unwrap();

            let data_vmo = Arc::new(zx::Vmo::create(PAGE_SIZE).unwrap());
            let (completion, rx) = io_callback();
            processor.submit_io(
                0,
                ScsiOpcode::build_write_10_cdb(0, 1),
                Some(DataTransfer::write(data_vmo, 0, PAGE_SIZE as u32)),
                completion,
            );
            assert!(slot_pinned(&processor, 0));
            processor.close_submissions();

            let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
            let phy_task = fasync::Task::local(async move {
                while let Some(Ok(req)) = phy_stream.next().await {
                    match req {
                        fufs_phy::UfsPhyRequest::SetPowerState { responder, .. } => {
                            responder.send(Err(zx::Status::IO.into_raw())).unwrap();
                        }
                        other => panic!("Unexpected UfsPhy request {other:?}"),
                    }
                }
            });

            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                Some(phy_proxy),
                (),
            );
            let mut guard = power.lock().await;
            guard.block_register_access();
            phy_powered.store(false, Ordering::Release);
            guard.set_state(PowerState::SystemSleep, false);
            UfsDriver::prepare_phy_for_stop(&mut guard).await;
            assert_eq!(guard.quiesce().await, Err(UfsError::Timeout));
            assert_eq!(processor.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            assert!(!slot_pinned(&processor, 0));
            assert_eq!(processor.quarantined_pmt_count(), 1);
            assert_eq!(rx.await.unwrap().io_status(), Err(zx::Status::IO));
            drop(guard);
            drop(power);
            phy_task.await;
        }

        // 3. PowerDown: leaves PHY untouched (rails stay off) and touches zero MMIO.
        {
            let (_mmio_vmo, processor) = create_test_processor();
            let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
            let phy_task = fasync::Task::local(async move {
                if let Some(req) = phy_stream.next().await {
                    panic!("PowerDown stop must not wake UfsPhy: {req:?}");
                }
            });
            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                Some(phy_proxy),
                (),
            );
            let mut guard = power.lock().await;
            guard.power_off_after(|m| HostControllerEnableReg::from_raw(0).write(m));
            guard.set_state(PowerState::PowerDown, false);
            UfsDriver::prepare_phy_for_stop(&mut guard).await;
            assert_eq!(guard.quiesce().await, Ok(()));
            drop(guard);
            drop(power);
            phy_task.await;
        }

        // 4. Failed SystemSleep that stopped HCE before blocking access: leaves PHY untouched and
        // unpins cleanly without quarantining.
        {
            let (_mmio_vmo, processor) = create_test_processor();
            let data_vmo = Arc::new(zx::Vmo::create(PAGE_SIZE).unwrap());
            let (completion, rx) = io_callback();
            processor.submit_io(
                0,
                ScsiOpcode::build_write_10_cdb(0, 1),
                Some(DataTransfer::write(data_vmo, 0, PAGE_SIZE as u32)),
                completion,
            );
            processor.close_submissions();
            let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
            let phy_task = fasync::Task::local(async move {
                if let Some(req) = phy_stream.next().await {
                    panic!("Stopped controller must not wake UfsPhy: {req:?}");
                }
            });
            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                Some(phy_proxy),
                (),
            );
            let mut guard = power.lock().await;
            guard.power_off_after(|m| HostControllerEnableReg::from_raw(0).write(m));
            guard.set_state(PowerState::SystemSleep, false);
            UfsDriver::prepare_phy_for_stop(&mut guard).await;
            assert_eq!(guard.quiesce().await, Ok(()));
            assert!(!slot_pinned(&processor, 0));
            assert_eq!(processor.quarantined_pmt_count(), 0);
            assert_eq!(rx.await.unwrap().io_status(), Err(zx::Status::IO));
            drop(guard);
            drop(power);
            phy_task.await;
        }
    }

    #[fuchsia::test]
    async fn test_suspend_and_resume_noop_when_system_suspend_disabled() {
        let bti = fake_bti::FakeBti::create().unwrap();
        let mmio_vmo = zx::Vmo::create(MIN_MMIO_SIZE).unwrap();
        let mmio = map_mmio(mmio_vmo, 0, MIN_MMIO_SIZE).unwrap();
        let controller = Arc::new(UfsController::new(mmio));
        let processor =
            Arc::new(TransferRequestProcessor::new(&bti, Arc::clone(&controller), false).unwrap());
        processor.init().unwrap();
        let scope = fasync::Scope::new();
        let power = Arc::new(PowerControl::new(
            DeviceManager::new(HostQuirks::default()),
            Arc::clone(&processor),
            None,
            PlatformPower::new(
                controller,
                Bus::Pdev { interconnect_path: None },
                None,
                scope.to_handle(),
            ),
        ));
        let worker = PowerWorker::spawn(
            &scope,
            PowerWorkerParams {
                power: Arc::clone(&power),
                link_idle_timeout: LINK_IDLE_TIMEOUT,
                runtime_sleep_timeout: RUNTIME_SLEEP_TIMEOUT,
            },
        );
        let (node_client, _node_server) =
            fidl_next::fuchsia::create_channel::<fidl_next_fuchsia_driver_framework::Node>();
        let driver = UfsDriver {
            framework_suspend_enabled: true,
            system_suspend_enabled: false,
            power_worker: Some(worker),
            interrupt_workers: InterruptWorkers::default(),
            scope,
            _inspector: Inspector::default(),
            _parent_node: Node::from(node_client),
            _logical_units: Vec::new(),
            _rpmb_node: None,
            processor: Arc::clone(&processor),
            block_servers: Arc::new(HashMap::new()),
            power: Arc::clone(&power),
        };

        // `suspend_enabled()` still reports the framework power element so `ElementRunner` keeps
        // acknowledging levels, while `suspend()` / `resume()` stay no-ops when
        // `runtime_pm_enabled && !system_suspend_enabled`.
        assert!(driver.suspend_enabled());
        driver.suspend().await;
        assert_eq!(processor.requests().power(), crate::power::DevicePowerState::ACTIVE);
        assert_eq!(
            processor.controller().with_mmio(|m| crate::registers::UtrListDoorBellReg::read(m).0),
            0
        );
        power.lock().await.set_state(PowerState::SystemSleep, false);
        driver.resume().await;
        assert_eq!(
            processor.requests().power(),
            crate::power::DevicePowerState {
                mode: PowerState::SystemSleep,
                admission: crate::power::Admission::Wait,
                needs_reset: false,
            }
        );

        if let Some(worker) = &driver.power_worker {
            worker.shutdown().await;
        }
        driver.scope.to_handle().cancel().await;
    }

    #[fuchsia::test]
    fn test_link_idle_timeout_respects_ahit_floor() {
        let mut config = ControllerConfig {
            auto_hibernate_timer_us: 10_000,
            command_timeout_sec: 10,
            enable_auto_hibernate: false,
        };
        assert_eq!(UfsDriver::link_idle_timeout_for_config(&config), LINK_IDLE_TIMEOUT);

        config.enable_auto_hibernate = true;
        assert_eq!(
            UfsDriver::link_idle_timeout_for_config(&config),
            zx::MonotonicDuration::from_micros(10_000) * LINK_IDLE_AHIT_MULTIPLIER
        );

        config.auto_hibernate_timer_us = 1_000;
        assert_eq!(UfsDriver::link_idle_timeout_for_config(&config), LINK_IDLE_TIMEOUT);
    }

    #[fuchsia::test]
    async fn test_configure_post_bring_up_fails_when_admin_slot_times_out() {
        use crate::query::QueryUpiu;
        use crate::request_list::SlotState;
        use crate::testing::{expire_deadline, slot_state};
        use crate::upiu::{UpiuHeader, UpiuTransactionCode};
        use futures::poll;

        let ok_query_response = || QueryUpiu {
            header: UpiuHeader {
                trans_type: UpiuTransactionCode::QueryResponse as u8,
                task_tag: ADMIN_SLOT,
                ..Default::default()
            },
            ..Default::default()
        };

        // Case 1: `bBootLunEn` read times out and quarantines the admin slot.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let utp = fake_utp(&mmio_vmo, &processor);
            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                None,
                (),
            );
            let mut guard = power.lock().await;
            let mut fut = Box::pin(UfsDriver::configure_post_bring_up(&mut guard, &processor, &[]));
            assert!(poll!(fut.as_mut()).is_pending());
            assert_ne!(utp.doorbell() & (1 << ADMIN_SLOT), 0);

            expire_deadline(&processor, ADMIN_SLOT);
            processor.handle_expired_slots().await;
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);

            let err = fut
                .await
                .expect_err("timed-out bBootLunEn query must fail post-bring-up start path");
            assert!(matches!(err, DriverError::Status(zx::Status::TIMED_OUT)));
            assert!(guard.is_admin_slot_timed_out());
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);
        }

        // Case 2: `bBootLunEn` succeeds, then `configure_features` (`fBackgroundOpsEn`) times out.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let mut utp = fake_utp(&mmio_vmo, &processor);
            let power = PowerControl::new(
                DeviceManager::new(HostQuirks::default()),
                Arc::clone(&processor),
                None,
                (),
            );
            let mut guard = power.lock().await;
            let mut fut = Box::pin(UfsDriver::configure_post_bring_up(&mut guard, &processor, &[]));
            assert!(poll!(fut.as_mut()).is_pending());
            assert_ne!(utp.doorbell() & (1 << ADMIN_SLOT), 0);
            utp.complete(ADMIN_SLOT, ok_query_response().as_bytes(), OCS_SUCCESS);

            assert!(poll!(fut.as_mut()).is_pending());
            assert_ne!(utp.doorbell() & (1 << ADMIN_SLOT), 0);
            expire_deadline(&processor, ADMIN_SLOT);
            processor.handle_expired_slots().await;
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);

            let err = fut
                .await
                .expect_err("timed-out configure_features query must fail post-bring-up start");
            assert!(matches!(err, DriverError::Status(zx::Status::TIMED_OUT)));
            assert!(guard.is_admin_slot_timed_out());
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);
        }
    }

    async fn open_mapped_vmo(
        mapper: &fblock::MapperProxy,
        size: u64,
        device_offset: u64,
    ) -> (fblock::MapperSessionProxy, SyncSender<RawMappingCommand>, zx::Vmo) {
        const MAPPING_VMO_BYTES: u64 = 65536;
        let (session, session_server) = create_proxy::<fblock::MapperSessionMarker>();
        let mapping_vmo = zx::Vmo::create(MAPPING_VMO_BYTES).unwrap();
        mapper
            .open_session(
                session_server,
                mapping_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                None,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        let (key, paged_vmo) =
            session.create_vmo(size, fblock::CreateVmoOptions::empty()).await.unwrap().unwrap();
        let extents = [Extent::try_new(0..size, Some(device_offset)).unwrap()];
        let encoded_extents = Extents::try_new(&extents, 0).unwrap();
        let words: Vec<u64> = Extents::encode_extents(&encoded_extents).collect();
        let mut sender = SyncSender::<RawMappingCommand>::new(
            mapping_vmo,
            Alignment::SIZE_8B,
            PENDING_COMMANDS_CAPACITY,
        )
        .unwrap();
        let mut payload = sender.reserve_payload(words.len() * size_of::<u64>()).unwrap();
        for (mut chunk, word) in payload.data().chunks_mut(size_of::<u64>()).zip(words) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        let cmd = MappingCommand::Mappings {
            key,
            offset: u32::try_from(payload.offset()).unwrap(),
            stored_size: size,
            uncompressed_size: size,
            device_offset: 0,
            metadata_count: 0,
            extent_count: 1,
            encrypted: false,
        };
        payload.commit(cmd.into()).unwrap();
        (session, sender, paged_vmo)
    }

    #[fuchsia::test]
    async fn test_mapper_read_via_service_and_connect_mapper() {
        const READ_LEN: usize = 2 * PAGE_SIZE as usize;
        const SERVICE_LBA: u32 = 2;
        const IN_BAND_LBA: u32 = 5;
        const SERVICE_PATTERN: u8 = 0xA5;
        const IN_BAND_PATTERN: u8 = 0x5A;

        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let unit = UnitDescriptor { logical_block_count: U64::new(16), ..Default::default() };
        let server = UfsBlockDevice::new(
            0,
            PAGE_SIZE as u32,
            &unit,
            UfsBlockDevice::<FakeMmio>::device_flags(&unit),
            Arc::clone(&processor),
        )
        .into_server();
        processor.set_io_completer(Arc::new(BlockServerCompleter::new([(0u8, &server)])));

        let hw_processor = Arc::clone(&processor);
        let hardware = thread::spawn(move || {
            for (expected_lba, pattern) in
                [(SERVICE_LBA, SERVICE_PATTERN), (IN_BAND_LBA, IN_BAND_PATTERN)]
            {
                let slot = wait_for_any_doorbell(&utp);
                let cmd: CommandUpiu = utp.request(slot);
                assert_eq!(cmd.cdb[0], ScsiOpcode::Read10 as u8);
                assert_eq!(u32::from_be_bytes(cmd.cdb[2..6].try_into().unwrap()), expected_lba);
                assert_eq!(cmd.expected_data_transfer_length.get() as usize, READ_LEN);
                hw_processor.write_slot_read_buffer(slot, &vec![pattern; READ_LEN]);
                utp.complete(
                    slot,
                    scsi_response(slot, ScsiStatus::Good.as_u8()).as_bytes(),
                    OCS_SUCCESS,
                );
            }
        });

        let scope = fasync::Scope::new();
        let (service_mapper, service_mapper_stream) =
            create_proxy_and_stream::<fblock::MapperMarker>();
        let service_server = Arc::clone(&server);
        scope.spawn(async move {
            handle_volume_request(
                &service_server,
                fvolume::ServiceRequest::Mapper(service_mapper_stream),
            )
            .await;
        });
        let (service_session, _service_sender, service_vmo) =
            open_mapped_vmo(&service_mapper, READ_LEN as u64, u64::from(SERVICE_LBA) * PAGE_SIZE)
                .await;
        let service_bytes = fasync::unblock(move || {
            let mut buf = vec![0u8; READ_LEN];
            service_vmo.read(&mut buf, 0).unwrap();
            buf
        })
        .await;
        assert_eq!(service_bytes, vec![SERVICE_PATTERN; READ_LEN]);
        assert_eq!(service_session.close().await.unwrap(), Ok(()));
        drop(service_session);
        drop(service_mapper);

        let (block_proxy, block_stream) = create_proxy_and_stream::<fblock::BlockMarker>();
        let volume_server = Arc::clone(&server);
        scope.spawn(async move {
            handle_volume_request(&volume_server, fvolume::ServiceRequest::Volume(block_stream))
                .await;
        });
        let (in_band_mapper, in_band_mapper_server) = create_proxy::<fblock::MapperMarker>();
        block_proxy.connect_mapper(in_band_mapper_server).await.unwrap().unwrap();
        let (in_band_session, _in_band_sender, in_band_vmo) =
            open_mapped_vmo(&in_band_mapper, READ_LEN as u64, u64::from(IN_BAND_LBA) * PAGE_SIZE)
                .await;
        let in_band_bytes = fasync::unblock(move || {
            let mut buf = vec![0u8; READ_LEN];
            in_band_vmo.read(&mut buf, 0).unwrap();
            buf
        })
        .await;
        assert_eq!(in_band_bytes, vec![IN_BAND_PATTERN; READ_LEN]);
        assert_eq!(in_band_session.close().await.unwrap(), Ok(()));
        drop(in_band_session);
        drop(in_band_mapper);
        drop(block_proxy);

        hardware.join().unwrap();
        scope.await;
        assert_eq!(processor.busy_slot_count(), 0);
        for slot in 0..ADMIN_SLOT {
            assert!(!slot_pinned(&processor, slot));
        }
    }

    #[fuchsia::test]
    fn test_stop_quiesces_wedged_mapper_reads_before_terminating_sessions() {
        // Place 17 reads of 768 KiB (6 * 128 KiB) on 1 MiB boundaries so each stays within one
        // 255-page UFS transfer (even with 128 KiB read-ahead) and consumes a full 1 MiB buddy
        // slab of the 16 MiB default callback buffer pool. The first 16 wedge data slots
        // (< ADMIN_SLOT) and the 17th parks the pager thread waiting for buffer pool capacity.
        const STRIDE: u64 = 256 * PAGE_SIZE;
        const CHUNK_SIZE: u64 = 192 * PAGE_SIZE;
        const POOL_SLABS: usize = 16;
        const NUM_CHUNKS: usize = POOL_SLABS + 1;
        const FILE_SIZE: u64 = NUM_CHUNKS as u64 * STRIDE;

        fn run_with_threads<F: Future + Unpin>(
            exec: &mut fasync::TestExecutor,
            mut fut: F,
            msg: &str,
        ) -> F::Output {
            let deadline = Instant::now() + FAKE_HW_TIMEOUT;
            loop {
                if let Poll::Ready(val) = exec.run_until_stalled(&mut fut) {
                    return val;
                }
                assert!(Instant::now() < deadline, "{msg}");
                thread::sleep(Duration::from_millis(1));
            }
        }

        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let t0 = fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get());
        exec.set_fake_time(t0);

        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let mut hce = HostControllerEnableReg::from_raw(0);
        hce.set_host_controller_enable(true);
        WritableRegister::write(&hce, &mut utp.regs);

        let irq = zx::VirtualInterrupt::create_virtual().unwrap();
        let workers = spawn_interrupt_thread(irq, Arc::clone(&processor)).unwrap();
        let unit = UnitDescriptor {
            logical_block_count: U64::new(FILE_SIZE / PAGE_SIZE),
            ..Default::default()
        };
        let server = UfsBlockDevice::new(
            0,
            PAGE_SIZE as u32,
            &unit,
            UfsBlockDevice::<FakeMmio>::device_flags(&unit),
            Arc::clone(&processor),
        )
        .into_server();
        processor.set_io_completer(Arc::new(BlockServerCompleter::new([(0u8, &server)])));

        let scope = fasync::Scope::new();
        let (mapper, mapper_stream) = create_proxy_and_stream::<fblock::MapperMarker>();
        let serving = Arc::clone(&server);
        scope.spawn(async move {
            handle_volume_request(&serving, fvolume::ServiceRequest::Mapper(mapper_stream)).await;
        });
        let (session, _sender, paged_vmo) = run_with_threads(
            &mut exec,
            pin!(open_mapped_vmo(&mapper, FILE_SIZE, 0)),
            "open_mapped_vmo timed out",
        );

        let readers: Vec<_> = (0..NUM_CHUNKS)
            .map(|i| {
                let vmo = paged_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let offset = i as u64 * STRIDE;
                thread::spawn(move || vmo.op_range(zx::VmoOp::COMMIT, offset, CHUNK_SIZE))
            })
            .collect();
        let expected_inflight_bytes = POOL_SLABS as u64 * CHUNK_SIZE;
        let inflight_bytes = || -> u64 {
            let doorbell = utp.doorbell();
            (0..ADMIN_SLOT)
                .filter(|&slot| doorbell & (1 << slot) != 0)
                .map(|slot| {
                    u64::from(utp.request::<CommandUpiu>(slot).expected_data_transfer_length.get())
                })
                .sum()
        };
        let saturate_deadline = Instant::now() + FAKE_HW_TIMEOUT;
        while inflight_bytes() < expected_inflight_bytes {
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
            assert!(
                Instant::now() < saturate_deadline,
                "wedged mapper reads did not saturate 16 MiB pool (bytes={}, busy={})",
                inflight_bytes(),
                processor.busy_slot_count(),
            );
            thread::sleep(Duration::from_millis(1));
        }
        let wedged_slots: Vec<u8> =
            (0..ADMIN_SLOT).filter(|&slot| slot_pinned(&processor, slot)).collect();
        assert_eq!(wedged_slots.len(), POOL_SLABS);
        assert_eq!(processor.requests().blocked_reservers(), 0);

        let power = crate::testing::test_power(&processor);
        let block_servers = HashMap::from([(0u8, Arc::clone(&server))]);
        let mut stop_fut = pin!(UfsDriver::stop_driver(
            None,
            &power,
            &processor,
            &block_servers,
            workers,
            scope.to_handle(),
        ));
        // Fake time stays frozen at `t0`, so `stop_driver` closes submissions, calls
        // `begin_shutdown()`, and parks inside `drain_inflight()` before `quiesce()`.
        assert!(exec.run_until_stalled(&mut stop_fut).is_pending());

        let (_late_session, late_server) = create_proxy::<fblock::MapperSessionMarker>();
        let late_vmo = zx::Vmo::create(PAGE_SIZE).unwrap();
        let late_open = run_with_threads(
            &mut exec,
            pin!(mapper.open_session(late_server, late_vmo, None, None)),
            "late mapper.open_session timed out",
        );
        assert_eq!(late_open.unwrap(), Err(zx::Status::CANCELED.into_raw()));

        // If `terminate()` ran before `quiesce()`, its background thread would abort and close
        // `session` while `HCE` is still set and wedged DMA buffers remain pinned.
        thread::sleep(Duration::from_millis(100));
        let mut closed = pin!(session.on_closed());
        assert!(
            exec.run_until_stalled(&mut closed).is_pending(),
            "mapper session terminated before quiesce cleared HCE"
        );
        assert!(HostControllerEnableReg::read(&utp.regs).host_controller_enable());
        for &slot in &wedged_slots {
            assert!(slot_pinned(&processor, slot));
        }

        exec.set_fake_time(t0 + processor.command_timeout().into());
        assert!(exec.wake_expired_timers());
        let guard =
            run_with_threads(&mut exec, &mut stop_fut, "stop_driver hung with wedged mapper reads");
        drop(guard);
        assert!(!HostControllerEnableReg::read(&utp.regs).host_controller_enable());
        assert_eq!(processor.busy_slot_count(), 0);
        for slot in 0..ADMIN_SLOT {
            assert!(!slot_pinned(&processor, slot));
        }
        run_with_threads(&mut exec, &mut closed, "mapper session did not close after stop")
            .unwrap();
        for reader in readers {
            assert!(reader.join().unwrap().is_err());
        }
    }

    #[fuchsia::test]
    async fn test_controller_outgoing_services_serves_power_stats() {
        let (_mmio_vmo, processor) = create_test_processor();
        let flags = Arc::new(crate::inspect::DeviceFlags::new());
        let write_lock = Arc::new(futures::lock::Mutex::new(()));
        let mut service_fs = ServiceFs::new();
        let bootslot_server = UfsDriver::add_controller_outgoing_services(
            &mut service_fs,
            0,
            &processor,
            &flags,
            write_lock,
            &[],
        );
        assert!(bootslot_server.is_none());

        let (dir_client, dir_server) = create_endpoints::<fidl_fuchsia_io::DirectoryMarker>();
        service_fs.serve_connection(dir_server).unwrap();

        let power_stats_server =
            UfsPowerStatsServer::new(Arc::clone(processor.controller().hibernate_stats()));
        let scope = fasync::Scope::new();
        scope.spawn(async move {
            service_fs
                .for_each_concurrent(None, move |request| {
                    let power_stats_server = power_stats_server.clone();
                    async move {
                        if let OutgoingService::PowerStats(fpowerstats::ServiceRequest::Device(
                            stream,
                        )) = request
                        {
                            power_stats_server.serve(stream).await;
                        }
                    }
                })
                .await;
        });

        let proxy =
            fuchsia_component::client::connect_to_named_protocol_at_dir_root::<
                fpowerstats::DeviceMarker,
            >(&dir_client, "svc/fuchsia.hardware.power.stats.Service/default/device")
            .unwrap();
        let entities = proxy.get_entities().await.unwrap();
        assert_eq!(
            entities,
            vec![fpowerstats::Entity {
                name: crate::power_stats::ENTITY_NAME.to_string(),
                states: vec![fpowerstats::State {
                    id: crate::power_stats::HIBERNATE_STATE_ID,
                    name: crate::power_stats::HIBERNATE_STATE_NAME.to_string(),
                }],
            }]
        );
        drop(proxy);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_finalize_crypto_on_stop_wakes_phy_or_quarantines_unquiesced() {
        // 1. Stop from LinkIdle wakes PHY via prepare_phy_for_stop before quiesce() clears
        //    HCE = 0, then finalize_crypto_on_stop drops ControllerProxy to close the channel.
        let (vmo, processor) = create_test_processor();
        assert_eq!(processor.controller().enable_inline_crypto(), 64);
        let utp = fake_utp(&vmo, &processor);
        let phy_states = Arc::new(Mutex::new(Vec::new()));
        let phy_states_srv = Arc::clone(&phy_states);
        let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_task = fasync::Task::local(async move {
            while let Some(Ok(req)) = phy_stream.next().await {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        phy_states_srv.lock().push(state);
                        responder.send(Ok(())).unwrap();
                    }
                    other => panic!("Unexpected UfsPhy request {other:?}"),
                }
            }
        });

        let (crypto_proxy, mut crypto_stream) =
            create_proxy_and_stream::<finlineencryption::ControllerMarker>();

        let _uic_regs = uic_hardware(&vmo, 0);
        processor.controller().with_mmio(|mmio| {
            mmio.store32(
                CapabilityReg::OFFSET,
                crate::testing::fake_ufs::CAP_AUTO_HIBERNATE_SUPPORT,
            );
        });
        processor.controller().configure_auto_hibernate(AUTO_HIBERNATE_TIMER_US);
        let power = PowerControl::new(
            DeviceManager::new(HostQuirks::for_pdev()),
            Arc::clone(&processor),
            Some(phy_proxy),
            (),
        );
        let mut guard = power.lock().await;
        assert_eq!(guard.enter_link_idle().await, Ok(()));
        assert_eq!(guard.power().mode, PowerState::LinkIdle);
        guard.crypto_slots.insert(2, 4096);

        UfsDriver::prepare_phy_for_stop(&mut guard).await;
        assert_eq!(
            phy_states.lock().last().copied(),
            Some(fufs_phy::PowerState::Active),
            "PHY must be Active before quiesce() clears HCE"
        );
        let quiesced = guard.quiesce().await.is_ok();
        assert!(quiesced);
        assert!(!HostControllerEnableReg::read(&utp.regs).host_controller_enable());
        UfsDriver::finalize_crypto_on_stop(quiesced, Some(crypto_proxy));
        assert!(
            crypto_stream.next().await.is_none(),
            "Quiesced stop must close Controller channel cleanly"
        );
        drop(guard);
        drop(power);
        phy_task.await;

        // 2. Stop from RuntimeSleep or SystemSleep when PHY wake fails (`ZX_ERR_IO`): skips MMIO,
        //    fails `quiesce()`, clears `active_crypto_slots`, and leaks the Controller channel so
        //    backend auto-eviction cannot race live DMA or unclocked MMIO.
        for sleep_state in [PowerState::RuntimeSleep, PowerState::SystemSleep] {
            let bti = fake_bti::FakeBti::create().unwrap();
            let mmio_vmo = zx::Vmo::create(crate::testing::MMIO_SIZE as u64).unwrap();
            mmio_vmo
                .write(
                    &HCS_ACTIVE_LINK.to_le_bytes(),
                    crate::registers::HostControllerStatusReg::OFFSET as u64,
                )
                .unwrap();
            mmio_vmo.write(&1u32.to_le_bytes(), HostControllerEnableReg::OFFSET as u64).unwrap();
            let phy_powered = Arc::new(AtomicBool::new(true));
            let mmio =
                crate::testing::fake_ufs::FakeMmio::new(&mmio_vmo, crate::testing::MMIO_SIZE)
                    .with_power_domain(Arc::clone(&phy_powered));
            let controller = Arc::new(UfsController::new(mmio));
            let processor2 =
                Arc::new(TransferRequestProcessor::new(&bti, controller, false).unwrap());
            processor2.init().unwrap();
            assert_eq!(processor2.controller().enable_inline_crypto(), 64);

            let (phy_proxy2, mut phy_stream2) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
            let phy_task2 = fasync::Task::local(async move {
                while let Some(Ok(req)) = phy_stream2.next().await {
                    match req {
                        fufs_phy::UfsPhyRequest::SetPowerState { responder, .. } => {
                            responder.send(Err(zx::Status::IO.into_raw())).unwrap();
                        }
                        other => panic!("Unexpected UfsPhy request {other:?}"),
                    }
                }
            });

            let power2 = PowerControl::new(
                DeviceManager::new(HostQuirks::for_pdev()),
                Arc::clone(&processor2),
                Some(phy_proxy2),
                (),
            );
            let mut guard2 = power2.lock().await;
            guard2.write_crypto_cfg(3, 4096).unwrap();
            assert!(processor2.controller().is_crypto_slot_configured(3));
            guard2.block_register_access();
            phy_powered.store(false, Ordering::Release);
            guard2.set_state(sleep_state, false);
            guard2.crypto_slots.insert(3, 4096);
            let (crypto_proxy2, mut crypto_stream2) =
                create_proxy_and_stream::<finlineencryption::ControllerMarker>();

            UfsDriver::prepare_phy_for_stop(&mut guard2).await;
            let quiesced2 = guard2.quiesce().await.is_ok();
            assert!(!quiesced2);
            assert_eq!(processor2.controller().with_mmio_unchecked(|m| m.unpowered_accesses()), 0);
            assert!(!processor2.controller().is_crypto_slot_configured(3));

            UfsDriver::finalize_crypto_on_stop(quiesced2, Some(crypto_proxy2));

            let mut next_req = Box::pin(crypto_stream2.next());
            assert!(
                poll!(next_req.as_mut()).is_pending(),
                "Controller channel must remain open when quiesce() fails on stop"
            );
            drop(guard2);
            drop(power2);
            phy_task2.await;
        }

        // 3. Stop while already in PowerState::PowerDown must NOT wake PHY (leaving flash rails
        //    off) and must drop ControllerProxy normally so channel close triggers cleanup.
        let (_vmo3, processor3) = create_test_processor();
        let phy_pd_calls = Arc::new(Mutex::new(Vec::new()));
        let phy_pd_calls_srv = Arc::clone(&phy_pd_calls);
        let (phy_pd_proxy, mut phy_pd_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
        let phy_pd_task = fasync::Task::local(async move {
            while let Some(Ok(req)) = phy_pd_stream.next().await {
                match req {
                    fufs_phy::UfsPhyRequest::SetPowerState { state, responder } => {
                        phy_pd_calls_srv.lock().push(state);
                        responder.send(Ok(())).unwrap();
                    }
                    other => panic!("Unexpected UfsPhy request {other:?}"),
                }
            }
        });
        let (crypto_proxy3, mut crypto_stream3) =
            create_proxy_and_stream::<finlineencryption::ControllerMarker>();
        let power3 = PowerControl::new(
            DeviceManager::new(HostQuirks::for_pdev()),
            Arc::clone(&processor3),
            Some(phy_pd_proxy),
            (),
        );
        let mut guard3 = power3.lock().await;
        guard3.power_off_after(|m| HostControllerEnableReg::from_raw(0).write(m));
        guard3.set_state(PowerState::PowerDown, false);
        guard3.crypto_slots.insert(6, 4096);

        UfsDriver::prepare_phy_for_stop(&mut guard3).await;
        let quiesced3 = guard3.quiesce().await.is_ok();
        assert!(quiesced3);
        UfsDriver::finalize_crypto_on_stop(quiesced3, Some(crypto_proxy3));

        assert!(phy_pd_calls.lock().is_empty(), "PowerDown stop must not wake PHY");
        assert!(
            crypto_stream3.next().await.is_none(),
            "PowerDown stop must close Controller channel cleanly"
        );
        drop(guard3);
        drop(power3);
        phy_pd_task.await;
    }
}
