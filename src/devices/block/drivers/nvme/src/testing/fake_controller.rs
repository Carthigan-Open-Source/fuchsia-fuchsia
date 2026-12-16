// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fake NVMe controller, trap-based MMIO register model, and fake PCI server.

use crate::commands::{
    AdminCommandOpcode, Completion, FeatureId, GenericStatus, IdentifyActiveNamespaces,
    IdentifyCns, IdentifyController, IdentifyNamespace, IoCommandOpcode, LbaFormat, StatusCodeType,
    Submission,
};
use crate::controller::NVME_PCI_BAR;
use crate::driver::NvmeDriver;
use crate::registers::{
    AdminQueueAttributesReg, CapabilityReg, ControllerConfigReg, ControllerStatusReg, NVME_REG_ACQ,
    NVME_REG_AQA, NVME_REG_ASQ, NVME_REG_CAP, NVME_REG_CC, NVME_REG_CSTS, NVME_REG_DOORBELL_BASE,
    NVME_REG_INTMC, NVME_REG_INTMS, NVME_REG_VS, ShutdownNotification, ShutdownStatus, VersionReg,
};
use fake_bti::FakeBti;
use fdf_component::testing::harness::TestHarness;
use fidl_fuchsia_inspect::InspectSinkRequestStream;
use fidl_next::{Request, Responder};
use fidl_next_fuchsia_hardware_pci::{self as fpci, InterruptMode, InterruptModes};
use fuchsia_async::{Scope, ScopeHandle};
use fuchsia_component::server::ServiceFs;
use fuchsia_sync::Mutex;
use futures::channel::mpsc;
use futures::task::AtomicWaker;
use mmio::region::{MmioRegion, UnsafeMmio};
use mmio::vmo::{VmoMapping, VmoMemory};
use mmio::{Mmio, Register};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::poll_fn;
use std::mem::size_of;
use std::sync::atomic::{AtomicUsize, Ordering, fence};
use std::sync::{Arc, LazyLock, Weak};
use std::task::Poll;
use zerocopy::{FromBytes, IntoBytes, transmute};
use zx::sys::zx_paddr_t;
use zx::{
    BootInstant, Event, Interrupt, Koid, NullableHandle, Rights, Status, VirtualInterrupt, Vmo,
    system_get_page_size,
};

const BAR0_TEST_SIZE: usize = NVME_REG_DOORBELL_BASE + 0x100;
pub const FAKE_MODEL_NUMBER: &str = "NVMeQx10";
pub const FAKE_SERIAL_NUMBER: &str = "20220420";
pub const FAKE_FIRMWARE_REV: &str = "7.1.3.1";

/// Default `MDTS = 2` (`2^(12 + MPSMIN(0) + 2) = 16384` bytes = 4 pages at 4 KiB page size).
const DEFAULT_FAKE_MDTS: u8 = 2;
pub const DEFAULT_FAKE_MAX_TRANSFER_BYTES: i64 = 16_384;

/// Number of non-adjacent physical pages seeded into `FakeBti`.
const FAKE_BTI_PADDR_COUNT: usize = 8192;

/// Stride in pages between consecutive `FakeBti` physical addresses so multi-page contiguous rings
/// never collide with subsequent allocations while keeping single-page pins strictly non-adjacent.
pub const FAKE_BTI_PADDR_PAGE_STRIDE: usize = 16;

/// Test-only SQE field accessors used by [`FakeController`].
pub trait SubmissionTestExt {
    fn cid(&self) -> u16;
    fn opcode(&self) -> u8;
    fn prp1(&self) -> u64;
    fn prp2(&self) -> u64;
    fn start_lba(&self) -> u64;
    fn nlb_block_count(&self) -> u32;
    fn force_unit_access(&self) -> bool;
}

impl SubmissionTestExt for Submission {
    fn cid(&self) -> u16 {
        self.cdw0.cid()
    }

    fn opcode(&self) -> u8 {
        self.cdw0.opcode()
    }

    fn prp1(&self) -> u64 {
        self.data_pointer[0]
    }

    fn prp2(&self) -> u64 {
        self.data_pointer[1]
    }

    fn start_lba(&self) -> u64 {
        (u64::from(self.cdw11) << 32) | u64::from(self.cdw10)
    }

    fn nlb_block_count(&self) -> u32 {
        (self.cdw12 & 0xffff) + 1
    }

    fn force_unit_access(&self) -> bool {
        (self.cdw12 & (1 << 30)) != 0
    }
}

/// Test-only CQE builder helpers used by [`FakeController`].
pub trait CompletionTestExt {
    fn sq_id(&self) -> u16;
    fn set_sq_head(&mut self, value: u16) -> &mut Self;
    fn set_sq_id(&mut self, value: u16) -> &mut Self;
    fn set_command_id(&mut self, value: u16) -> &mut Self;
    fn set_phase(&mut self, value: bool) -> &mut Self;
    fn set_status_code_type(&mut self, value: StatusCodeType) -> &mut Self;
    fn set_status_code(&mut self, value: u8) -> &mut Self;
    fn set_volatile_write_cache_enabled(&mut self, enabled: bool) -> &mut Self;
    fn set_num_queues(&mut self, num_sq: u16, num_cq: u16) -> &mut Self;
}

impl CompletionTestExt for Completion {
    fn sq_id(&self) -> u16 {
        self.dw2.sq_id()
    }

    fn set_sq_head(&mut self, value: u16) -> &mut Self {
        self.dw2.set_sq_head(value);
        self
    }

    fn set_sq_id(&mut self, value: u16) -> &mut Self {
        self.dw2.set_sq_id(value);
        self
    }

    fn set_command_id(&mut self, value: u16) -> &mut Self {
        self.dw3.set_command_id(value);
        self
    }

    fn set_phase(&mut self, value: bool) -> &mut Self {
        self.dw3.set_phase(value);
        self
    }

    fn set_status_code_type(&mut self, value: StatusCodeType) -> &mut Self {
        self.dw3.set_status_code_type(value);
        self
    }

    fn set_status_code(&mut self, value: u8) -> &mut Self {
        self.dw3.set_status_code(value);
        self
    }

    fn set_volatile_write_cache_enabled(&mut self, enabled: bool) -> &mut Self {
        if enabled {
            self.command[0] |= 1;
        } else {
            self.command[0] &= !1;
        }
        self
    }

    fn set_num_queues(&mut self, num_sq: u16, num_cq: u16) -> &mut Self {
        assert!(num_sq > 0 && num_cq > 0);
        self.command[0] = (u32::from(num_cq - 1) << 16) | u32::from(num_sq - 1);
        self
    }
}

/// BAR 0 MMIO type that traps every register access into [`FakeRegisters`].
pub type FakeMmio = MmioRegion<FakeRegisters, Arc<FakeRegisters>>;

/// [`FakeRegisters`] of each live [`FakeController`], keyed by the koid of its BAR 0 VMO.
static FAKE_BAR0_REGISTERS: LazyLock<Mutex<HashMap<Koid, FakeRegisters>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Maps the BAR 0 VMO served by a [`FakeController`] to its trap-based [`FakeRegisters`].
pub fn map_fake_bar0(vmo: Vmo, _size: u64) -> Result<FakeMmio, Status> {
    let koid = vmo.koid()?;
    let regs = FAKE_BAR0_REGISTERS.lock().get(&koid).cloned().ok_or(Status::NOT_FOUND)?;
    Ok(MmioRegion::new(regs).into_split_send())
}

/// Maps `[offset, offset + size)` of `vmo` in the root VMAR while preserving `vmo`'s existing
/// [`CachePolicy`] so both cached (`x86_64`) and `UnCachedDevice` (`aarch64`) DMA buffers can be
/// accessed via aligned MMIO loads/stores without invoking `zx_vmo_read` / `zx_vmo_write`.
fn map_pinned_vmo(vmo: &Vmo, offset: usize, size: usize) -> MmioRegion<VmoMemory> {
    let dup = vmo.duplicate_handle(Rights::SAME_RIGHTS).expect("duplicate pinned VMO");
    let policy = dup.info().expect("query pinned VMO info").cache_policy();
    VmoMapping::map_with_cache_policy(offset, size, dup, policy)
        .expect("map pinned VMO with existing cache policy")
}

/// Recorded MMIO ordering events for non-MSI-X interrupt masking tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqOrderingEvent {
    MaskSet(u32),
    IoCqDoorbell,
    MaskClear(u32),
}

/// Recorded shutdown lifecycle events in chronological order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownEvent {
    DeleteIoSubmissionQueue(u16),
    DeleteIoCompletionQueue(u16),
    NormalShutdownNotification,
    ControllerDisabled,
}

struct QueueRingState {
    sq_phys: usize,
    sq_entries: u32,
    sq_head: u32,
    sq_mmio: Option<MmioRegion<VmoMemory>>,
    cq_phys: usize,
    cq_entries: u32,
    cq_head: u32,
    cq_tail: u32,
    cq_phase: bool,
    cq_mmio: Option<MmioRegion<VmoMemory>>,
    irq_vector: u16,
    irq_enabled: bool,
}

impl Default for QueueRingState {
    fn default() -> Self {
        Self {
            sq_phys: 0,
            sq_entries: 0,
            sq_head: 0,
            sq_mmio: None,
            cq_phys: 0,
            cq_entries: 0,
            cq_head: 0,
            cq_tail: 0,
            cq_phase: true,
            cq_mmio: None,
            irq_vector: 0,
            irq_enabled: true,
        }
    }
}

type DoorbellHook = Box<dyn FnOnce(&FakeController) + Send + 'static>;

struct FakeRegistersInner {
    caps: CapabilityReg,
    vers: VersionReg,
    cc: ControllerConfigReg,
    csts: ControllerStatusReg,
    aqa: AdminQueueAttributesReg,
    asq: u64,
    acq: u64,
    int_mask: u32,
    pending_irq_mask: u32,
    fail_enable_with_cfs: bool,
    ignore_cc_disable: bool,
    simulate_removed: bool,
    saw_normal_shutdown: bool,
    shst_occurring_polls_remaining: usize,
    shst_polls_observed: usize,
    csts_reads_while_cc_disabled: usize,
    mask_clear_count: usize,
    irq_events: Vec<IrqOrderingEvent>,
    shutdown_events: Vec<ShutdownEvent>,
    on_io_cq_doorbell_once: Option<DoorbellHook>,
    controller: Weak<FakeController>,
}

/// Trap-based MMIO register backing for deterministic NVMe unit tests.
#[derive(Clone)]
pub struct FakeRegisters {
    inner: Arc<Mutex<FakeRegistersInner>>,
    admin_addr_reads: Arc<AtomicUsize>,
    mask_clear_waker: Arc<AtomicWaker>,
}

impl fmt::Debug for FakeRegisters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.lock();
        f.debug_struct("FakeRegisters")
            .field("cc", &inner.cc)
            .field("csts", &inner.csts)
            .field("int_mask", &inner.int_mask)
            .field("pending_irq_mask", &inner.pending_irq_mask)
            .field("simulate_removed", &inner.simulate_removed)
            .finish()
    }
}

impl FakeRegisters {
    fn new() -> Self {
        // Default capabilities matching C++ FakeRegisters:
        // MQES = 511 (512 entries), CQR = 1, TO = 10 (5000ms), DSTRD = 0 (4B), NSSRS = 1,
        // CSS.NVM = 1, MPSMIN = 0 (4 KiB), MPSMAX = 4 (64 KiB).
        let default_cap_raw =
            (4u64 << 52) | (1u64 << 37) | (1u64 << 36) | (10u64 << 24) | (1u64 << 16) | 511u64;
        Self {
            inner: Arc::new(Mutex::new(FakeRegistersInner {
                caps: CapabilityReg::from_raw(default_cap_raw),
                vers: VersionReg::from_parts(1, 4, 0),
                cc: ControllerConfigReg::default(),
                csts: ControllerStatusReg::default(),
                aqa: AdminQueueAttributesReg::default(),
                asq: 0,
                acq: 0,
                int_mask: 0,
                pending_irq_mask: 0,
                fail_enable_with_cfs: false,
                ignore_cc_disable: false,
                simulate_removed: false,
                saw_normal_shutdown: false,
                shst_occurring_polls_remaining: 0,
                shst_polls_observed: 0,
                csts_reads_while_cc_disabled: 0,
                mask_clear_count: 0,
                irq_events: Vec::new(),
                shutdown_events: Vec::new(),
                on_io_cq_doorbell_once: None,
                controller: Weak::new(),
            })),
            admin_addr_reads: Arc::new(AtomicUsize::new(0)),
            mask_clear_waker: Arc::new(AtomicWaker::new()),
        }
    }

    fn set_controller(&self, controller: &Arc<FakeController>) {
        self.inner.lock().controller = Arc::downgrade(controller);
    }

    pub fn set_nvm_command_set_supported(&self, supported: bool) {
        let mut inner = self.inner.lock();
        let mut raw = inner.caps.to_raw();
        if supported {
            raw |= 1u64 << 37;
        } else {
            raw &= !(1u64 << 37);
        }
        inner.caps = CapabilityReg::from_raw(raw);
    }

    pub fn set_timeout_units(&self, to: u8) {
        let mut inner = self.inner.lock();
        let raw = (inner.caps.to_raw() & !(0xffu64 << 24)) | (u64::from(to) << 24);
        inner.caps = CapabilityReg::from_raw(raw);
    }

    pub fn set_pre_enabled_and_faulted(&self) {
        let mut inner = self.inner.lock();
        inner.cc.set_enabled(true);

        // Bit 0 = RDY, Bit 1 = CFS.
        inner.csts = ControllerStatusReg::from_raw(0b11);
    }

    pub fn inject_runtime_cfs_with_stuck_ready(&self) {
        let mut inner = self.inner.lock();
        inner.ignore_cc_disable = true;

        // Bit 0 = RDY, Bit 1 = CFS.
        inner.csts = ControllerStatusReg::from_raw(0b11);
    }

    pub fn csts_reads_while_cc_disabled(&self) -> usize {
        self.inner.lock().csts_reads_while_cc_disabled
    }

    pub fn set_fail_enable_with_cfs(&self, fail: bool) {
        self.inner.lock().fail_enable_with_cfs = fail;
    }

    pub fn set_delayed_shutdown_polls(&self, occurring_polls: usize) {
        self.inner.lock().shst_occurring_polls_remaining = occurring_polls;
    }

    pub fn shutdown_status_polls(&self) -> usize {
        self.inner.lock().shst_polls_observed
    }

    pub fn set_on_io_cq_doorbell_once<F>(&self, hook: F)
    where
        F: FnOnce(&FakeController) + Send + 'static,
    {
        self.inner.lock().on_io_cq_doorbell_once = Some(Box::new(hook));
    }

    pub fn cc(&self) -> ControllerConfigReg {
        self.inner.lock().cc
    }

    pub fn csts(&self) -> ControllerStatusReg {
        self.inner.lock().csts
    }

    pub fn pending_irq_mask(&self) -> u32 {
        self.inner.lock().pending_irq_mask
    }

    pub fn saw_normal_shutdown(&self) -> bool {
        self.inner.lock().saw_normal_shutdown
    }

    pub fn admin_queue_addr_reads(&self) -> usize {
        self.admin_addr_reads.load(Ordering::Acquire)
    }

    pub fn irq_ordering_events(&self) -> Vec<IrqOrderingEvent> {
        self.inner.lock().irq_events.clone()
    }

    pub fn clear_irq_ordering_events(&self) {
        self.inner.lock().irq_events.clear();
    }

    pub async fn wait_for_mask_clears(&self, min_count: usize) {
        poll_fn(|cx| {
            self.mask_clear_waker.register(cx.waker());
            if self.inner.lock().mask_clear_count >= min_count {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    pub fn shutdown_events(&self) -> Vec<ShutdownEvent> {
        self.inner.lock().shutdown_events.clone()
    }

    fn record_shutdown_event(&self, event: ShutdownEvent) {
        self.inner.lock().shutdown_events.push(event);
    }
}

// `FakeRegisters` models BAR 0 registers using `Mutex`-synchronized state rather than raw memory
// pointers; `MmioRegion` validates bounds (`offset + width <= BAR0_TEST_SIZE`) and natural
// alignment before invoking any `*_unchecked` method.
impl UnsafeMmio for FakeRegisters {
    fn len(&self) -> usize {
        BAR0_TEST_SIZE
    }

    fn align_offset(&self, _align: usize) -> usize {
        0
    }

    /// # Safety
    ///
    /// `FakeRegisters` stores register state behind an internal `Mutex` without dereferencing raw
    /// pointers; callers uphold [`UnsafeMmio`] bounds and alignment invariants.
    unsafe fn load8_unchecked(&self, offset: usize) -> u8 {
        if self.inner.lock().simulate_removed {
            return u8::MAX;
        }
        panic!("Unexpected 8-bit MMIO read at {offset:#x}");
    }

    /// # Safety
    ///
    /// See [`Self::load8_unchecked`].
    unsafe fn load16_unchecked(&self, offset: usize) -> u16 {
        if self.inner.lock().simulate_removed {
            return u16::MAX;
        }
        panic!("Unexpected 16-bit MMIO read at {offset:#x}");
    }

    /// # Safety
    ///
    /// See [`Self::load8_unchecked`].
    unsafe fn load32_unchecked(&self, offset: usize) -> u32 {
        let mut inner = self.inner.lock();
        if offset >= NVME_REG_DOORBELL_BASE {
            let stride = inner.caps.doorbell_stride_bytes();
            assert_eq!(
                (offset - NVME_REG_DOORBELL_BASE) % stride,
                0,
                "Unaligned doorbell MMIO read at {offset:#x} (stride={stride})"
            );
            if inner.simulate_removed {
                return u32::MAX;
            }
            panic!("Unexpected 32-bit doorbell MMIO read at {offset:#x}");
        }
        if inner.simulate_removed {
            return u32::MAX;
        }
        match offset {
            NVME_REG_VS => inner.vers.to_raw(),
            NVME_REG_CC => inner.cc.to_raw(),
            NVME_REG_CSTS => {
                if !inner.cc.enabled() && inner.csts.ready() {
                    inner.csts_reads_while_cc_disabled += 1;
                }
                if inner.saw_normal_shutdown && inner.csts.ready() {
                    inner.shst_polls_observed += 1;
                    if inner.shst_occurring_polls_remaining > 0 {
                        inner.shst_occurring_polls_remaining -= 1;
                        let csts_raw = (inner.csts.to_raw() & !(0b11 << 2))
                            | (u32::from(u8::from(ShutdownStatus::Occurring)) << 2);
                        inner.csts = ControllerStatusReg::from_raw(csts_raw);
                    } else if inner.csts.shutdown_status() == ShutdownStatus::Occurring {
                        let csts_raw = (inner.csts.to_raw() & !(0b11 << 2))
                            | (u32::from(u8::from(ShutdownStatus::Complete)) << 2);
                        inner.csts = ControllerStatusReg::from_raw(csts_raw);
                    }
                }
                inner.csts.to_raw()
            }
            NVME_REG_AQA => inner.aqa.to_raw(),
            other => panic!("Unexpected 32-bit MMIO read at {other:#x}"),
        }
    }

    /// # Safety
    ///
    /// See [`Self::load8_unchecked`].
    unsafe fn load64_unchecked(&self, offset: usize) -> u64 {
        let inner = self.inner.lock();
        if inner.simulate_removed {
            return u64::MAX;
        }
        match offset {
            NVME_REG_CAP => inner.caps.to_raw(),
            NVME_REG_ASQ => {
                self.admin_addr_reads.fetch_add(1, Ordering::AcqRel);
                inner.asq
            }
            NVME_REG_ACQ => {
                self.admin_addr_reads.fetch_add(1, Ordering::AcqRel);
                inner.acq
            }
            other => panic!("Unexpected 64-bit MMIO read at {other:#x}"),
        }
    }

    /// # Safety
    ///
    /// See [`Self::load8_unchecked`].
    unsafe fn store8_unchecked(&self, offset: usize, _v: u8) {
        if self.inner.lock().simulate_removed {
            return;
        }
        panic!("Unexpected 8-bit MMIO write at {offset:#x}");
    }

    /// # Safety
    ///
    /// See [`Self::load8_unchecked`].
    unsafe fn store16_unchecked(&self, offset: usize, _v: u16) {
        if self.inner.lock().simulate_removed {
            return;
        }
        panic!("Unexpected 16-bit MMIO write at {offset:#x}");
    }

    /// # Safety
    ///
    /// See [`Self::load8_unchecked`].
    unsafe fn store32_unchecked(&self, offset: usize, v: u32) {
        let mut doorbell_submission: Option<(Arc<FakeController>, u16, u32)> = None;
        let mut doorbell_completion: Option<(Arc<FakeController>, u16, u32, Option<DoorbellHook>)> =
            None;
        let mut unmasked_pending: Option<(Arc<FakeController>, u32)> = None;
        let mut reset_admin: Option<(Arc<FakeController>, usize, u32, usize, u32)> = None;
        let mut disable_ctrl: Option<Arc<FakeController>> = None;

        {
            let mut inner = self.inner.lock();
            if offset >= NVME_REG_DOORBELL_BASE {
                let stride = inner.caps.doorbell_stride_bytes();
                assert_eq!(
                    (offset - NVME_REG_DOORBELL_BASE) % stride,
                    0,
                    "Unaligned doorbell MMIO write at {offset:#x} (stride={stride})"
                );
            }
            if inner.simulate_removed {
                return;
            }
            match offset {
                NVME_REG_INTMS => {
                    inner.int_mask |= v;
                    inner.irq_events.push(IrqOrderingEvent::MaskSet(v));
                }
                NVME_REG_INTMC => {
                    inner.int_mask &= !v;
                    inner.mask_clear_count += 1;
                    inner.irq_events.push(IrqOrderingEvent::MaskClear(v));
                    self.mask_clear_waker.wake();
                    let newly_deliverable = v & !inner.int_mask & inner.pending_irq_mask;
                    if newly_deliverable != 0
                        && let Some(ctrl) = inner.controller.upgrade()
                    {
                        unmasked_pending = Some((ctrl, newly_deliverable));
                    }
                }
                NVME_REG_AQA => {
                    inner.aqa = AdminQueueAttributesReg::from_raw(v);
                }
                NVME_REG_CC => {
                    let prev_cc = inner.cc;
                    let new_cc = ControllerConfigReg::from_raw(v);
                    inner.cc = new_cc;

                    if new_cc.enabled()
                        && inner.csts.ready()
                        && new_cc.shutdown_notification() == ShutdownNotification::Normal
                        && prev_cc.shutdown_notification() != ShutdownNotification::Normal
                    {
                        inner.saw_normal_shutdown = true;
                        inner.shutdown_events.push(ShutdownEvent::NormalShutdownNotification);
                        let status = if inner.shst_occurring_polls_remaining > 0 {
                            ShutdownStatus::Occurring
                        } else {
                            ShutdownStatus::Complete
                        };
                        let csts_raw = (inner.csts.to_raw() & !(0b11 << 2))
                            | (u32::from(u8::from(status)) << 2);
                        inner.csts = ControllerStatusReg::from_raw(csts_raw);
                    }

                    if !new_cc.enabled() && (prev_cc.enabled() || inner.csts.ready()) {
                        if prev_cc.enabled() {
                            inner.shutdown_events.push(ShutdownEvent::ControllerDisabled);
                        }
                        if !inner.ignore_cc_disable {
                            inner.csts = ControllerStatusReg::default();
                        }
                        inner.pending_irq_mask = 0;
                        disable_ctrl = inner.controller.upgrade();
                    } else if new_cc.enabled() && !prev_cc.enabled() {
                        inner.pending_irq_mask = 0;
                        inner.saw_normal_shutdown = false;
                        if inner.fail_enable_with_cfs {
                            // RDY = 0, CFS = 1.
                            inner.csts = ControllerStatusReg::from_raw(0b10);
                        } else {
                            // RDY = 1, CFS = 0.
                            inner.csts = ControllerStatusReg::from_raw(0b01);
                            if let Some(ctrl) = inner.controller.upgrade() {
                                reset_admin = Some((
                                    ctrl,
                                    inner.asq as usize,
                                    u32::from(inner.aqa.submission_queue_size()) + 1,
                                    inner.acq as usize,
                                    u32::from(inner.aqa.completion_queue_size()) + 1,
                                ));
                            }
                        }
                    }
                }
                offs if offs >= NVME_REG_DOORBELL_BASE => {
                    let stride = inner.caps.doorbell_stride_bytes();
                    let slot = (offs - NVME_REG_DOORBELL_BASE) / stride;
                    let queue_id = u16::try_from(slot / 2).expect("queue id fits in u16");
                    let is_completion = (slot % 2) == 1;
                    if is_completion {
                        let hook = if queue_id == 1 {
                            inner.irq_events.push(IrqOrderingEvent::IoCqDoorbell);
                            inner.on_io_cq_doorbell_once.take()
                        } else {
                            None
                        };
                        if let Some(ctrl) = inner.controller.upgrade() {
                            doorbell_completion = Some((ctrl, queue_id, v & 0xffff, hook));
                        }
                    } else if let Some(ctrl) = inner.controller.upgrade() {
                        doorbell_submission = Some((ctrl, queue_id, v & 0xffff));
                    }
                }
                other => panic!("Unexpected 32-bit MMIO write at {other:#x}"),
            }
        }

        if let Some(ctrl) = disable_ctrl {
            ctrl.on_controller_disabled();
        }
        if let Some((ctrl, asq, asq_len, acq, acq_len)) = reset_admin {
            ctrl.configure_admin_queue(asq, asq_len, acq, acq_len);
        }
        if let Some((ctrl, bits)) = unmasked_pending {
            ctrl.deliver_latched_interrupts(bits);
        }
        if let Some((ctrl, qid, new_head, hook)) = doorbell_completion {
            ctrl.handle_cq_doorbell(qid, new_head);
            if let Some(cb) = hook {
                cb(&ctrl);
            }
        }
        if let Some((ctrl, qid, new_tail)) = doorbell_submission {
            ctrl.handle_sq_doorbell(qid, new_tail);
        }
    }

    /// # Safety
    ///
    /// See [`Self::load8_unchecked`].
    unsafe fn store64_unchecked(&self, offset: usize, v: u64) {
        let mut inner = self.inner.lock();
        if inner.simulate_removed {
            return;
        }
        match offset {
            NVME_REG_ASQ => inner.asq = v,
            NVME_REG_ACQ => inner.acq = v,
            other => panic!("Unexpected 64-bit MMIO write at {other:#x}"),
        }
    }

    fn write_barrier(&self) {
        fence(Ordering::Release);
    }

    fn read_barrier(&self) {
        fence(Ordering::Acquire);
    }
}

/// Configuration of a simulated NVMe namespace.
#[derive(Clone, Debug)]
pub struct FakeNamespaceConfig {
    pub block_count: u64,
    pub block_size_log2: u8,
    pub metadata_bytes: u16,

    /// 0-based number of supported LBA formats (`NLBAF`: `0` means 1 format `LBAF0`).
    pub nlbaf: u8,

    /// Formatted LBA Size field (`FLBAS`).
    pub flbas: u8,

    /// Additional LBA Format descriptors `(index, LbaFormat)` beyond `LBAF0`.
    pub extra_lba_formats: Vec<(usize, LbaFormat)>,
}

impl Default for FakeNamespaceConfig {
    fn default() -> Self {
        Self {
            block_count: 1024,
            block_size_log2: 9,
            metadata_bytes: 0,
            nlbaf: 0,
            flbas: 0,
            extra_lba_formats: Vec::new(),
        }
    }
}

impl FakeNamespaceConfig {
    fn fill_identify(&self, out: &mut IdentifyNamespace) {
        out.nsze = self.block_count;
        out.ncap = self.block_count;
        out.nuse = self.block_count;
        out.nlbaf = self.nlbaf;
        out.flbas = self.flbas;
        out.lba_formats[0] = LbaFormat::from_parts(self.block_size_log2, self.metadata_bytes, 0);
        for &(idx, fmt) in &self.extra_lba_formats {
            out.lba_formats[idx] = fmt;
        }
    }

    fn active_block_size(&self) -> usize {
        let mut ns = IdentifyNamespace::default();
        self.fill_identify(&mut ns);
        ns.active_lba_format().lba_data_size_bytes().expect("valid block size") as usize
    }
}

type SyncCmdHandler =
    Arc<dyn Fn(&FakeController, &Submission, &mut Completion) + Send + Sync + 'static>;
type AsyncCmdHandler = Arc<dyn Fn(&FakeController, &Submission) + Send + Sync + 'static>;

#[derive(Clone)]
enum CmdBehavior {
    Sync(SyncCmdHandler),
    Async(AsyncCmdHandler),
}

struct FakePciState {
    supported_mode: InterruptMode,
    max_irqs: u32,
    configured_mode: InterruptMode,
    configured_irq_count: u32,
    mapped_irq_vector: Option<u32>,
    bus_master_enabled: bool,
    fail_disable_bus_mastering: bool,
    irq_configured_while_ready: bool,
    irq_mapped_while_ready: bool,
    bme_enabled_while_ready: bool,
    bme_disabled_after_normal_shutdown: bool,
    bme_disabled_after_controller_disabled: bool,
    irqs: Vec<Arc<VirtualInterrupt>>,
}

struct FakeControllerState {
    queues: HashMap<u16, QueueRingState>,
    namespaces: BTreeMap<u32, FakeNamespaceConfig>,
    storage: HashMap<(u32, u64), Vec<u8>>,
    flush_counts: HashMap<u32, usize>,
    admin_handlers: HashMap<u8, CmdBehavior>,
    io_handlers: HashMap<u8, CmdBehavior>,
    max_data_transfer: u8,
    io_cq_interrupt_vector: Option<u16>,
}

/// Emulated NVMe controller + PCI backend operating over `FakeBti` physical memory.
pub struct FakeController {
    regs: FakeRegisters,
    bar0_vmo: Vmo,
    bti: Arc<FakeBti>,
    pci: Mutex<FakePciState>,
    state: Mutex<FakeControllerState>,
}

impl fmt::Debug for FakeController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeController")
            .field("regs", &self.regs)
            .field("bus_master_enabled", &self.bus_master_enabled())
            .finish_non_exhaustive()
    }
}

impl FakeController {
    pub fn new() -> Arc<Self> {
        let page_size = system_get_page_size() as usize;
        let bti = Arc::new(FakeBti::create().expect("create fake bti"));

        // Seed non-adjacent physical addresses (`16 * page_size` stride leaving unpinned gaps
        // between consecutive allocations while giving multi-page contiguous rings clear address
        // space) so accidental cross-page non-PRP DMA fails immediately.
        let paddrs: Vec<zx_paddr_t> = (1..=FAKE_BTI_PADDR_COUNT)
            .map(|i| i * FAKE_BTI_PADDR_PAGE_STRIDE * page_size)
            .collect();
        bti.set_paddrs(&paddrs);

        let regs = FakeRegisters::new();
        let mut irqs = Vec::with_capacity(4);
        for _ in 0..4 {
            irqs.push(Arc::new(
                VirtualInterrupt::create_virtual().expect("create virtual interrupt"),
            ));
        }

        let bar0_vmo = Vmo::create(BAR0_TEST_SIZE as u64).expect("create bar 0 vmo");
        FAKE_BAR0_REGISTERS.lock().insert(bar0_vmo.koid().expect("bar 0 koid"), regs.clone());
        let ctrl = Arc::new(Self {
            regs: regs.clone(),
            bar0_vmo,
            bti,
            pci: Mutex::new(FakePciState {
                supported_mode: InterruptMode::MsiX,
                max_irqs: 2,
                configured_mode: InterruptMode::Disabled,
                configured_irq_count: 0,
                mapped_irq_vector: None,
                bus_master_enabled: false,
                fail_disable_bus_mastering: false,
                irq_configured_while_ready: false,
                irq_mapped_while_ready: false,
                bme_enabled_while_ready: false,
                bme_disabled_after_normal_shutdown: false,
                bme_disabled_after_controller_disabled: false,
                irqs,
            }),
            state: Mutex::new(FakeControllerState {
                queues: HashMap::new(),
                namespaces: BTreeMap::new(),
                storage: HashMap::new(),
                flush_counts: HashMap::new(),
                admin_handlers: HashMap::new(),
                io_handlers: HashMap::new(),
                max_data_transfer: DEFAULT_FAKE_MDTS,
                io_cq_interrupt_vector: None,
            }),
        });
        regs.set_controller(&ctrl);
        ctrl.install_default_admin_commands();
        ctrl.install_default_io_commands();
        ctrl
    }

    pub fn registers(&self) -> &FakeRegisters {
        &self.regs
    }

    pub fn bti(&self) -> &Arc<FakeBti> {
        &self.bti
    }

    pub fn add_namespace(&self, nsid: u32) {
        self.add_namespace_with_config(nsid, FakeNamespaceConfig::default());
    }

    pub fn add_namespace_with_config(&self, nsid: u32, config: FakeNamespaceConfig) {
        self.state.lock().namespaces.insert(nsid, config);
    }

    pub fn flush_count(&self, nsid: u32) -> usize {
        self.state.lock().flush_counts.get(&nsid).copied().unwrap_or(0)
    }

    pub fn set_max_irqs(&self, max_irqs: u32) {
        self.pci.lock().max_irqs = max_irqs;
    }

    pub fn set_supported_irq_mode(&self, mode: InterruptMode) {
        self.pci.lock().supported_mode = mode;
    }

    /// Simulates PCIe surprise removal (`BAR 0` reads returning `0xFFFF_FFFF` and optional PCI
    /// config-space failure on `set_bus_mastering(false)`).
    pub fn set_simulate_removed(&self, removed: bool, fail_bme_disable: bool) {
        self.regs.inner.lock().simulate_removed = removed;
        self.pci.lock().fail_disable_bus_mastering = fail_bme_disable;
    }

    pub fn configured_irq_count(&self) -> u32 {
        self.pci.lock().configured_irq_count
    }

    pub fn mapped_irq_vector(&self) -> Option<u32> {
        self.pci.lock().mapped_irq_vector
    }

    pub fn io_cq_interrupt_vector(&self) -> Option<u16> {
        self.state.lock().io_cq_interrupt_vector
    }

    pub fn bus_master_enabled(&self) -> bool {
        self.pci.lock().bus_master_enabled
    }

    pub fn irq_configured_while_controller_ready(&self) -> bool {
        self.pci.lock().irq_configured_while_ready
    }

    pub fn irq_mapped_while_controller_ready(&self) -> bool {
        self.pci.lock().irq_mapped_while_ready
    }

    pub fn bme_enabled_while_controller_ready(&self) -> bool {
        self.pci.lock().bme_enabled_while_ready
    }

    pub fn bme_disabled_after_normal_shutdown(&self) -> bool {
        self.pci.lock().bme_disabled_after_normal_shutdown
    }

    pub fn bme_disabled_after_controller_disabled(&self) -> bool {
        self.pci.lock().bme_disabled_after_controller_disabled
    }

    pub fn add_admin_command<F>(&self, opcode: AdminCommandOpcode, handler: F)
    where
        F: Fn(&FakeController, &Submission, &mut Completion) + Send + Sync + 'static,
    {
        self.state.lock().admin_handlers.insert(opcode as u8, CmdBehavior::Sync(Arc::new(handler)));
    }

    pub fn add_async_admin_command<F>(&self, opcode: AdminCommandOpcode, handler: F)
    where
        F: Fn(&FakeController, &Submission) + Send + Sync + 'static,
    {
        self.state
            .lock()
            .admin_handlers
            .insert(opcode as u8, CmdBehavior::Async(Arc::new(handler)));
    }

    pub fn add_io_command<F>(&self, opcode: IoCommandOpcode, handler: F)
    where
        F: Fn(&FakeController, &Submission, &mut Completion) + Send + Sync + 'static,
    {
        self.state.lock().io_handlers.insert(opcode as u8, CmdBehavior::Sync(Arc::new(handler)));
    }

    pub fn add_async_io_command<F>(&self, opcode: IoCommandOpcode, handler: F)
    where
        F: Fn(&FakeController, &Submission) + Send + Sync + 'static,
    {
        self.state.lock().io_handlers.insert(opcode as u8, CmdBehavior::Async(Arc::new(handler)));
    }

    /// Resolves NVMe `PRP1` / direct `PRP2` / `PRP2` PRP-list segments into `(paddr, len)` chunks
    /// strictly within single physical pages (NVMe Base Spec 2.0, section 4.1.1).
    fn resolve_prp_segments(
        &self,
        prp1: u64,
        prp2: u64,
        total_bytes: usize,
    ) -> Vec<(usize, usize)> {
        if total_bytes == 0 {
            return Vec::new();
        }
        let page_size = system_get_page_size() as usize;
        let page_mask = page_size - 1;

        let p1 = usize::try_from(prp1).expect("prp1 fits in usize");
        assert_eq!(p1 & 0x3, 0, "PRP1 must be dword-aligned ({p1:#x})");
        let first_offset = p1 & page_mask;
        let first_len = total_bytes.min(page_size - first_offset);

        let mut segments = vec![(p1, first_len)];
        let mut remaining = total_bytes - first_len;
        if remaining == 0 {
            return segments;
        }

        let p2 = usize::try_from(prp2).expect("prp2 fits in usize");
        assert_eq!(p2 & page_mask, 0, "PRP2 must be page-aligned ({p2:#x})");

        if remaining <= page_size {
            segments.push((p2, remaining));
            return segments;
        }

        let pinned = self.bti.get_pinned_vmo();
        let (prp_vmo, prp_range) =
            pinned.find_phys(p2).expect("PRP list physical address not pinned");
        assert!(
            prp_range.end - prp_range.start >= page_size as u64,
            "PRP list page at {p2:#x} is smaller than a page ({prp_range:?})"
        );
        let prp_mmio = map_pinned_vmo(
            &prp_vmo,
            usize::try_from(prp_range.start).expect("PRP list VMO offset fits in usize"),
            page_size,
        );
        let mut list_idx = 0usize;
        while remaining > 0 {
            let entry_offset = list_idx * size_of::<u64>();
            assert!(
                entry_offset + size_of::<u64>() <= page_size,
                "PRP list exceeded single page at index {list_idx}"
            );
            let entry_raw = prp_mmio.load64(entry_offset);
            let entry_phys = usize::try_from(entry_raw).expect("PRP list entry fits in usize");
            assert_eq!(
                entry_phys & page_mask,
                0,
                "PRP list entry {list_idx} must be page-aligned ({entry_phys:#x})"
            );
            let chunk = remaining.min(page_size);
            segments.push((entry_phys, chunk));
            remaining -= chunk;
            list_idx += 1;
        }
        segments
    }

    /// Reads `total_bytes` from host DMA memory described by `(prp1, prp2)`.
    pub fn dma_read_prp(&self, prp1: u64, prp2: u64, total_bytes: usize) -> Vec<u8> {
        let segments = self.resolve_prp_segments(prp1, prp2, total_bytes);
        let pinned = self.bti.get_pinned_vmo();
        let mut out = Vec::with_capacity(total_bytes);
        for (phys, len) in segments {
            let chunk = pinned.read_bytes(phys, len).expect("DMA read from pinned PRP segment");
            out.extend_from_slice(&chunk);
        }
        out
    }

    /// Writes `data` into host DMA memory described by `(prp1, prp2)`.
    pub fn dma_write_prp(&self, prp1: u64, prp2: u64, data: &[u8]) {
        let segments = self.resolve_prp_segments(prp1, prp2, data.len());
        let pinned = self.bti.get_pinned_vmo();
        let mut cursor = 0usize;
        for (phys, len) in segments {
            pinned
                .write_bytes(phys, &data[cursor..cursor + len])
                .expect("DMA write to pinned PRP segment");
            cursor += len;
        }
        assert_eq!(cursor, data.len());
    }

    fn on_controller_disabled(&self) {
        let mut st = self.state.lock();
        st.queues.retain(|&qid, _| qid == 0);
        if let Some(admin) = st.queues.get_mut(&0) {
            admin.sq_head = 0;
            admin.sq_mmio = None;
            admin.cq_head = 0;
            admin.cq_tail = 0;
            admin.cq_phase = true;
            admin.cq_mmio = None;
        }
    }

    fn configure_admin_queue(&self, asq: usize, asq_len: u32, acq: usize, acq_len: u32) {
        self.state.lock().queues.insert(
            0,
            QueueRingState {
                sq_phys: asq,
                sq_entries: asq_len,
                sq_head: 0,
                sq_mmio: None,
                cq_phys: acq,
                cq_entries: acq_len,
                cq_head: 0,
                cq_tail: 0,
                cq_phase: true,
                cq_mmio: None,
                irq_vector: 0,
                irq_enabled: true,
            },
        );
    }

    fn any_cq_pending_for_vector(queues: &HashMap<u16, QueueRingState>, irq_vec: u16) -> bool {
        queues.values().any(|q| {
            q.cq_entries > 0 && q.irq_enabled && q.irq_vector == irq_vec && q.cq_head != q.cq_tail
        })
    }

    fn handle_cq_doorbell(&self, queue_id: u16, new_head: u32) {
        let mut st = self.state.lock();
        let Some(q) = st.queues.get_mut(&queue_id) else {
            return;
        };
        assert!(
            new_head < q.cq_entries,
            "CQ {queue_id} doorbell head {new_head} out of range (cq_entries={})",
            q.cq_entries
        );
        q.cq_head = new_head;
        let irq_vec = q.irq_vector;
        if usize::from(irq_vec) < 32 && !Self::any_cq_pending_for_vector(&st.queues, irq_vec) {
            self.regs.inner.lock().pending_irq_mask &= !(1u32 << irq_vec);
        }
    }

    fn deliver_latched_interrupts(&self, deliverable_bits: u32) {
        let pci = self.pci.lock();
        if pci.configured_mode == InterruptMode::MsiX {
            return;
        }
        for vec_idx in 0..32u32 {
            if (deliverable_bits & (1u32 << vec_idx)) != 0
                && let Some(virq) = pci.irqs.get(vec_idx as usize)
            {
                let _: Result<(), Status> = virq.trigger(BootInstant::get());
            }
        }
    }

    pub fn submit_completion(&self, mut cqe: Completion, trigger_irq: bool) {
        let qid = cqe.sq_id();
        let (irq_vec, should_trigger) = {
            let mut st = self.state.lock();
            let Some(q) = st.queues.get_mut(&qid) else {
                return;
            };
            if q.cq_entries == 0 {
                return;
            }
            cqe.set_sq_head(q.sq_head as u16);
            cqe.set_phase(q.cq_phase);

            // Lazily map the contiguous CQ VMO from its base physical address so multi-page
            // completion rings and `UnCachedDevice` rings on non-x86_64 work seamlessly under
            // `FakeBti` without `zx_vmo_write`.
            let cq_phys = q.cq_phys;
            let cq_entries = q.cq_entries;
            let cq_tail = q.cq_tail;
            let cq_mmio = q.cq_mmio.get_or_insert_with(|| {
                let pinned = self.bti.get_pinned_vmo();
                let (cq_vmo, base_range) =
                    pinned.find_phys(cq_phys).expect("CQ base physical address not pinned");
                let base_offset =
                    usize::try_from(base_range.start).expect("CQ VMO offset fits in usize");
                let ring_bytes = usize::try_from(cq_entries).expect("CQ entries fit in usize")
                    * size_of::<Completion>();
                map_pinned_vmo(&cq_vmo, base_offset, ring_bytes)
            });
            let entry_offset =
                usize::try_from(cq_tail).expect("CQ tail fits in usize") * size_of::<Completion>();
            let dwords: [u32; 4] = transmute!(cqe);

            // Publish DW0..DW2 before DW3 (containing the Phase Tag) with write barriers and a
            // Release fence, matching real NVMe DMA ordering and `Queue::pop` Acquire loads.
            for (i, &dword) in dwords[..3].iter().enumerate() {
                cq_mmio.store32(entry_offset + i * size_of::<u32>(), dword);
            }
            cq_mmio.write_barrier();
            fence(Ordering::Release);
            cq_mmio.store32(entry_offset + 3 * size_of::<u32>(), dwords[3]);
            cq_mmio.write_barrier();

            q.cq_tail += 1;
            if q.cq_tail >= q.cq_entries {
                q.cq_tail = 0;
                q.cq_phase = !q.cq_phase;
            }
            let mut fire = trigger_irq && q.irq_enabled;
            let irq_vec = q.irq_vector;
            if fire {
                let pci = self.pci.lock();
                if pci.configured_mode != InterruptMode::MsiX && usize::from(irq_vec) < 32 {
                    let bit = 1u32 << irq_vec;
                    let mut inner = self.regs.inner.lock();
                    inner.pending_irq_mask |= bit;
                    fire = (inner.int_mask & bit) == 0;
                }
            }
            (irq_vec, fire)
        };

        if should_trigger && let Some(virq) = self.pci.lock().irqs.get(usize::from(irq_vec)) {
            let _: Result<(), Status> = virq.trigger(BootInstant::get());
        }
    }

    fn handle_sq_doorbell(&self, queue_id: u16, new_tail: u32) {
        loop {
            let sub = {
                let mut st = self.state.lock();
                let Some(q) = st.queues.get_mut(&queue_id) else {
                    return;
                };
                if q.sq_entries == 0 {
                    return;
                }
                assert!(
                    new_tail < q.sq_entries,
                    "SQ {queue_id} doorbell tail {new_tail} out of range (sq_entries={})",
                    q.sq_entries
                );
                if q.sq_head == new_tail {
                    return;
                }
                let index = q.sq_head;
                q.sq_head = (q.sq_head + 1) % q.sq_entries;

                // Lazily map the contiguous SQ VMO from its base physical address so multi-page
                // contiguous submission rings (e.g. 256-entry 16 KiB SQ 1) and `UnCachedDevice`
                // rings on non-x86_64 work seamlessly under `FakeBti` without `zx_vmo_read`.
                let sq_phys = q.sq_phys;
                let sq_entries = q.sq_entries;
                let sq_mmio = q.sq_mmio.get_or_insert_with(|| {
                    let pinned = self.bti.get_pinned_vmo();
                    let (sq_vmo, base_range) =
                        pinned.find_phys(sq_phys).expect("SQ base physical address not pinned");
                    let base_offset =
                        usize::try_from(base_range.start).expect("SQ VMO offset fits in usize");
                    let ring_bytes = usize::try_from(sq_entries).expect("SQ entries fit in usize")
                        * size_of::<Submission>();
                    map_pinned_vmo(&sq_vmo, base_offset, ring_bytes)
                });
                let entry_offset = usize::try_from(index).expect("SQ index fits in usize")
                    * size_of::<Submission>();
                let mut words = [0u64; size_of::<Submission>() / size_of::<u64>()];
                for (i, word) in words.iter_mut().enumerate() {
                    *word = sq_mmio.load64(entry_offset + i * size_of::<u64>());
                }
                Submission::read_from_bytes(words.as_bytes()).expect("decode Submission")
            };

            let mut cqe = Completion::default();
            cqe.set_command_id(sub.cid())
                .set_sq_id(queue_id)
                .set_status_code_type(StatusCodeType::Generic)
                .set_status_code(GenericStatus::InvalidOpcode as u8);

            // Clone the `Arc` handler before dropping `state.lock()` so callbacks can freely
            // inspect controller state or post completions and concurrent same-opcode requests
            // never race on handler removal.
            let behavior = {
                let st = self.state.lock();
                let table = if queue_id == 0 { &st.admin_handlers } else { &st.io_handlers };
                table.get(&sub.opcode()).cloned()
            };

            match behavior {
                Some(CmdBehavior::Sync(cb)) => {
                    cb(self, &sub, &mut cqe);
                    self.submit_completion(cqe, true);
                }
                Some(CmdBehavior::Async(cb)) => {
                    cb(self, &sub);
                }
                None => {
                    self.submit_completion(cqe, true);
                }
            }
        }
    }

    fn populate_default_identify_controller(
        mdts: u8,
        num_namespaces: u32,
        out: &mut IdentifyController,
    ) {
        out.serial_number[..FAKE_SERIAL_NUMBER.len()]
            .copy_from_slice(FAKE_SERIAL_NUMBER.as_bytes());
        out.model_number[..FAKE_MODEL_NUMBER.len()].copy_from_slice(FAKE_MODEL_NUMBER.as_bytes());
        out.firmware_rev[..FAKE_FIRMWARE_REV.len()].copy_from_slice(FAKE_FIRMWARE_REV.as_bytes());
        out.max_data_transfer = mdts;
        out.sqes = (6 << 4) | 6;
        out.cqes = (4 << 4) | 4;
        out.max_cmd = 256;
        out.num_namespaces = num_namespaces.max(1);
        out.vwc = 1;
    }

    fn install_default_admin_commands(self: &Arc<Self>) {
        // Identify (0x06)
        self.add_async_admin_command(AdminCommandOpcode::Identify, |ctrl, sub| {
            let mut cqe = Completion::default();
            cqe.set_command_id(sub.cid())
                .set_sq_id(0)
                .set_status_code_type(StatusCodeType::Generic)
                .set_status_code(GenericStatus::Success as u8);

            let cns = sub.cdw10 & 0xff;
            match cns {
                x if x == IdentifyCns::IdentifyController as u32 => {
                    let (mdts, ns_count) = {
                        let st = ctrl.state.lock();
                        (
                            st.max_data_transfer,
                            u32::try_from(st.namespaces.len()).unwrap_or(u32::MAX),
                        )
                    };
                    let mut id = IdentifyController::default();
                    Self::populate_default_identify_controller(mdts, ns_count, &mut id);
                    ctrl.dma_write_prp(sub.prp1(), sub.prp2(), id.as_bytes());
                }
                x if x == IdentifyCns::ActiveNamespaceList as u32 => {
                    let mut list = IdentifyActiveNamespaces::default();
                    for (idx, &nsid) in ctrl.state.lock().namespaces.keys().enumerate() {
                        if idx < list.nsid.len() {
                            list.nsid[idx] = nsid;
                        }
                    }
                    ctrl.dma_write_prp(sub.prp1(), sub.prp2(), list.as_bytes());
                }
                x if x == IdentifyCns::IdentifyNamespace as u32 => {
                    let ns_cfg = ctrl.state.lock().namespaces.get(&sub.namespace_id).cloned();
                    match ns_cfg {
                        Some(cfg) => {
                            let mut ns = IdentifyNamespace::default();
                            cfg.fill_identify(&mut ns);
                            ctrl.dma_write_prp(sub.prp1(), sub.prp2(), ns.as_bytes());
                        }
                        None => {
                            cqe.set_status_code(GenericStatus::InvalidNamespaceOrFormat as u8);
                        }
                    }
                }
                _ => {
                    cqe.set_status_code(GenericStatus::InvalidField as u8);
                }
            }
            ctrl.submit_completion(cqe, true);
        });

        // Get Features (0x0a)
        self.add_admin_command(AdminCommandOpcode::GetFeatures, |_ctrl, sub, cqe| {
            if (sub.cdw10 & 0xff) == u32::from(FeatureId::VolatileWriteCache as u8) {
                cqe.set_volatile_write_cache_enabled(true)
                    .set_status_code(GenericStatus::Success as u8);
            } else {
                cqe.set_status_code(GenericStatus::InvalidField as u8);
            }
        });

        // Set Features (0x09)
        self.add_admin_command(AdminCommandOpcode::SetFeatures, |_ctrl, sub, cqe| {
            if (sub.cdw10 & 0xff) == u32::from(FeatureId::NumberOfQueues as u8) {
                let req_sq = ((sub.cdw11 & 0xffff) + 1) as u16;
                let req_cq = ((sub.cdw11 >> 16) + 1) as u16;
                cqe.set_num_queues(req_sq, req_cq).set_status_code(GenericStatus::Success as u8);
            } else {
                cqe.set_status_code(GenericStatus::InvalidField as u8);
            }
        });

        // Create I/O Completion Queue (0x05)
        self.add_async_admin_command(AdminCommandOpcode::CreateIoCompletionQueue, |ctrl, sub| {
            let qid = (sub.cdw10 & 0xffff) as u16;
            let qsize = (sub.cdw10 >> 16) + 1;
            let iv = (sub.cdw11 >> 16) as u16;
            let ien = (sub.cdw11 & 0b10) != 0;
            {
                let mut st = ctrl.state.lock();
                st.io_cq_interrupt_vector = Some(iv);
                let entry = st.queues.entry(qid).or_default();
                entry.cq_phys = sub.prp1() as usize;
                entry.cq_entries = qsize;
                entry.cq_head = 0;
                entry.cq_tail = 0;
                entry.cq_phase = true;
                entry.cq_mmio = None;
                entry.irq_vector = iv;
                entry.irq_enabled = ien;
            }
            let mut cqe = Completion::default();
            cqe.set_command_id(sub.cid())
                .set_sq_id(0)
                .set_status_code_type(StatusCodeType::Generic)
                .set_status_code(GenericStatus::Success as u8);
            ctrl.submit_completion(cqe, true);
        });

        // Create I/O Submission Queue (0x01)
        self.add_async_admin_command(AdminCommandOpcode::CreateIoSubmissionQueue, |ctrl, sub| {
            let qid = (sub.cdw10 & 0xffff) as u16;
            let qsize = (sub.cdw10 >> 16) + 1;
            {
                let mut st = ctrl.state.lock();
                let entry = st.queues.entry(qid).or_default();
                entry.sq_phys = sub.prp1() as usize;
                entry.sq_entries = qsize;
                entry.sq_head = 0;
                entry.sq_mmio = None;
            }
            let mut cqe = Completion::default();
            cqe.set_command_id(sub.cid())
                .set_sq_id(0)
                .set_status_code_type(StatusCodeType::Generic)
                .set_status_code(GenericStatus::Success as u8);
            ctrl.submit_completion(cqe, true);
        });

        // Delete I/O Submission Queue (0x00)
        self.add_admin_command(AdminCommandOpcode::DeleteIoSubmissionQueue, |ctrl, sub, cqe| {
            let qid = (sub.cdw10 & 0xffff) as u16;
            if qid == 0 {
                cqe.set_status_code(GenericStatus::InvalidField as u8);
                return;
            }
            {
                let mut st = ctrl.state.lock();
                if let Some(q) = st.queues.get_mut(&qid) {
                    q.sq_phys = 0;
                    q.sq_entries = 0;
                    q.sq_head = 0;
                    q.sq_mmio = None;
                    if q.cq_entries == 0 {
                        st.queues.remove(&qid);
                    }
                }
            }
            ctrl.regs.record_shutdown_event(ShutdownEvent::DeleteIoSubmissionQueue(qid));
            cqe.set_status_code(GenericStatus::Success as u8);
        });

        // Delete I/O Completion Queue (0x04)
        self.add_admin_command(AdminCommandOpcode::DeleteIoCompletionQueue, |ctrl, sub, cqe| {
            let qid = (sub.cdw10 & 0xffff) as u16;
            if qid == 0 {
                cqe.set_status_code(GenericStatus::InvalidField as u8);
                return;
            }
            {
                let mut st = ctrl.state.lock();
                if let Some(q) = st.queues.remove(&qid)
                    && usize::from(q.irq_vector) < 32
                    && !Self::any_cq_pending_for_vector(&st.queues, q.irq_vector)
                {
                    ctrl.regs.inner.lock().pending_irq_mask &= !(1u32 << q.irq_vector);
                }
            }
            ctrl.regs.record_shutdown_event(ShutdownEvent::DeleteIoCompletionQueue(qid));
            cqe.set_status_code(GenericStatus::Success as u8);
        });
    }

    fn install_default_io_commands(self: &Arc<Self>) {
        // Default NVM Write (0x01) backed by sparse per-(nsid, lba) storage via PRP DMA.
        self.add_io_command(IoCommandOpcode::Write, |ctrl, sub, cqe| {
            let nsid = sub.namespace_id;
            let start_lba = sub.start_lba();
            let nlb = u64::from(sub.nlb_block_count());
            let Some((block_count, block_size)) = ctrl
                .state
                .lock()
                .namespaces
                .get(&nsid)
                .map(|cfg| (cfg.block_count, cfg.active_block_size()))
            else {
                cqe.set_status_code(GenericStatus::InvalidNamespaceOrFormat as u8);
                return;
            };
            if start_lba.checked_add(nlb).is_none_or(|end| end > block_count) {
                cqe.set_status_code(GenericStatus::InvalidField as u8);
                return;
            }
            let total_bytes = usize::try_from(nlb).expect("nlb fits") * block_size;
            let data = ctrl.dma_read_prp(sub.prp1(), sub.prp2(), total_bytes);
            {
                let mut st = ctrl.state.lock();
                for (idx, block) in data.chunks_exact(block_size).enumerate() {
                    st.storage.insert((nsid, start_lba + idx as u64), block.to_vec());
                }
            }
            cqe.set_status_code(GenericStatus::Success as u8);
        });

        // Default NVM Read (0x02) backed by sparse per-(nsid, lba) storage via PRP DMA.
        self.add_io_command(IoCommandOpcode::Read, |ctrl, sub, cqe| {
            let nsid = sub.namespace_id;
            let start_lba = sub.start_lba();
            let nlb = u64::from(sub.nlb_block_count());
            let Some((block_count, block_size)) = ctrl
                .state
                .lock()
                .namespaces
                .get(&nsid)
                .map(|cfg| (cfg.block_count, cfg.active_block_size()))
            else {
                cqe.set_status_code(GenericStatus::InvalidNamespaceOrFormat as u8);
                return;
            };
            if start_lba.checked_add(nlb).is_none_or(|end| end > block_count) {
                cqe.set_status_code(GenericStatus::InvalidField as u8);
                return;
            }
            let total_bytes = usize::try_from(nlb).expect("nlb fits") * block_size;
            let mut payload = vec![0u8; total_bytes];
            {
                let st = ctrl.state.lock();
                for idx in 0..usize::try_from(nlb).expect("nlb fits") {
                    if let Some(saved) = st.storage.get(&(nsid, start_lba + idx as u64)) {
                        let start = idx * block_size;
                        payload[start..start + block_size].copy_from_slice(saved);
                    }
                }
            }
            ctrl.dma_write_prp(sub.prp1(), sub.prp2(), &payload);
            cqe.set_status_code(GenericStatus::Success as u8);
        });

        // Default NVM Flush (0x00).
        self.add_io_command(IoCommandOpcode::Flush, |ctrl, sub, cqe| {
            let nsid = sub.namespace_id;
            let mut st = ctrl.state.lock();
            if !st.namespaces.contains_key(&nsid) {
                cqe.set_status_code(GenericStatus::InvalidNamespaceOrFormat as u8);
                return;
            }
            *st.flush_counts.entry(nsid).or_insert(0) += 1;
            cqe.set_status_code(GenericStatus::Success as u8);
        });
    }

    /// Returns a BAR 0 MMIO region trapping into this controller's [`FakeRegisters`].
    pub fn bar0_mmio(&self) -> FakeMmio {
        MmioRegion::new(self.regs.clone()).into_split_send()
    }

    /// Spawns a `fuchsia.hardware.pci/Device` server for this controller and returns a client.
    pub fn pci_client(self: &Arc<Self>) -> fidl_next::Client<fpci::Device> {
        let (client_end, server_end) = fidl_next::fuchsia::create_channel();
        server_end.spawn_on(FakePciServer { ctrl: Arc::clone(self) }, &Scope::current());
        client_end.spawn()
    }

    pub fn make_harness(
        self: &Arc<Self>,
        node_token: Option<Event>,
    ) -> (TestHarness<NvmeDriver>, mpsc::UnboundedReceiver<InspectSinkRequestStream>) {
        let (inspect_tx, inspect_rx) = mpsc::unbounded();
        let mut service_fs = ServiceFs::new();
        service_fs.dir("svc").add_fidl_service(move |stream: InspectSinkRequestStream| {
            // Tests that do not inspect `inspect_rx` drop the receiver; ignore send errors.
            let _: Result<(), mpsc::TrySendError<InspectSinkRequestStream>> =
                inspect_tx.unbounded_send(stream);
        });
        let pci_offer = fdf_component::ServiceOffer::<fpci::Service>::new_next()
            .add_default_named_next(
                &mut service_fs,
                "pci",
                FakePciService { ctrl: Arc::clone(self), scope: Scope::current() },
            )
            .build_zircon_offer_next();

        let mut harness =
            TestHarness::<NvmeDriver>::new().set_driver_incoming(service_fs).add_offer(pci_offer);
        if let Some(tok) = node_token {
            harness = harness.set_node_token(tok);
        }
        (harness, inspect_rx)
    }
}

impl Drop for FakeController {
    fn drop(&mut self) {
        if let Ok(koid) = self.bar0_vmo.koid() {
            FAKE_BAR0_REGISTERS.lock().remove(&koid);
        }
    }
}

/// Serves `fuchsia.hardware.pci/Service` for a [`FakeController`].
struct FakePciService {
    ctrl: Arc<FakeController>,
    scope: ScopeHandle,
}

impl fpci::ServiceHandler for FakePciService {
    fn device(&self, server_end: fidl_next::ServerEnd<fpci::Device>) {
        server_end.spawn_on(FakePciServer { ctrl: Arc::clone(&self.ctrl) }, &self.scope);
    }
}

/// Serves `fuchsia.hardware.pci/Device` backed by the PCI state of a [`FakeController`].
struct FakePciServer {
    ctrl: Arc<FakeController>,
}

impl FakePciServer {
    fn interrupt_modes(&self) -> InterruptModes {
        let pci = self.ctrl.pci.lock();
        match pci.supported_mode {
            InterruptMode::MsiX => InterruptModes {
                has_legacy: true,
                msi_count: pci.max_irqs as u8,
                msix_count: pci.max_irqs as u16,
            },
            InterruptMode::Msi => {
                InterruptModes { has_legacy: true, msi_count: pci.max_irqs as u8, msix_count: 0 }
            }
            InterruptMode::Legacy => {
                InterruptModes { has_legacy: pci.max_irqs >= 1, msi_count: 0, msix_count: 0 }
            }
            InterruptMode::Disabled => {
                InterruptModes { has_legacy: false, msi_count: 0, msix_count: 0 }
            }
        }
    }

    fn apply_interrupt_mode(
        &self,
        mode: InterruptMode,
        requested_irq_count: u32,
    ) -> Result<(), Status> {
        if self.ctrl.regs.inner.lock().simulate_removed {
            return Err(Status::IO_NOT_PRESENT);
        }
        let is_ready = self.ctrl.regs.csts().ready();
        let mut pci = self.ctrl.pci.lock();
        if is_ready && mode != InterruptMode::Disabled {
            pci.irq_configured_while_ready = true;
        }
        if mode == InterruptMode::Disabled {
            pci.configured_mode = InterruptMode::Disabled;
            pci.configured_irq_count = 0;
            return Ok(());
        }
        if requested_irq_count == 0 || requested_irq_count > pci.max_irqs {
            return Err(Status::INVALID_ARGS);
        }
        let mode_supported = match mode {
            InterruptMode::MsiX => pci.supported_mode == InterruptMode::MsiX,
            InterruptMode::Msi => {
                matches!(pci.supported_mode, InterruptMode::MsiX | InterruptMode::Msi)
            }
            InterruptMode::Legacy => requested_irq_count == 1,
            InterruptMode::Disabled => false,
        };
        if !mode_supported {
            return Err(Status::NOT_SUPPORTED);
        }
        pci.configured_mode = mode;
        pci.configured_irq_count = requested_irq_count;
        if matches!(mode, InterruptMode::MsiX | InterruptMode::Msi) {
            // Real PCI bus driver enables bus mastering when MSI/MSI-X is enabled.
            pci.bus_master_enabled = true;
        }
        Ok(())
    }

    fn map_vector(&self, which_irq: u32) -> Result<Interrupt, Status> {
        let is_ready = self.ctrl.regs.csts().ready();
        let mut pci = self.ctrl.pci.lock();
        if is_ready {
            pci.irq_mapped_while_ready = true;
        }
        if which_irq >= pci.configured_irq_count {
            return Err(Status::INVALID_ARGS);
        }
        pci.mapped_irq_vector = Some(which_irq);
        let dup = pci.irqs[which_irq as usize].duplicate_handle(Rights::SAME_RIGHTS)?;
        Ok(Interrupt::from(NullableHandle::from(dup)))
    }

    fn apply_bus_mastering(&self, enabled: bool) -> Result<(), Status> {
        let csts = self.ctrl.regs.csts();
        let cc = self.ctrl.regs.cc();
        let saw_normal = self.ctrl.regs.saw_normal_shutdown();
        let mut pci = self.ctrl.pci.lock();
        if !enabled && pci.fail_disable_bus_mastering {
            return Err(Status::IO_NOT_PRESENT);
        }
        if enabled && csts.ready() {
            pci.bme_enabled_while_ready = true;
        }
        if !enabled {
            if saw_normal {
                pci.bme_disabled_after_normal_shutdown = true;
            }
            if !cc.enabled() && !csts.ready() {
                pci.bme_disabled_after_controller_disabled = true;
            }
        }
        pci.bus_master_enabled = enabled;
        Ok(())
    }
}

impl fpci::DeviceServerHandler for FakePciServer {
    async fn get_device_info(&mut self, responder: Responder<fpci::device::GetDeviceInfo>) {
        let info = fpci::DeviceInfo {
            vendor_id: 0,
            device_id: 0,
            base_class: 0,
            sub_class: 0,
            program_interface: 0,
            revision_id: 0,
            bus_id: 0,
            dev_id: 0,
            func_id: 0,
            padding: (),
        };
        let _: Result<(), _> = responder.respond(&info).await;
    }

    async fn get_bar(
        &mut self,
        request: Request<fpci::device::GetBar>,
        responder: Responder<fpci::device::GetBar>,
    ) {
        let bar_id = request.payload().bar_id;
        if bar_id != NVME_PCI_BAR {
            let _: Result<(), _> = responder.respond_err(Status::NOT_FOUND).await;
            return;
        }
        let vmo = self.ctrl.bar0_vmo.duplicate_handle(Rights::SAME_RIGHTS).expect("dup bar 0 vmo");
        let bar = fpci::Bar {
            bar_id,
            size: BAR0_TEST_SIZE as u64,
            address: 0,
            result: fpci::BarResult::Vmo(vmo),
        };
        let _: Result<(), _> = responder.respond(bar).await;
    }

    async fn set_bus_mastering(
        &mut self,
        request: Request<fpci::device::SetBusMastering>,
        responder: Responder<fpci::device::SetBusMastering>,
    ) {
        let _: Result<(), _> = match self.apply_bus_mastering(request.payload().enabled) {
            Ok(()) => responder.respond(()).await,
            Err(status) => responder.respond_err(status).await,
        };
    }

    async fn reset_device(&mut self, responder: Responder<fpci::device::ResetDevice>) {
        let _: Result<(), _> = responder.respond_err(Status::NOT_SUPPORTED).await;
    }

    async fn map_interrupt(
        &mut self,
        request: Request<fpci::device::MapInterrupt>,
        responder: Responder<fpci::device::MapInterrupt>,
    ) {
        let _: Result<(), _> = match self.map_vector(request.payload().which_irq) {
            Ok(interrupt) => responder.respond(interrupt).await,
            Err(status) => responder.respond_err(status).await,
        };
    }

    async fn get_interrupt_modes(&mut self, responder: Responder<fpci::device::GetInterruptModes>) {
        let _: Result<(), _> = responder.respond(&self.interrupt_modes()).await;
    }

    async fn set_interrupt_mode(
        &mut self,
        request: Request<fpci::device::SetInterruptMode>,
        responder: Responder<fpci::device::SetInterruptMode>,
    ) {
        let payload = request.payload();
        let _: Result<(), _> =
            match self.apply_interrupt_mode(payload.mode, payload.requested_irq_count) {
                Ok(()) => responder.respond(()).await,
                Err(status) => responder.respond_err(status).await,
            };
    }

    async fn read_config8(
        &mut self,
        _request: Request<fpci::device::ReadConfig8>,
        responder: Responder<fpci::device::ReadConfig8>,
    ) {
        let _: Result<(), _> = responder.respond_err(Status::NOT_SUPPORTED).await;
    }

    async fn read_config16(
        &mut self,
        _request: Request<fpci::device::ReadConfig16>,
        responder: Responder<fpci::device::ReadConfig16>,
    ) {
        let _: Result<(), _> = responder.respond_err(Status::NOT_SUPPORTED).await;
    }

    async fn read_config32(
        &mut self,
        _request: Request<fpci::device::ReadConfig32>,
        responder: Responder<fpci::device::ReadConfig32>,
    ) {
        let _: Result<(), _> = responder.respond_err(Status::NOT_SUPPORTED).await;
    }

    async fn write_config8(
        &mut self,
        _request: Request<fpci::device::WriteConfig8>,
        responder: Responder<fpci::device::WriteConfig8>,
    ) {
        let _: Result<(), _> = responder.respond_err(Status::NOT_SUPPORTED).await;
    }

    async fn write_config16(
        &mut self,
        _request: Request<fpci::device::WriteConfig16>,
        responder: Responder<fpci::device::WriteConfig16>,
    ) {
        let _: Result<(), _> = responder.respond_err(Status::NOT_SUPPORTED).await;
    }

    async fn write_config32(
        &mut self,
        _request: Request<fpci::device::WriteConfig32>,
        responder: Responder<fpci::device::WriteConfig32>,
    ) {
        let _: Result<(), _> = responder.respond_err(Status::NOT_SUPPORTED).await;
    }

    async fn get_capabilities(
        &mut self,
        _request: Request<fpci::device::GetCapabilities>,
        responder: Responder<fpci::device::GetCapabilities>,
    ) {
        let _: Result<(), _> = responder.respond(&Vec::<u8>::new()).await;
    }

    async fn get_extended_capabilities(
        &mut self,
        _request: Request<fpci::device::GetExtendedCapabilities>,
        responder: Responder<fpci::device::GetExtendedCapabilities>,
    ) {
        let _: Result<(), _> = responder.respond(&Vec::<u16>::new()).await;
    }

    async fn get_bti(
        &mut self,
        request: Request<fpci::device::GetBti>,
        responder: Responder<fpci::device::GetBti>,
    ) {
        let bti = if request.payload().index == 0 {
            self.ctrl.bti.duplicate_handle(Rights::SAME_RIGHTS)
        } else {
            Err(Status::NOT_FOUND)
        };
        let _: Result<(), _> = match bti {
            Ok(bti) => responder.respond(bti).await,
            Err(status) => responder.respond_err(status).await,
        };
    }
}
