// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! NVMe controller initialization, Admin command execution, Inspect reporting, and teardown.

use crate::commands::{
    Completion, IdentifyActiveNamespaces, IdentifyController, IdentifyNamespace, Oacs, Oncs,
    Submission,
};
use crate::inspect::{record_bools, record_ints, record_uints};
use crate::io_processor::{
    IoInterruptThread, IoIrqContext, IoProcessor, IoProcessorDropGuard, IoWatchdogConfig,
    MIN_CONTROLLER_TIMEOUT_MS, RESET_POLL_INTERVAL, map_fidl_err, run_io_watchdog,
    set_bus_mastering, wait_for_reset,
};
use crate::namespace::{ControllerLimits, IoDispatcher, NamespaceServer};
use crate::queue_pair::{CompletionEvent, DataDirection, DataTransfer, QueuePair};
use crate::registers::{
    AdminCompletionQueueBaseReg, AdminQueueAttributesReg, AdminSubmissionQueueBaseReg,
    ArbitrationMechanism, CapabilityReg, ControllerConfigReg, IoCommandSet, NVME_REG_DOORBELL_BASE,
    NvmeRegisterBlock, ShutdownNotification, ShutdownStatus, VersionReg,
};
use fidl_next::Client;
use fidl_next_fuchsia_hardware_pci::{self as fpci, InterruptMode};
use fuchsia_async::{self as fasync, Scope, Timer};
use fuchsia_inspect::{Inspector, Node as InspectNode, UintProperty};
use fuchsia_sync::Mutex;
use futures::channel::oneshot;
use log::{debug, error, info, trace, warn};
use mmio::{Mmio, MmioSplit};
use std::mem::size_of;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use zerocopy::{FromBytes, IntoBytes};
use zx::{BootDuration, BootInstant, Bti, Interrupt, Rights, Status, Vmo, system_get_page_size};

#[cfg(test)]
pub use crate::testing::map_fake_bar0 as map_bar0;

/// Maximum number of active namespaces bound per controller (matching C++ `kMaxNamespacesToBind`).
const MAX_NAMESPACES_TO_BIND: usize = 4;

/// Maximum entries in the Admin Submission and Completion Queues (1 page SQ + 1 page CQ at 4 KiB).
const ADMIN_QUEUE_MAX_ENTRIES: u32 = 64;

/// Maximum entries in the I/O Submission and Completion Queues (4-page 16 KiB SQ + 1-page 4 KiB
/// CQ at 4 KiB page size).
const MAX_IO_QUEUE_ENTRIES: u32 = 256;

/// Byte length of all 4 KiB NVMe Identify data structures (NVMe Base Spec 2.0, section 5.17).
const IDENTIFY_DATA_BYTES: usize = 4096;

/// Minimum Admin and I/O command timeout diagnostic floor in milliseconds (`10 s`).
const MIN_ADMIN_COMMAND_TIMEOUT_MS: u64 = 10_000;

/// Polling interval while waiting for synchronous Admin Queue completions (`1 ms`).
const ADMIN_POLL_INTERVAL: BootDuration = BootDuration::from_millis(1);

/// PCI BAR index holding NVMe controller registers and doorbells (`MLBAR`/`MUBAR`, BAR 0).
pub const NVME_PCI_BAR: u32 = 0;

/// BAR 0 MMIO region type (splittable and `Send`).
#[cfg(not(test))]
pub type DriverMmio = mmio::region::MmioRegion<mmio::vmo::VmoMemory, Arc<mmio::vmo::VmoMemory>>;

#[cfg(test)]
pub type DriverMmio = crate::testing::FakeMmio;

/// Maps the BAR 0 VMO of the controller for MMIO access.
#[cfg(not(test))]
pub fn map_bar0(vmo: Vmo, size: u64) -> Result<DriverMmio, Status> {
    let size = usize::try_from(size).map_err(|_| Status::OUT_OF_RANGE)?;
    Ok(mmio::vmo::VmoMapping::map(0, size, vmo)?.into_split_send())
}

async fn set_interrupt_mode(
    pci: &Client<fpci::Device>,
    mode: InterruptMode,
    requested_irq_count: u32,
) -> Result<(), Status> {
    pci.set_interrupt_mode(mode, requested_irq_count).await.map_err(map_fidl_err)??;
    Ok(())
}

/// Hardware resources acquired prior to controller reset.
pub struct AcquiredResources {
    pub pci: Client<fpci::Device>,
    pub bar0_mmio: DriverMmio,
    pub bti: Bti,
}

/// Doorbell and IRQ parameters passed into [`NvmeController::finish_init`].
struct InitIoSetup {
    admin_doorbells: DriverMmio,
    io_doorbells: DriverMmio,
    irq: Interrupt,
}

struct RunningIoWorker {
    irq_thread: IoInterruptThread,
    shutdown_tx: oneshot::Sender<()>,
    watchdog: fasync::Task<()>,
}

/// Mutable lifecycle state used during teardown.
struct LifecycleState {
    io_worker: Option<RunningIoWorker>,
    pending_io_queue: Option<QueuePair<DriverMmio>>,
    bus_master_enabled: bool,
    torn_down: bool,
}

/// Core NVMe controller state shared between `NvmeDriver` and unit tests.
pub struct NvmeController {
    pci: Client<fpci::Device>,
    bti: Bti,
    regs: Arc<Mutex<NvmeRegisterBlock<DriverMmio>>>,
    admin_queue: futures::lock::Mutex<Option<QueuePair<DriverMmio>>>,
    lifecycle: futures::lock::Mutex<LifecycleState>,
    driver_shutdown: AtomicBool,
    hw_halted: AtomicBool,
    dma_halted_on_teardown: AtomicBool,
    admin_timeout: BootDuration,
    limits: ControllerLimits,
    irq_mode: InterruptMode,
    io_irq_vector: u32,
    worker_scope: Scope,
    namespaces: Vec<(u32, Arc<NamespaceServer>)>,
    io_processor: Arc<IoProcessor<DriverMmio>>,
    inspector: Inspector,
    nvme_inspect: InspectNode,
    interrupt_count: Arc<UintProperty>,
}

impl Drop for NvmeController {
    fn drop(&mut self) {
        self.driver_shutdown.store(true, Ordering::Release);
        self.io_processor.abort_for_unclean_drop();
        if !self.hw_halted.swap(true, Ordering::AcqRel) {
            let mut regs = self.regs.lock();
            let csts = regs.csts().read();
            if !csts.is_removed() {
                let mut cc = regs.cc().read();
                if cc.enabled() {
                    cc.set_shutdown_notification(ShutdownNotification::None);
                    cc.set_enabled(false);
                    regs.cc_mut().write(cc);
                }
            }
        }
    }
}

fn check_min_max_size(
    name: &str,
    our_size: usize,
    min_size: usize,
    max_size: usize,
) -> Result<(), Status> {
    if our_size < min_size {
        error!("{name} size is too small (ours: {our_size}, min: {min_size})");
        return Err(Status::NOT_SUPPORTED);
    }
    if our_size > max_size {
        error!("{name} size is too large (ours: {our_size}, max: {max_size})");
        return Err(Status::NOT_SUPPORTED);
    }
    Ok(())
}

fn decode_ascii_field(bytes: &[u8]) -> String {
    let nul_pos = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..nul_pos]).into_owned()
}

fn populate_version_inspect(version_reg: VersionReg, inspect_node: &InspectNode) {
    let version = inspect_node.create_child("version");
    record_ints(
        &version,
        &[
            ("major", i64::from(version_reg.major())),
            ("minor", i64::from(version_reg.minor())),
            ("tertiary", i64::from(version_reg.tertiary())),
        ],
    );
    inspect_node.record(version);
}

fn populate_capabilities_inspect(
    caps_reg: CapabilityReg,
    version_reg: VersionReg,
    inspect_node: &InspectNode,
) {
    let caps = inspect_node.create_child("capabilities");
    if version_reg >= VersionReg::from_parts(1, 4, 0) {
        record_bools(
            &caps,
            &[
                (
                    "controller_ready_independent_media_supported",
                    caps_reg.controller_ready_independent_media_supported(),
                ),
                (
                    "controller_ready_with_media_supported",
                    caps_reg.controller_ready_with_media_supported(),
                ),
            ],
        );
    }
    record_bools(
        &caps,
        &[
            ("subsystem_shutdown_supported", caps_reg.subsystem_shutdown_supported()),
            ("controller_memory_buffer_supported", caps_reg.controller_memory_buffer_supported()),
            ("persistent_memory_region_supported", caps_reg.persistent_memory_region_supported()),
            ("boot_partition_support", caps_reg.boot_partition_support()),
            ("no_io_command_set_support", caps_reg.no_io_command_set_support()),
            ("identify_io_command_set_support", caps_reg.identify_io_command_set_support()),
            ("nvm_command_set_support", caps_reg.nvm_command_set_support()),
            ("nvm_subsystem_reset_supported", caps_reg.nvm_subsystem_reset_supported()),
            (
                "vendor_specific_arbitration_supported",
                caps_reg.vendor_specific_arbitration_supported(),
            ),
            (
                "weighted_round_robin_arbitration_supported",
                caps_reg.weighted_round_robin_arbitration_supported(),
            ),
            ("contiguous_queues_required", caps_reg.contiguous_queues_required()),
        ],
    );
    record_ints(
        &caps,
        &[
            ("memory_page_size_max_bytes", i64::from(caps_reg.memory_page_size_max_bytes())),
            ("memory_page_size_min_bytes", i64::from(caps_reg.memory_page_size_min_bytes())),
            ("controller_power_scope", i64::from(caps_reg.controller_power_scope())),
            ("doorbell_stride_bytes", caps_reg.doorbell_stride_bytes() as i64),
            ("ready_timeout_ms", i64::from(caps_reg.timeout_ms())),
            ("max_queue_entries", i64::from(caps_reg.max_queue_entries())),
        ],
    );
    inspect_node.record(caps);
}

fn populate_controller_inspect(
    identify: &IdentifyController,
    max_data_transfer_bytes: u32,
    atomic_write_unit_normal: u32,
    atomic_write_unit_power_fail: u32,
    volatile_write_cache_present: bool,
    volatile_write_cache_enabled: bool,
    inspect_node: &InspectNode,
) {
    let model_number = decode_ascii_field(&identify.model_number);
    let serial_number = decode_ascii_field(&identify.serial_number);
    let firmware_rev = decode_ascii_field(&identify.firmware_rev);
    info!("Model number:  '{model_number}'");
    info!("Firmware rev.: '{firmware_rev}'");

    let oacs = identify.oacs_flags();
    let oncs = identify.oncs_flags();

    let ctrl = inspect_node.create_child("controller");
    ctrl.record_string("model_number", model_number);
    ctrl.record_string("serial_number", serial_number);
    ctrl.record_string("firmware_rev", firmware_rev);
    record_ints(
        &ctrl,
        &[
            ("max_outstanding_commands", i64::from(identify.max_cmd)),
            ("num_namespaces", i64::from(identify.num_namespaces)),
            ("max_allowed_namespaces", i64::from(identify.max_allowed_namespaces)),
            ("max_data_transfer_bytes", i64::from(max_data_transfer_bytes)),
            ("sanitize_caps", i64::from(identify.sanicap & 0x7)),
            ("abort_command_limit", i64::from(identify.acl) + 1),
            ("asynch_event_req_limit", i64::from(identify.aerl) + 1),
            ("firmware_slots", i64::from((identify.frmw >> 1) & 0x7)),
            ("host_buffer_min_pages", i64::from(identify.hmmin)),
            ("host_buffer_preferred_pages", i64::from(identify.hmpre)),
            ("capacity_total", identify.tnvmcap[0] as i64),
            ("capacity_unalloc", identify.unvmcap[0] as i64),
            ("atomic_write_unit_normal_blocks", i64::from(atomic_write_unit_normal)),
            ("atomic_write_unit_power_fail_blocks", i64::from(atomic_write_unit_power_fail)),
        ],
    );
    record_bools(
        &ctrl,
        &[
            ("sgl_support", (identify.sgl_support & 3) != 0),
            ("firmware_reset", (identify.frmw & (1 << 4)) == 0),
            ("firmware_slot1ro", (identify.frmw & 1) != 0),
            ("volatile_write_cache_present", volatile_write_cache_present),
            ("volatile_write_cache_enabled", volatile_write_cache_enabled),
            ("doorbell_buffer_config", oacs.contains(Oacs::DOORBELL_BUFFER_CONFIG)),
            ("virtualization_management", oacs.contains(Oacs::VIRTUALIZATION_MANAGEMENT)),
            ("nvme_mi_send_recv", oacs.contains(Oacs::NVME_MI)),
            ("directive_send_recv", oacs.contains(Oacs::DIRECTIVES)),
            ("device_self_test", oacs.contains(Oacs::DEVICE_SELF_TEST)),
            ("namespace_management", oacs.contains(Oacs::NAMESPACE_MANAGEMENT)),
            ("firmware_download_commit", oacs.contains(Oacs::FIRMWARE)),
            ("format_nvm", oacs.contains(Oacs::FORMAT_NVM)),
            ("security_send_recv", oacs.contains(Oacs::SECURITY)),
            ("timestamp", oncs.contains(Oncs::TIMESTAMP)),
            ("reservations", oncs.contains(Oncs::RESERVATIONS)),
            ("save_select_nonzero", oncs.contains(Oncs::SAVE_SELECT_NONZERO)),
            ("write_uncorrectable", oncs.contains(Oncs::WRITE_UNCORRECTABLE)),
            ("compare", oncs.contains(Oncs::COMPARE)),
        ],
    );
    inspect_node.record(ctrl);
}

async fn configure_single_interrupt_mode(
    pci: &Client<fpci::Device>,
) -> Result<InterruptMode, Status> {
    let modes = pci.get_interrupt_modes().await.map_err(map_fidl_err)?.modes;
    let candidates = [
        (InterruptMode::MsiX, u32::from(modes.msix_count)),
        (InterruptMode::Msi, u32::from(modes.msi_count)),
        (InterruptMode::Legacy, u32::from(modes.has_legacy)),
    ];
    for (mode, count) in candidates {
        if count >= 1 && set_interrupt_mode(pci, mode, 1).await.is_ok() {
            return Ok(mode);
        }
    }
    Err(Status::NOT_SUPPORTED)
}

async fn map_interrupt(pci: &Client<fpci::Device>, which_irq: u32) -> Result<Interrupt, Status> {
    Ok(pci.map_interrupt(which_irq).await.map_err(map_fidl_err)??.interrupt)
}

async fn configure_interrupt(
    pci: &Client<fpci::Device>,
    inspect_node: &InspectNode,
) -> Result<(InterruptMode, u32, Interrupt), Status> {
    // Request 2 MSI-X vectors first so Admin CQ (queue 0, vector 0) and IO CQ (queue 1, vector 1)
    // do not share vector 0, without downgrading a 1-vector MSI-X device to 2-vector MSI. Fall back
    // to 1 shared vector (MSI-X, MSI, or legacy) when 2 MSI-X vectors are unavailable.
    let (irq_mode, io_irq_vector) = match set_interrupt_mode(pci, InterruptMode::MsiX, 2).await {
        Ok(()) => (InterruptMode::MsiX, 1u32),
        Err(_) => {
            let mode = configure_single_interrupt_mode(pci).await.inspect_err(|status| {
                error!("Failed to configure interrupt mode: {status}");
            })?;
            (mode, 0u32)
        }
    };

    info!("Configured interrupt mode {irq_mode:?} with IO IRQ vector {io_irq_vector}");
    record_uints(
        inspect_node,
        &[
            ("interrupt_mode", u64::from(u8::from(irq_mode))),
            ("io_irq_vector", u64::from(io_irq_vector)),
        ],
    );

    let irq = match map_interrupt(pci, io_irq_vector).await {
        Ok(irq) => irq,
        Err(status) => {
            error!("Failed to map interrupt vector {io_irq_vector}: {status}");
            if let Err(irq_status) = set_interrupt_mode(pci, InterruptMode::Disabled, 0).await {
                warn!("Failed to disable interrupt mode after interrupt map error: {irq_status}");
            }

            // Configuring MSI/MSI-X may have enabled PCI bus mastering in the PCI bus driver.
            if let Err(bm_status) = set_bus_mastering(pci, false).await {
                warn!("Failed to disable PCI bus mastering after interrupt map error: {bm_status}");
            }
            return Err(status);
        }
    };
    Ok((irq_mode, io_irq_vector, irq))
}

impl NvmeController {
    /// Initializes the NVMe controller, creates Admin and I/O queues, discovers active namespaces,
    /// and populates Inspect properties. Cleans up hardware state automatically on any failure.
    pub async fn init(resources: AcquiredResources) -> Result<Arc<Self>, Status> {
        let AcquiredResources { pci, mut bar0_mmio, bti } = resources;
        if bar0_mmio.len() < NVME_REG_DOORBELL_BASE {
            error!(
                "BAR 0 MMIO region ({} bytes) is smaller than minimum {}",
                bar0_mmio.len(),
                NVME_REG_DOORBELL_BASE
            );
            return Err(Status::OUT_OF_RANGE);
        }

        let ctrl_mmio =
            bar0_mmio.try_split_off(NVME_REG_DOORBELL_BASE).map_err(|_| Status::OUT_OF_RANGE)?;
        let regs = Arc::new(Mutex::new(NvmeRegisterBlock::new(ctrl_mmio)));

        let initial_csts = regs.lock().csts().read();
        if initial_csts.is_removed() {
            error!("Controller not present during initialization (CSTS={:#x})", initial_csts.0);
            return Err(Status::IO_NOT_PRESENT);
        }

        let version_reg = regs.lock().vs().read();
        let mut caps_reg = regs.lock().cap().read();
        let qp_doorbell_bytes = caps_reg.queue_pair_doorbell_bytes();
        if bar0_mmio.len() < 2 * qp_doorbell_bytes {
            error!(
                "BAR 0 doorbell region ({} bytes) cannot fit Admin and IO queue doorbells ({} bytes)",
                bar0_mmio.len(),
                2 * qp_doorbell_bytes
            );
            return Err(Status::OUT_OF_RANGE);
        }

        let inspector = Inspector::default();
        let nvme_inspect = inspector.root().create_child("nvme");
        let interrupt_count = Arc::new(nvme_inspect.create_uint("interrupt_count", 0));
        populate_version_inspect(version_reg, &nvme_inspect);
        populate_capabilities_inspect(caps_reg, version_reg, &nvme_inspect);

        let page_size = system_get_page_size() as usize;
        check_min_max_size(
            "System page",
            page_size,
            caps_reg.memory_page_size_min_bytes() as usize,
            caps_reg.memory_page_size_max_bytes() as usize,
        )?;

        if !caps_reg.nvm_command_set_support() {
            error!("Controller does not support the NVM command set (CAP.CSS)");
            return Err(Status::NOT_SUPPORTED);
        }

        // Disable/reset the controller before enabling PCI bus mastering or configuring interrupts
        // so a controller left active by firmware cannot DMA into reclaimed memory or fire stale
        // interrupts.
        {
            let mut regs_guard = regs.lock();
            let mut initial_cc = regs_guard.cc().read();
            let cur_csts = regs_guard.csts().read();
            if cur_csts.is_removed() {
                error!("Controller surprise-removed prior to initial reset");
                return Err(Status::IO_NOT_PRESENT);
            }
            if cur_csts.ready() || initial_cc.enabled() {
                debug!("Controller is already enabled, resetting it");
                initial_cc.set_shutdown_notification(ShutdownNotification::None);
                initial_cc.set_enabled(false);
                regs_guard.cc_mut().write(initial_cc);
            }
        }
        wait_for_reset(false, caps_reg, &regs).await?;

        // SAFETY: `CC.EN` was cleared and `wait_for_reset(false, ...)` observed `CSTS.RDY == 0`
        // on a present controller (and PCI bus mastering has not been enabled yet), so the
        // controller is not performing DMA to any pages quarantined by a previous driver instance.
        if let Err(status) = unsafe { bti.release_quarantine() } {
            warn!("Failed to release stale BTI quarantine during init: {status}");
        }

        let (irq_mode, io_irq_vector, irq) = configure_interrupt(&pci, &nvme_inspect).await?;

        // From this point on, MSI/MSI-X or bus mastering may be active and DMA queues may be
        // pinned; construct `NvmeController` early so any subsequent error runs `teardown()`.
        let admin_doorbells =
            bar0_mmio.try_split_off(qp_doorbell_bytes).map_err(|_| Status::OUT_OF_RANGE)?;
        let io_doorbells =
            bar0_mmio.try_split_off(qp_doorbell_bytes).map_err(|_| Status::OUT_OF_RANGE)?;

        let worker_scope = Scope::new_with_name("nvme-io");
        let admin_timeout = BootDuration::from_millis(
            caps_reg.controller_timeout_ms().max(MIN_ADMIN_COMMAND_TIMEOUT_MS) as i64,
        );
        let io_processor = IoProcessor::new(admin_timeout);

        let mut controller = Self {
            pci,
            bti,
            regs,
            admin_queue: futures::lock::Mutex::new(None),
            lifecycle: futures::lock::Mutex::new(LifecycleState {
                io_worker: None,
                pending_io_queue: None,
                bus_master_enabled: false,
                torn_down: false,
            }),
            driver_shutdown: AtomicBool::new(false),
            hw_halted: AtomicBool::new(false),
            dma_halted_on_teardown: AtomicBool::new(false),
            admin_timeout,
            limits: ControllerLimits {
                max_data_transfer_bytes: None,
                atomic_write_unit_normal: 1,
                atomic_write_unit_power_fail: 1,
            },
            irq_mode,
            io_irq_vector,
            worker_scope,
            namespaces: Vec::new(),
            io_processor,
            inspector,
            nvme_inspect,
            interrupt_count,
        };

        if let Err(status) = controller
            .finish_init(&mut caps_reg, InitIoSetup { admin_doorbells, io_doorbells, irq })
            .await
        {
            error!("NVMe controller initialization failed: {status}");
            controller.teardown().await;
            return Err(status);
        }

        Ok(Arc::new(controller))
    }

    /// Creates an [`IoProcessorDropGuard`] tied to this controller's [`IoProcessor`].
    pub fn create_drop_guard(&self) -> IoProcessorDropGuard<DriverMmio> {
        IoProcessorDropGuard::new(Arc::clone(&self.io_processor))
    }

    pub fn io_processor(&self) -> &Arc<IoProcessor<DriverMmio>> {
        &self.io_processor
    }

    pub fn inspector(&self) -> &Inspector {
        &self.inspector
    }

    pub fn is_removed_or_fatal(&self) -> bool {
        let csts = self.regs.lock().csts().read();
        csts.is_removed() || csts.controller_fatal_status()
    }

    async fn finish_init(
        &mut self,
        caps_reg: &mut CapabilityReg,
        io_setup: InitIoSetup,
    ) -> Result<(), Status> {
        let InitIoSetup { admin_doorbells, io_doorbells, irq } = io_setup;
        set_bus_mastering(&self.pci, true).await.inspect_err(|status| {
            error!("Failed to enable PCI bus mastering: {status}");
        })?;
        self.lifecycle.get_mut().bus_master_enabled = true;

        let doorbell_stride = caps_reg.doorbell_stride_bytes();
        let admin_queue = QueuePair::new(
            &self.bti,
            0,
            ADMIN_QUEUE_MAX_ENTRIES,
            admin_doorbells,
            doorbell_stride,
            false,
        )
        .inspect_err(|status| {
            error!("Failed to set up admin queue: {status}");
        })?;

        let admin_cq_phys = admin_queue.completion_queue().device_address() as u64;
        let admin_sq_phys = admin_queue.submission_queue().device_address() as u64;
        let admin_cq_size = u16::try_from(admin_queue.completion_queue().entry_count() - 1)
            .map_err(|_| Status::OUT_OF_RANGE)?;
        let admin_sq_size = u16::try_from(admin_queue.submission_queue().entry_count() - 1)
            .map_err(|_| Status::OUT_OF_RANGE)?;
        {
            let mut regs = self.regs.lock();
            let mut aqa = AdminQueueAttributesReg::default();
            aqa.set_completion_queue_size(admin_cq_size);
            aqa.set_submission_queue_size(admin_sq_size);
            regs.aqa_mut().write(aqa);
            regs.acq_mut().write(AdminCompletionQueueBaseReg::from_phys_addr(admin_cq_phys));
            regs.asq_mut().write(AdminSubmissionQueueBaseReg::from_phys_addr(admin_sq_phys));
        }
        *self.admin_queue.get_mut() = Some(admin_queue);

        let page_size = system_get_page_size() as usize;
        debug!("Enabling NVMe controller");
        {
            let mut cc = ControllerConfigReg::default();
            cc.set_controller_ready_independent_of_media(false);
            cc.set_io_completion_queue_entry_size(size_of::<Completion>().trailing_zeros() as u8);
            cc.set_io_submission_queue_entry_size(size_of::<Submission>().trailing_zeros() as u8);
            cc.set_arbitration_mechanism(ArbitrationMechanism::RoundRobin);
            cc.set_memory_page_size((page_size.trailing_zeros() - 12) as u8);
            cc.set_io_command_set(IoCommandSet::Nvm);
            cc.set_enabled(true);
            self.regs.lock().cc_mut().write(cc);
        }

        wait_for_reset(true, *caps_reg, &self.regs).await?;

        // Re-read CAP in case timeout or capabilities updated after enabling.
        *caps_reg = self.regs.lock().cap().read();
        self.admin_timeout = BootDuration::from_millis(
            caps_reg.controller_timeout_ms().max(MIN_ADMIN_COMMAND_TIMEOUT_MS) as i64,
        );
        self.io_processor.set_command_timeout(self.admin_timeout);

        let io_queue = QueuePair::new(
            &self.bti,
            1,
            caps_reg.max_queue_entries().min(MAX_IO_QUEUE_ENTRIES),
            io_doorbells,
            caps_reg.doorbell_stride_bytes(),
            true,
        )
        .inspect_err(|status| {
            error!("Failed to set up IO queue: {status}");
        })?;

        let io_sq_entries = io_queue.submission_queue().entry_count();
        let io_cq_entries = io_queue.completion_queue().entry_count();
        let io_cq_addr = io_queue.completion_queue().device_address() as u64;
        let io_sq_phys = io_queue.submission_queue().device_address() as u64;
        let io_qid = io_queue.queue_id();
        record_ints(
            &self.nvme_inspect,
            &[
                ("io_submission_queue_size", i64::from(io_sq_entries)),
                ("io_completion_queue_size", i64::from(io_cq_entries)),
            ],
        );

        // Hold `io_queue` in `lifecycle.pending_io_queue` while all bring-up Admin commands run so
        // shared vector 0 interrupts cannot wake the I/O interrupt thread during Admin bring-up,
        // while still ensuring `teardown()` unpins `io_queue` on any initialization failure.
        self.lifecycle.get_mut().pending_io_queue = Some(io_queue);

        let identify: Box<IdentifyController> =
            self.identify(Submission::identify_controller()).await.inspect_err(|status| {
                error!("Failed to identify controller: {status}");
            })?;
        check_min_max_size(
            "Submission queue entry",
            size_of::<Submission>(),
            identify.minimum_sq_entry_size(),
            identify.maximum_sq_entry_size(),
        )?;
        check_min_max_size(
            "Completion queue entry",
            size_of::<Completion>(),
            identify.minimum_cq_entry_size(),
            identify.maximum_cq_entry_size(),
        )?;
        let max_data_transfer_bytes = caps_reg.max_data_transfer_bytes(identify.max_data_transfer);
        let atomic_write_unit_normal = u32::from(identify.atomic_write_unit_normal) + 1;
        let atomic_write_unit_power_fail = u32::from(identify.atomic_write_unit_power_fail) + 1;
        let volatile_write_cache_present = (identify.vwc & 1) != 0;

        let mut volatile_write_cache_enabled = false;
        if volatile_write_cache_present {
            let vwc_cqe = self
                .do_admin_command(Submission::get_volatile_write_cache(), None)
                .await
                .inspect_err(|status| {
                    error!("Failed to get Volatile Write Cache feature: {status}");
                })?;
            volatile_write_cache_enabled = vwc_cqe.volatile_write_cache_enabled();
            let state_str = if volatile_write_cache_enabled { "enabled" } else { "disabled" };
            debug!("Volatile write cache is {state_str}");
        }

        populate_controller_inspect(
            &identify,
            max_data_transfer_bytes.map_or(0, NonZeroU32::get),
            atomic_write_unit_normal,
            atomic_write_unit_power_fail,
            volatile_write_cache_present,
            volatile_write_cache_enabled,
            &self.nvme_inspect,
        );
        drop(identify);

        self.limits = ControllerLimits {
            max_data_transfer_bytes,
            atomic_write_unit_normal,
            atomic_write_unit_power_fail,
        };

        let ioq_cqe = self
            .do_admin_command(Submission::set_io_queue_count(1, 1), None)
            .await
            .inspect_err(|status| {
                error!("Failed to set Number of Queues feature: {status}");
            })?;
        let allocated_sqs = ioq_cqe.num_submission_queues();
        let allocated_cqs = ioq_cqe.num_completion_queues();

        // NVMe Base Spec 2.0 section 5.27.1.7: 0-based `0xFFFF` (`65536` in 1-based helper) is
        // reserved.
        if !(1..65536).contains(&allocated_sqs) {
            error!("Invalid allocated IO submission queue count: {allocated_sqs}");
            return Err(Status::IO);
        }
        if !(1..65536).contains(&allocated_cqs) {
            error!("Invalid allocated IO completion queue count: {allocated_cqs}");
            return Err(Status::IO);
        }

        let io_irq_vec_u16 = u16::try_from(self.io_irq_vector).map_err(|_| Status::OUT_OF_RANGE)?;

        self.do_admin_command(
            Submission::create_io_completion_queue(
                io_qid,
                io_cq_entries,
                io_cq_addr,
                io_irq_vec_u16,
            ),
            None,
        )
        .await
        .inspect_err(|status| {
            error!("Failed to create IO completion queue: {status}");
        })?;

        self.do_admin_command(
            Submission::create_io_submission_queue(io_qid, io_sq_entries, io_sq_phys, io_qid),
            None,
        )
        .await
        .inspect_err(|status| {
            error!("Failed to create IO submission queue: {status}");
        })?;

        let active_nsids: Vec<u32> = {
            let active_namespaces: Box<IdentifyActiveNamespaces> = self
                .identify(Submission::identify_active_namespaces())
                .await
                .inspect_err(|status| {
                    error!("Failed to identify active namespace list: {status}");
                })?;
            active_namespaces.nsid.iter().copied().take_while(|&id| id != 0).collect()
        };

        let dispatcher: Arc<dyn IoDispatcher> =
            Arc::clone(&self.io_processor) as Arc<dyn IoDispatcher>;
        let mut prev_nsid = 0u32;
        for namespace_id in active_nsids {
            if namespace_id <= prev_nsid {
                error!(
                    "Controller returned non-increasing active namespace ID {namespace_id} after {prev_nsid}"
                );
                return Err(Status::IO_INVALID);
            }
            prev_nsid = namespace_id;

            if namespace_id == u32::MAX {
                error!("Attempted to create namespace with invalid broadcast id {namespace_id:#x}");
                return Err(Status::INVALID_ARGS);
            }
            if self.namespaces.len() >= MAX_NAMESPACES_TO_BIND {
                warn!(
                    "Skipping additional active namespaces after binding {}",
                    self.namespaces.len()
                );
                break;
            }

            let ns_identify: Box<IdentifyNamespace> = self
                .identify(Submission::identify_namespace(namespace_id))
                .await
                .inspect_err(|status| {
                    error!("Failed to identify namespace {namespace_id}: {status}");
                })?;

            let ns_result = NamespaceServer::new(
                namespace_id,
                &ns_identify,
                &self.limits,
                Arc::clone(&dispatcher),
                Some(&self.nvme_inspect),
            );
            drop(ns_identify);

            match ns_result {
                Ok(ns_server) => self.namespaces.push((namespace_id, ns_server)),
                Err(status) => {
                    warn!("Skipping unsupported namespace {namespace_id}: {status}");
                    continue;
                }
            }
        }

        // Install `io_queue` into `io_processor` and spawn the I/O interrupt thread only after all
        // bring-up Admin commands have completed. Duplicating `self.bti` happens before removing
        // `io_queue` from `lifecycle.pending_io_queue`, so any error leaves `io_queue` tracked for
        // `teardown()` to unpin.
        let io_bti = self.bti.duplicate_handle(Rights::SAME_RIGHTS).inspect_err(|status| {
            error!("Failed to duplicate BTI handle for IO processor: {status}");
        })?;
        let io_queue = self
            .lifecycle
            .get_mut()
            .pending_io_queue
            .take()
            .expect("pending_io_queue populated above");
        let queue_capacity = self.io_processor.install_queue(io_queue, io_bti);

        let irq_thread = IoInterruptThread::spawn(
            irq,
            IoIrqContext {
                io_processor: Arc::clone(&self.io_processor),
                regs: Arc::clone(&self.regs),
                irq_mode: self.irq_mode,
                io_irq_vector: self.io_irq_vector,
                interrupt_count: Arc::clone(&self.interrupt_count),
                queue_capacity,
            },
        )?;
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let watchdog = self.worker_scope.compute(run_io_watchdog(
            IoWatchdogConfig {
                io_processor: Arc::clone(&self.io_processor),
                regs: Arc::clone(&self.regs),
                pci: self.pci.clone(),
                caps_reg: *caps_reg,
            },
            shutdown_rx,
        ));
        self.lifecycle.get_mut().io_worker =
            Some(RunningIoWorker { irq_thread, shutdown_tx, watchdog });

        Ok(())
    }

    /// Executes an Admin `Identify` command that transfers its 4 KiB data structure into `out`.
    async fn identify_raw(&self, cmd: Submission, out: &mut [u8]) -> Result<(), Status> {
        debug_assert_eq!(out.len(), IDENTIFY_DATA_BYTES);
        let vmo = Arc::new(Vmo::create(out.len() as u64)?);
        let data = DataTransfer::vmo(&vmo, 0, out.len(), DataDirection::FromDevice);
        self.do_admin_command(cmd, Some(data)).await?;
        vmo.read(out, 0)
    }

    /// Executes an Admin `Identify` command and returns the 4 KiB data structure in a heap `Box<T>`.
    async fn identify<T: FromBytes + IntoBytes>(&self, cmd: Submission) -> Result<Box<T>, Status> {
        const { assert!(size_of::<T>() == IDENTIFY_DATA_BYTES) };
        let mut out = T::new_box_zeroed().map_err(|_| Status::NO_MEMORY)?;
        self.identify_raw(cmd, out.as_mut_bytes()).await?;
        Ok(out)
    }

    /// Executes an Admin Queue command and waits for its matching Completion Queue Entry.
    pub async fn do_admin_command(
        &self,
        submission: Submission,
        data: Option<DataTransfer<'_>>,
    ) -> Result<Completion, Status> {
        let mut admin_guard = self.admin_queue.lock().await;
        if self.driver_shutdown.load(Ordering::Acquire) {
            return Err(Status::CANCELED);
        }
        let Some(admin_queue) = admin_guard.as_mut() else {
            return Err(Status::CANCELED);
        };

        {
            let csts = self.regs.lock().csts().read();
            if csts.is_removed() {
                error!(
                    "Controller surprise-removed (CSTS={:#x}) prior to admin command submission",
                    csts.0
                );
                return Err(Status::IO_NOT_PRESENT);
            }
            if csts.controller_fatal_status() {
                error!(
                    "Controller in fatal status (CSTS={:#x}) prior to admin command submission",
                    csts.0
                );
                return Err(Status::IO);
            }
        }

        let cid = admin_queue.submit(submission, data).inspect_err(|status| {
            error!("Failed to submit admin command: {status}");
        })?;

        let deadline = BootInstant::after(self.admin_timeout);
        loop {
            if self.driver_shutdown.load(Ordering::Acquire) {
                return Err(Status::CANCELED);
            }
            match admin_queue.check_for_new_completion() {
                None => {
                    self.check_admin_wait_health(cid, deadline)?;
                    Timer::new(BootInstant::after(ADMIN_POLL_INTERVAL)).await;
                }
                Some(CompletionEvent::Unexpected { completion }) => {
                    admin_queue.ring_completion_db();
                    warn!(
                        "Ignoring invalid admin completion (cid={}) while waiting for cid={cid}",
                        completion.dw3.command_id()
                    );
                    self.check_admin_wait_health(cid, deadline)?;
                }
                Some(CompletionEvent::Completed { cid: completed_cid, completion, cleanup }) => {
                    admin_queue.ring_completion_db();
                    drop(cleanup);
                    if completed_cid != cid {
                        warn!(
                            "Ignoring mismatched admin completion cid={completed_cid} (expected cid={cid})"
                        );
                        self.check_admin_wait_health(cid, deadline)?;
                        continue;
                    }
                    if completion.is_success() {
                        trace!("Completed admin command (cid={cid}) OK");
                        return Ok(completion);
                    }
                    error!(
                        "Completed admin command (cid={cid}) with error: status_type={:#x}, status={:#x}",
                        u8::from(completion.dw3.status_code_type()),
                        completion.dw3.status_code()
                    );
                    return Err(Status::IO);
                }
            }
        }
    }

    fn check_admin_wait_health(&self, cid: u16, deadline: BootInstant) -> Result<(), Status> {
        let csts = self.regs.lock().csts().read();
        if csts.is_removed() {
            error!(
                "Controller surprise-removed (CSTS={:#x}) while waiting for admin command cid={cid}",
                csts.0
            );
            return Err(Status::IO_NOT_PRESENT);
        }
        if csts.controller_fatal_status() {
            error!(
                "Controller reported fatal status (CSTS={:#x}) while waiting for admin command cid={cid}",
                csts.0
            );
            return Err(Status::IO);
        }
        if BootInstant::get() >= deadline {
            error!(
                "Timed out after {} ms waiting for admin command completion (cid={cid})",
                self.admin_timeout.into_millis()
            );
            return Err(Status::TIMED_OUT);
        }
        Ok(())
    }

    /// Performs idempotent NVMe 2.0 section 7.6.2 normal shutdown, disables the controller and PCI
    /// bus mastering, and cancels/unpins (or quarantines) all remaining Admin and I/O DMA buffers
    /// and requests.
    pub async fn teardown(&self) {
        self.stop_controller(false).await;
    }

    /// Stops the I/O interrupt thread and watchdog, optionally deletes I/O Submission and
    /// Completion Queues over the Admin Queue when all I/O drained cleanly and hardware is healthy,
    /// and executes controller shutdown and DMA teardown.
    pub async fn stop_controller(&self, delete_io_queues_if_healthy: bool) {
        let mut lifecycle = self.lifecycle.lock().await;
        if lifecycle.torn_down {
            return;
        }
        lifecycle.torn_down = true;
        self.io_processor.close_submissions();
        if !delete_io_queues_if_healthy {
            self.io_processor.quarantine_mapper_allocator();
        }

        if let Some(worker) = lifecycle.io_worker.take() {
            worker.irq_thread.stop().await;
            let _: Result<(), ()> = worker.shutdown_tx.send(());
            worker.watchdog.await;
        }

        // Harvest any completions the controller already posted before shutting it down.
        self.io_processor.drain_completions(&mut Vec::new());

        // Per NVMe Base Spec 2.0 section 7.6.2, when stopping cleanly with the I/O interrupt thread
        // joined, `closed == true`, and zero I/O commands remaining, delete all I/O Submission
        // Queues followed by I/O Completion Queues prior to setting `CC.SHN = Normal`.
        let io_qid_for_delete = if delete_io_queues_if_healthy {
            self.io_processor.drained_queue_id_if_healthy()
        } else {
            None
        };
        if io_qid_for_delete.is_none() {
            self.io_processor.quarantine_mapper_allocator();
        }

        if let Some(io_qid) = io_qid_for_delete {
            let healthy = {
                let regs = self.regs.lock();
                let cc = regs.cc().read();
                let csts = regs.csts().read();
                cc.enabled()
                    && csts.ready()
                    && !csts.is_removed()
                    && !csts.controller_fatal_status()
            };
            if healthy {
                match self
                    .do_admin_command(Submission::delete_io_submission_queue(io_qid), None)
                    .await
                {
                    Ok(_) => {
                        if let Err(status) = self
                            .do_admin_command(Submission::delete_io_completion_queue(io_qid), None)
                            .await
                        {
                            warn!(
                                "Failed to delete IO completion queue {io_qid} during stop: {status}"
                            );
                        }
                    }
                    Err(status) => {
                        warn!(
                            "Failed to delete IO submission queue {io_qid} during stop: {status}"
                        );
                    }
                }
            }
        }

        self.driver_shutdown.store(true, Ordering::Release);
        let mut admin_guard = self.admin_queue.lock().await;

        let (cc, csts, caps_reg) = {
            let regs = self.regs.lock();
            (regs.cc().read(), regs.csts().read(), regs.cap().read())
        };
        if !csts.is_removed() && cc.enabled() && csts.ready() && !csts.controller_fatal_status() {
            // NVMe Base Spec 2.0 section 7.6.2: issue normal shutdown notification and wait for
            // CSTS.SHST == Complete prior to disabling the controller and PCI bus mastering.
            let mut normal_cc = cc;
            normal_cc.set_shutdown_notification(ShutdownNotification::Normal);
            self.regs.lock().cc_mut().write(normal_cc);

            let timeout_ms = caps_reg.controller_timeout_ms().max(MIN_CONTROLLER_TIMEOUT_MS);
            let timeout = BootDuration::from_millis(timeout_ms as i64);
            let deadline = BootInstant::after(timeout);
            loop {
                let cur_csts = self.regs.lock().csts().read();
                if cur_csts.is_removed() {
                    error!(
                        "Controller surprise-removed (CSTS={:#x}) during normal shutdown",
                        cur_csts.0
                    );
                    break;
                }
                if cur_csts.shutdown_status() == ShutdownStatus::Complete
                    || cur_csts.controller_fatal_status()
                {
                    break;
                }
                if BootInstant::get() >= deadline {
                    error!(
                        "Timed out after {timeout_ms} ms waiting for controller normal shutdown (CSTS={:#x})",
                        cur_csts.0
                    );
                    break;
                }
                Timer::new(BootInstant::after(RESET_POLL_INTERVAL)).await;
            }
        }

        let watchdog_bme_disabled = self.io_processor.watchdog_bme_disabled();
        let mut rdy_cleared = false;
        {
            let (mut cur_cc, cur_csts) = {
                let regs = self.regs.lock();
                (regs.cc().read(), regs.csts().read())
            };
            if cur_csts.is_removed() {
                error!(
                    "Controller surprise-removed (CSTS={:#x}); skipping CC.EN reset wait",
                    cur_csts.0
                );
            } else if !cur_cc.enabled() && !cur_csts.ready() {
                rdy_cleared = true;
            } else if !cur_cc.enabled() && watchdog_bme_disabled {
                debug!(
                    "Skipping redundant CC.EN reset wait because watchdog already cleared CC.EN and disabled PCI bus mastering"
                );
            } else {
                cur_cc.set_shutdown_notification(ShutdownNotification::None);
                cur_cc.set_enabled(false);
                self.regs.lock().cc_mut().write(cur_cc);
                rdy_cleared = wait_for_reset(false, caps_reg, &self.regs).await.is_ok();
                if rdy_cleared {
                    let after_csts = self.regs.lock().csts().read();
                    if after_csts.is_removed() || after_csts.ready() {
                        rdy_cleared = false;
                    }
                }
            }
        }
        self.hw_halted.store(true, Ordering::Release);

        if self.irq_mode != InterruptMode::Disabled
            && let Err(status) = set_interrupt_mode(&self.pci, InterruptMode::Disabled, 0).await
        {
            warn!("Failed to disable PCI interrupt mode during teardown: {status}");
        }

        // Configuring MSI/MSI-X in the PCI bus driver also enables bus mastering prior to
        // `set_bus_mastering(true)`, so disable bus mastering whenever interrupts were configured.
        let bme_disabled =
            if lifecycle.bus_master_enabled || self.irq_mode != InterruptMode::Disabled {
                match set_bus_mastering(&self.pci, false).await {
                    Ok(()) => {
                        lifecycle.bus_master_enabled = false;
                        true
                    }
                    Err(status) => {
                        error!("Failed to disable PCI bus mastering during teardown: {status}");
                        watchdog_bme_disabled
                    }
                }
            } else {
                true
            };

        let dma_halted = rdy_cleared || bme_disabled;

        let (io_queue, remaining_in_flight) = self.io_processor.take_for_teardown();

        if let Some(mut io_queue) = io_queue {
            if dma_halted {
                // SAFETY: `self.io_processor.close_submissions()` set `closed = true`, the I/O
                // interrupt thread has exited, and `io_queue` was removed from `IoProcessorState`,
                // so no new I/O commands can be submitted, and controller DMA has ceased because
                // either `CC.EN` was cleared and `CSTS.RDY == 0` was observed on a present
                // controller (`rdy_cleared`), or PCI Bus Master Enable was cleared via
                // `set_bus_mastering(false)` (`bme_disabled`).
                let _: usize = unsafe { io_queue.cancel_all() };

                // SAFETY: As above, no further I/O commands can be submitted and controller DMA to
                // the I/O submission/completion rings, PRP lists, and data buffers has ceased.
                unsafe {
                    io_queue.unpin();
                }
            } else {
                error!(
                    "Skipping IO queue unpin because neither CSTS.RDY clear nor PCI BME disable succeeded; quarantining PMTs"
                );

                // Dropping `io_queue` without `cancel_all`/`unpin` closes all `Pmt` handles into
                // Zircon BTI quarantine rather than unpinning active IOMMU mappings.
                drop(io_queue);
            }
        }
        if !dma_halted {
            self.io_processor.quarantine_mapper_allocator();
        }
        self.io_processor.complete_failed_batch(remaining_in_flight, Status::PEER_CLOSED);
        self.io_processor.release_mapper_allocator();

        if let Some(pending_io_queue) = lifecycle.pending_io_queue.take() {
            if dma_halted {
                // SAFETY: `pending_io_queue` was never exposed to I/O sessions, and controller DMA
                // has ceased (`rdy_cleared || bme_disabled`), so hardware cannot access its rings
                // or PRP buffers.
                unsafe {
                    pending_io_queue.unpin();
                }
            } else {
                error!(
                    "Skipping pending IO queue unpin because DMA halt could not be confirmed; \
                     quarantining PMTs"
                );
                drop(pending_io_queue);
            }
        }

        if let Some(mut admin_queue) = admin_guard.take() {
            if dma_halted {
                // SAFETY: `self.admin_queue` is locked after `driver_shutdown` was set, so no new
                // admin commands can be submitted, and controller DMA has ceased
                // (`rdy_cleared || bme_disabled`).
                unsafe {
                    let _: usize = admin_queue.cancel_all();
                    admin_queue.unpin();
                }
            } else {
                error!(
                    "Skipping Admin queue unpin because neither CSTS.RDY clear nor PCI BME \
                     disable succeeded; quarantining PMTs"
                );
                drop(admin_queue);
            }
        }

        if dma_halted {
            self.dma_halted_on_teardown.store(true, Ordering::Release);
            self.release_bti_quarantine();
        }
    }

    /// Sweeps any quarantined PMTs on `self.bti` once [`Self::stop_controller`] has confirmed that
    /// hardware DMA ceased (`rdy_cleared || bme_disabled`). No-op if DMA halt was not confirmed.
    pub fn release_bti_quarantine(&self) {
        if !self.dma_halted_on_teardown.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: `self.dma_halted_on_teardown` is stored as `true` (with `Release` ordering) only
        // in `stop_controller` after confirming `rdy_cleared || bme_disabled` and closing/unpinning
        // all queues and submissions, so hardware is permanently halted and cannot perform DMA to
        // any pages on `self.bti`.
        if let Err(status) = unsafe { self.bti.release_quarantine() } {
            warn!("Failed to release BTI quarantine during teardown: {status}");
        }
    }

    /// Returns the discovered `(namespace_id, NamespaceServer)` list.
    pub fn namespaces(&self) -> &[(u32, Arc<NamespaceServer>)] {
        &self.namespaces
    }

    /// Configured PCI [`InterruptMode`].
    #[cfg(test)]
    pub fn irq_mode(&self) -> InterruptMode {
        self.irq_mode
    }

    /// Configured I/O Completion Queue interrupt vector (`1` for 2-vector MSI-X, `0` otherwise).
    #[cfg(test)]
    pub fn io_irq_vector(&self) -> u32 {
        self.io_irq_vector
    }

    #[cfg(test)]
    pub async fn submit_admin_for_test(&self, submission: Submission) -> Result<u16, Status> {
        let mut admin_guard = self.admin_queue.lock().await;
        let admin_queue = admin_guard.as_mut().ok_or(Status::CANCELED)?;
        admin_queue.submit(submission, None)
    }

    #[cfg(test)]
    pub async fn admin_in_flight_count(&self) -> usize {
        self.admin_queue.lock().await.as_ref().map_or(0, QueuePair::in_flight_count)
    }
}
