// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fake UFS host controller and device for unit and integration tests.

use crate::UfsError;
use crate::constants::{GEOMETRY_SIZE_UNIT, MIN_LOGICAL_BLOCK_SIZE, OCS_OFFSET, UTRD_OCS_MASK};
use crate::descriptors::{DescriptorType, DeviceDescriptor, GeometryDescriptor};
use crate::registers::{
    HostControllerEnableReg, HostControllerStatusReg, HostUicErrorCodeDataLinkLayerReg,
    HostUicErrorCodeDmeReg, HostUicErrorCodeNetworkLayerReg, HostUicErrorCodePhyAdapterLayerReg,
    HostUicErrorCodeTransportLayerReg, InterruptStatusReg, PowerModeStatus, UicCommandArgument2Reg,
    UicCommandArgument3Reg, UicCommandReg, UtrListClearReg, UtrListDoorBellReg,
};
use crate::request_list::{DataDirection, TransferRequestDescriptor};
use crate::scsi::{InquiryData, ReadCapacity10Data, ScsiOpcode};
use crate::transfer_request_processor::TransferRequestProcessor;
use fuchsia_sync::Mutex;
use mmio::region::MmioRegion;
use mmio::vmo::{VmoMapping, VmoMemory};
use mmio::{Mmio, MmioError, ReadableRegister, Register, WritableRegister};
use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use zerocopy::byteorder::big_endian::{U16, U32, U64};
use zerocopy::{FromBytes, IntoBytes};

/// `HCS.DP`: a device is attached to the link.
pub const HCS_DEVICE_PRESENT: u32 = 1 << 0;
/// `HCS.UTRLRDY`: the controller accepts UTP Transfer Request List commands.
pub const HCS_UTRL_READY: u32 = 1 << 1;
/// `HCS.UTMRLRDY`: the controller accepts UTP Task Management Request List commands.
pub const HCS_UTMRL_READY: u32 = 1 << 2;
/// `HCS.UCRDY`: the controller accepts a UIC command.
pub const HCS_UIC_COMMAND_READY: u32 = 1 << 3;
/// `HCS` bits set while the link and transfer lists are active (`DP | UTRLRDY | UTMRLRDY | UCRDY`).
pub const HCS_ACTIVE_LINK: u32 =
    HCS_DEVICE_PRESENT | HCS_UTRL_READY | HCS_UTMRL_READY | HCS_UIC_COMMAND_READY;
/// `CAP.AUTOH8`: the controller supports auto-hibernate.
pub const CAP_AUTO_HIBERNATE_SUPPORT: u32 = 1 << 23;

/// Returns an `HCS` value whose `UPMCRS` field reads `status`.
pub fn hcs_power_mode_status(status: PowerModeStatus) -> u32 {
    (status as u32) << 8
}

/// Fakes the UFS device behind the host controller: its descriptors and SCSI command responses.
pub struct FakeUfs {
    pub device_desc: DeviceDescriptor,
    pub geometry_desc: GeometryDescriptor,
}

impl FakeUfs {
    /// Creates a new `FakeUfs` with 4 logical units.
    pub fn new() -> Self {
        Self {
            device_desc: DeviceDescriptor {
                length: size_of::<DeviceDescriptor>() as u8,
                descriptor_idn: DescriptorType::Device as u8,
                device: 0x00,
                device_class: 0x00,
                device_sub_class: 0x01,
                protocol: 0x00,
                number_lu: 0x04,
                number_wlu: 0x04,
                init_power_mode: 0x01,
                high_priority_lun: 0x7F,
                spec_version: U16::new(0x0310),
                ud0_base_offset: 0x16,
                ud_config_p_length: 0x1A,
                ..Default::default()
            },
            geometry_desc: GeometryDescriptor {
                length: size_of::<GeometryDescriptor>() as u8,
                descriptor_idn: DescriptorType::Geometry as u8,
                total_raw_device_capacity: U64::new(0x8000), // 16 MiB in 512 B sectors
                max_number_lu: 0x01,
                segment_size: U32::new(GEOMETRY_SIZE_UNIT),
                allocation_unit_size: 1,
                ..Default::default()
            },
        }
    }

    /// Returns the data-in bytes a SCSI command `cdb` produces on the fake device, or
    /// `CheckCondition` for an unsupported read.
    pub fn execute_scsi_cmd(
        &mut self,
        cdb: &[u8],
        direction: DataDirection,
    ) -> Result<Vec<u8>, UfsError> {
        const TEST_UNIT_READY: u8 = ScsiOpcode::TestUnitReady as u8;
        const INQUIRY: u8 = ScsiOpcode::Inquiry as u8;
        const READ_CAPACITY_10: u8 = ScsiOpcode::ReadCapacity10 as u8;
        const READ_10: u8 = ScsiOpcode::Read10 as u8;
        const READ_16: u8 = ScsiOpcode::Read16 as u8;
        if self.device_desc.number_lu == 0 {
            return Err(UfsError::CheckCondition);
        }
        match *cdb.first().ok_or(UfsError::InvalidParameter)? {
            TEST_UNIT_READY => Ok(Vec::new()),
            INQUIRY => {
                let inquiry = InquiryData {
                    peripheral_device_type: 0x00,
                    rmb: 0x00,
                    version: 0x06,
                    response_data_format: 0x02,
                    additional_length: 31,
                    vendor_id: *b"FUCHSIA ",
                    product_id: *b"UFS MOCK DEVICE ",
                    product_revision: *b"1.00",
                    ..Default::default()
                };
                Ok(inquiry.as_bytes().to_vec())
            }
            READ_CAPACITY_10 => {
                // The geometry descriptor counts 512-byte sectors; expose 4 KiB blocks.
                let sectors = self.geometry_desc.total_raw_device_capacity.get();
                let capacity = ReadCapacity10Data {
                    returned_logical_block_address: U32::new((sectors / 8 - 1) as u32),
                    block_length_in_bytes: U32::new(MIN_LOGICAL_BLOCK_SIZE),
                };
                Ok(capacity.as_bytes().to_vec())
            }
            READ_10 | READ_16 => Ok(vec![0xAA; MIN_LOGICAL_BLOCK_SIZE as usize]),
            _ if direction == DataDirection::HostToDevice => Ok(Vec::new()),
            _ => Err(UfsError::CheckCondition),
        }
    }
}

/// Serializes read-modify-write updates of `IS` and `UTRLDBR`, which both the driver (through
/// [`FakeMmio`]) and the fake hardware (through [`FakeUtp`] and [`complete_uic_command`]) change.
/// Real hardware applies these updates atomically. Without the lock, a store from one side can
/// drop a bit that the other side set between its load and store. One process-wide lock is
/// enough because each critical section is a single load and store.
static SHARED_REGISTER_LOCK: Mutex<()> = Mutex::new(());

/// Issues a full-system memory barrier to order plain VMO register and descriptor accesses across
/// the driver and fake-hardware threads.
fn fake_register_fence() {
    // ORDERING: Fake registers (`CachePolicy::UnCachedDevice` -> `Device-nGnRE`) and DMA buffers
    // (`CachePolicy::UnCached` -> `Device-nGnRnE`) live in RAM-backed VMOs mapped Outer Shareable
    // on arm64 rather than real device registers. `std::sync::atomic::fence(Ordering::SeqCst)`
    // emits `dmb ish` (Inner Shareable only) on aarch64 and `fence rw,rw` on riscv64, which do not
    // order Outer Shareable Device or RISC-V `io` accesses on real silicon. Use a full-system
    // barrier so both threads observe fake register and descriptor accesses in program order.
    #[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
    std::sync::atomic::fence(Ordering::SeqCst);
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `dsb sy` is an unprivileged ARMv8-A full-system data synchronization barrier (and a
    // full compiler memory fence without `nomem`/`readonly`) that does not access registers, the
    // stack, or condition flags.
    unsafe {
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
    #[cfg(target_arch = "riscv64")]
    // SAFETY: `fence iorw,iorw` is an unprivileged RISC-V full-system memory and I/O barrier (and
    // a full compiler memory fence without `nomem`/`readonly`) that does not access registers, the
    // stack, or flags.
    unsafe {
        core::arch::asm!("fence iorw,iorw", options(nostack, preserves_flags));
    }
}

/// Runs a fake register load or store with a full fence before and after it.
fn ordered_register_access<T>(op: impl FnOnce() -> T) -> T {
    fake_register_fence();
    let res = op();
    fake_register_fence();
    res
}

/// Holds `SHARED_REGISTER_LOCK` across both fences so the next holder's load follows this store.
fn ordered_shared_register_access<T>(op: impl FnOnce() -> T) -> T {
    let _guard = SHARED_REGISTER_LOCK.lock();
    ordered_register_access(op)
}

/// Driver-side MMIO backed by a plain VMO that emulates the register semantics the driver relies
/// on: `IS` is write-1-to-clear, `UTRLDBR` is write-1-to-set, `UTRLCLR` clears `0` bits in
/// `UTRLDBR`, and `UECPA..UECDME` clear on read. Other registers are plain memory; the fake
/// hardware updates them through [`FakeUtp::regs`] or its own VMO mapping.
pub struct FakeMmio {
    inner: MmioRegion<VmoMemory>,
    clear_inner: Mutex<MmioRegion<VmoMemory>>,
    power_domain: Option<Arc<AtomicBool>>,
    unpowered_accesses: AtomicU32,
    hce_stuck: bool,
    hce_enable_stuck: bool,
    hce_disable_writes: AtomicU32,
    utrlclr_writes: AtomicU32,
    uic_error_reads: AtomicU32,
    read_barriers: AtomicU32,
}

impl FakeMmio {
    /// Maps `size` bytes of `vmo`.
    pub fn new(vmo: &zx::Vmo, size: usize) -> Self {
        let mapped_vmo = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let clear_vmo = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        Self {
            inner: VmoMapping::map(0, size, mapped_vmo).unwrap(),
            clear_inner: Mutex::new(VmoMapping::map(0, size, clear_vmo).unwrap()),
            power_domain: None,
            unpowered_accesses: AtomicU32::new(0),
            hce_stuck: false,
            hce_enable_stuck: false,
            hce_disable_writes: AtomicU32::new(0),
            utrlclr_writes: AtomicU32::new(0),
            uic_error_reads: AtomicU32::new(0),
            read_barriers: AtomicU32::new(0),
        }
    }

    /// Tracks 32-bit MMIO reads/writes issued while `powered` is `false`.
    pub fn with_power_domain(mut self, powered: Arc<AtomicBool>) -> Self {
        self.power_domain = Some(powered);
        self
    }

    /// Number of 32-bit MMIO accesses issued while the attached power domain was off.
    pub fn unpowered_accesses(&self) -> u32 {
        self.unpowered_accesses.load(Ordering::Acquire)
    }

    fn check_powered(&self) {
        if let Some(ref powered) = self.power_domain
            && !powered.load(Ordering::Acquire)
        {
            self.unpowered_accesses.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// When `stuck` is `true`, ignores writes that clear `HCE` (`bit 0 == 0`).
    pub fn set_hce_stuck(&mut self, stuck: bool) {
        self.hce_stuck = stuck;
    }

    /// When `stuck` is `true`, ignores writes that set `HCE` (`bit 0 == 1`).
    pub fn set_hce_enable_stuck(&mut self, stuck: bool) {
        self.hce_enable_stuck = stuck;
    }

    /// Number of driver writes that cleared `HCE` (`bit 0 == 0`).
    pub fn hce_disable_writes(&self) -> u32 {
        // ORDERING: Standalone test counter tracking `HCE = 0` writes.
        self.hce_disable_writes.load(Ordering::Relaxed)
    }

    /// Number of driver writes to `UTRLCLR`.
    pub fn utrlclr_writes(&self) -> u32 {
        // ORDERING: Standalone test counter tracking `UTRLCLR` writes.
        self.utrlclr_writes.load(Ordering::Relaxed)
    }

    /// Number of driver reads across `UECPA..UECDME`.
    pub fn uic_error_reads(&self) -> u32 {
        // ORDERING: Standalone test counter tracking read-to-clear UIC register accesses.
        self.uic_error_reads.load(Ordering::Relaxed)
    }

    /// Number of `Mmio::read_barrier()` calls issued through this MMIO.
    pub fn read_barriers(&self) -> u32 {
        // ORDERING: Standalone test counter tracking read barriers.
        self.read_barriers.load(Ordering::Relaxed)
    }
}

impl Mmio for FakeMmio {
    fn len(&self) -> usize {
        self.inner.len()
    }

    fn align_offset(&self, align: usize) -> usize {
        self.inner.align_offset(align)
    }

    fn try_load8(&self, offset: usize) -> Result<u8, MmioError> {
        ordered_register_access(|| self.inner.try_load8(offset))
    }

    fn try_load16(&self, offset: usize) -> Result<u16, MmioError> {
        ordered_register_access(|| self.inner.try_load16(offset))
    }

    fn try_load32(&self, offset: usize) -> Result<u32, MmioError> {
        self.check_powered();
        ordered_register_access(|| {
            let val = self.inner.try_load32(offset)?;
            if matches!(
                offset,
                HostUicErrorCodePhyAdapterLayerReg::OFFSET
                    | HostUicErrorCodeDataLinkLayerReg::OFFSET
                    | HostUicErrorCodeNetworkLayerReg::OFFSET
                    | HostUicErrorCodeTransportLayerReg::OFFSET
                    | HostUicErrorCodeDmeReg::OFFSET
            ) {
                // ORDERING: Standalone test counter tracking read-to-clear UIC register accesses.
                self.uic_error_reads.fetch_add(1, Ordering::Relaxed);
                if val != 0 {
                    self.clear_inner.lock().store32(offset, 0);
                }
            }
            Ok(val)
        })
    }

    fn try_load64(&self, offset: usize) -> Result<u64, MmioError> {
        ordered_register_access(|| self.inner.try_load64(offset))
    }

    fn try_store8(&mut self, offset: usize, value: u8) -> Result<(), MmioError> {
        ordered_register_access(|| self.inner.try_store8(offset, value))
    }

    fn try_store16(&mut self, offset: usize, value: u16) -> Result<(), MmioError> {
        ordered_register_access(|| self.inner.try_store16(offset, value))
    }

    fn try_store32(&mut self, offset: usize, value: u32) -> Result<(), MmioError> {
        self.check_powered();
        ordered_shared_register_access(|| {
            let value = match offset {
                HostControllerEnableReg::OFFSET if (value & 1) != 0 && self.hce_enable_stuck => {
                    return Ok(());
                }
                HostControllerEnableReg::OFFSET if (value & 1) == 0 => {
                    // ORDERING: Standalone test counter tracking `HCE = 0` writes.
                    self.hce_disable_writes.fetch_add(1, Ordering::Relaxed);
                    if self.hce_stuck {
                        return Ok(());
                    }
                    // Model a controller reset. Per UFSHCI 4.0 section 5.3.5 the controller resets
                    // the host UTP layer when `HCE` is set again, and section 5.4.3 gives
                    // `UTRLDBR` a reset value of 0. The fake clears `UTRLDBR` already on the
                    // `HCE = 0` write.
                    self.inner.try_store32(UtrListDoorBellReg::OFFSET, 0)?;
                    fake_register_fence();
                    value
                }
                InterruptStatusReg::OFFSET => self.inner.try_load32(offset)? & !value,
                UtrListDoorBellReg::OFFSET => self.inner.try_load32(offset)? | value,
                UtrListClearReg::OFFSET => {
                    // ORDERING: Standalone test counter tracking `UTRLCLR` writes.
                    self.utrlclr_writes.fetch_add(1, Ordering::Relaxed);
                    let doorbell = self.inner.try_load32(UtrListDoorBellReg::OFFSET)?;
                    return self.inner.try_store32(UtrListDoorBellReg::OFFSET, doorbell & value);
                }
                _ => value,
            };
            self.inner.try_store32(offset, value)
        })
    }

    fn try_store64(&mut self, offset: usize, value: u64) -> Result<(), MmioError> {
        ordered_register_access(|| self.inner.try_store64(offset, value))
    }

    fn write_barrier(&self) {
        self.inner.write_barrier()
    }

    fn read_barrier(&self) {
        // ORDERING: Standalone test counter tracking read barriers.
        self.read_barriers.fetch_add(1, Ordering::Relaxed);
        self.inner.read_barrier()
    }
}

/// Upper bound on any fake-hardware wait, so a driver regression fails instead of hanging.
pub const FAKE_HW_TIMEOUT: Duration = Duration::from_secs(10);

/// Polls `condition` every 100 us until it holds or [`FAKE_HW_TIMEOUT`] passes.
pub fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !condition() {
        if start.elapsed() > FAKE_HW_TIMEOUT {
            return false;
        }
        thread::sleep(Duration::from_micros(100));
    }
    true
}

/// Controller-side view of a transfer request processor: registers, UTRL and UCDs.
pub struct FakeUtp {
    /// Raw register mapping (no W1C/W1S emulation). Read-modify-write updates of `IS` or
    /// `UTRLDBR` must hold `SHARED_REGISTER_LOCK`.
    pub regs: MmioRegion<VmoMemory>,
    /// Mapped UTP Transfer Request List (`UTRL`) DMA buffer.
    utrl: MmioRegion<VmoMemory>,
    /// Mapped per-slot UTP Command Descriptor (`UCD`) DMA buffers.
    ucds: Vec<MmioRegion<VmoMemory>>,
    /// Delivers a transfer completion interrupt to the processor, as the IRQ thread would.
    on_interrupt: Box<dyn Fn() + Send + Sync>,
}

/// Maps `size` bytes of `vmo` for the fake hardware. Register VMOs get the usual MMIO cache
/// policy; DMA buffers already carry the policy the driver set, which cannot change once mapped.
pub fn map_vmo(vmo: &zx::Vmo, size: usize) -> MmioRegion<VmoMemory> {
    let vmo = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
    let policy = match vmo.info().unwrap().cache_policy() {
        zx::CachePolicy::Cached => zx::CachePolicy::UnCachedDevice,
        policy => policy,
    };
    VmoMapping::map_with_cache_policy(0, size, vmo, policy).unwrap()
}

/// Maps `size` bytes of a DMA buffer `vmo` using the cache policy already configured on it.
fn map_dma_vmo(vmo: &zx::Vmo, size: usize) -> MmioRegion<VmoMemory> {
    let vmo = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
    let policy = vmo.info().unwrap().cache_policy();
    VmoMapping::map_with_cache_policy(0, size, vmo, policy).unwrap()
}

/// Reads a `T` at `base` with 32-bit loads, as the controller would.
fn load_struct<T: FromBytes + IntoBytes>(region: &MmioRegion<VmoMemory>, base: usize) -> T {
    let mut value = T::new_zeroed();
    for (i, chunk) in value.as_mut_bytes().chunks_exact_mut(4).enumerate() {
        chunk.copy_from_slice(&region.load32(base + i * 4).to_ne_bytes());
    }
    value
}

impl FakeUtp {
    /// Maps the register VMO and all of `processor`'s descriptor buffers. Completions raised
    /// through [`Self::complete`] are delivered to `processor` by interrupt (while it is alive).
    pub fn new<M: Mmio + Send + Sync + 'static>(
        mmio_vmo: &zx::Vmo,
        mmio_size: usize,
        processor: &Arc<TransferRequestProcessor<M>>,
    ) -> Self {
        let weak = Arc::downgrade(processor);
        let on_interrupt = Box::new(move || {
            if let Some(processor) = weak.upgrade() {
                processor.service_interrupt();
            }
        });
        let list = processor.request_list().lock();
        Self {
            regs: map_vmo(mmio_vmo, mmio_size),
            utrl: map_dma_vmo(list.io_buffer().vmo(), list.io_buffer().size()),
            ucds: list
                .request_slots()
                .iter()
                .map(|slot| {
                    map_dma_vmo(slot.command_descriptor_io.vmo(), slot.command_descriptor_io.size())
                })
                .collect(),
            on_interrupt,
        }
    }

    /// Returns `UTRLDBR`.
    pub fn doorbell(&self) -> u32 {
        let doorbell = UtrListDoorBellReg::read(&self.regs).door_bell();
        fake_register_fence();
        doorbell
    }

    /// Waits for `slot`'s doorbell bit to be set.
    pub fn wait_for_doorbell(&self, slot: u8) -> bool {
        wait_until(|| self.doorbell() & (1 << slot) != 0)
    }

    /// Clears `slot`'s doorbell bit, as the controller does on completion. Raises no interrupt.
    pub fn clear_doorbell(&mut self, slot: u8) {
        ordered_shared_register_access(|| {
            let doorbell = UtrListDoorBellReg::read(&self.regs).door_bell() & !(1 << slot);
            self.regs.store32(UtrListDoorBellReg::OFFSET, doorbell);
        });
    }

    /// Returns `slot`'s UTRD.
    pub fn utrd(&self, slot: u8) -> TransferRequestDescriptor {
        load_struct(&self.utrl, slot as usize * size_of::<TransferRequestDescriptor>())
    }

    /// Writes `ocs` into `slot`'s UTRD. Raises no interrupt.
    pub fn set_ocs(&mut self, slot: u8, ocs: u8) {
        let offset = slot as usize * size_of::<TransferRequestDescriptor>() + OCS_OFFSET;
        let dword2 = self.utrl.load32(offset);
        self.utrl.store32(offset, (dword2 & !UTRD_OCS_MASK) | ocs as u32);
    }

    /// Reads `len` bytes of `slot`'s UCD at `offset`.
    pub fn read_ucd(&self, slot: u8, offset: usize, len: usize) -> Vec<u8> {
        (0..len).map(|i| self.ucds[slot as usize].load8(offset + i)).collect()
    }

    /// Writes `bytes` into `slot`'s UCD at `offset`. Raises no interrupt.
    pub fn write_ucd(&mut self, slot: u8, offset: usize, bytes: &[u8]) {
        for (i, byte) in bytes.iter().enumerate() {
            self.ucds[slot as usize].store8(offset + i, *byte);
        }
    }

    /// Reads the request UPIU of `slot` as a `T`.
    pub fn request<T: FromBytes>(&self, slot: u8) -> T {
        T::read_from_bytes(&self.read_ucd(slot, 0, size_of::<T>())).unwrap()
    }

    /// Sets `IS.UTRCS` and delivers the interrupt to the processor, as the controller and IRQ
    /// thread do once a doorbell bit has been cleared.
    pub fn raise_completion_interrupt(&mut self) {
        ordered_shared_register_access(|| {
            let mut is = InterruptStatusReg::read(&self.regs);
            is.set_utp_transfer_request_completion_status(true);
            is.write(&mut self.regs);
        });
        (self.on_interrupt)();
    }

    /// Writes `response` at the UTRD's response offset, sets `ocs` and clears the doorbell bit.
    /// Raises no interrupt; see [`Self::complete`].
    pub fn write_completion(&mut self, slot: u8, response: &[u8], ocs: u8) {
        let offset = self.utrd(slot).response_upiu_offset() as usize * 4;
        self.write_ucd(slot, offset, response);
        self.set_ocs(slot, ocs);
        self.clear_doorbell(slot);
    }

    /// Completes `slot` the way the hardware does: [`Self::write_completion`] followed by
    /// [`Self::raise_completion_interrupt`].
    pub fn complete(&mut self, slot: u8, response: &[u8], ocs: u8) {
        self.write_completion(slot, response, ocs);
        self.raise_completion_interrupt();
    }
}

/// Maps `vmo` for the fake hardware and sets `HCS.UCRDY` on top of `hcs`.
pub fn uic_hardware(vmo: &zx::Vmo, hcs: u32) -> MmioRegion<VmoMemory> {
    let mut regs = map_vmo(vmo, 1024);
    regs.store32(HostControllerStatusReg::OFFSET, hcs | HCS_UIC_COMMAND_READY);
    regs
}

/// Completes the pending UIC command with `result` and `value` by setting `IS.UCCS`.
pub fn complete_uic_command(
    regs: &mut MmioRegion<VmoMemory>,
    result: u32,
    value: u32,
    extra_status: impl FnOnce(&mut InterruptStatusReg),
) {
    let mut arg2 = UicCommandArgument2Reg::from_raw(0);
    arg2.set_result_code(result);
    arg2.write(regs);
    UicCommandArgument3Reg::from_raw(value).write(regs);
    UicCommandReg::from_raw(0).write(regs);
    ordered_shared_register_access(|| {
        let mut is = InterruptStatusReg::read(regs);
        is.set_uic_command_completion_status(true);
        extra_status(&mut is);
        is.write(regs);
    });
}

/// Returns the opcode of the UIC command currently in `UICCMD`.
pub fn uic_opcode(regs: &MmioRegion<VmoMemory>) -> u32 {
    let opcode = UicCommandReg::read(regs).command_opcode();
    fake_register_fence();
    opcode
}

mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_execute_scsi_cmd() {
        let mut fake_ufs = FakeUfs::new();
        let read = DataDirection::DeviceToHost;
        let inq = fake_ufs.execute_scsi_cmd(&[ScsiOpcode::Inquiry as u8], read).unwrap();
        assert_eq!(inq.len(), 36);

        let rd = fake_ufs.execute_scsi_cmd(&[ScsiOpcode::Read10 as u8], read).unwrap();
        assert_eq!(rd.len(), 4096);

        let tur = fake_ufs.execute_scsi_cmd(&[ScsiOpcode::TestUnitReady as u8], read).unwrap();
        assert!(tur.is_empty());

        assert_eq!(fake_ufs.execute_scsi_cmd(&[], read), Err(UfsError::InvalidParameter));
        let write = DataDirection::HostToDevice;
        assert_eq!(fake_ufs.execute_scsi_cmd(&[0xFF], write), Ok(Vec::new()));
        assert_eq!(fake_ufs.execute_scsi_cmd(&[0xFF], read), Err(UfsError::CheckCondition));
    }
}
