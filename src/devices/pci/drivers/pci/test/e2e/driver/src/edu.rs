// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Reference: QEMU hw/misc/edu.c, docs/specs/edu.rst
// (-device edu,addr=12.0,dma_mask=0xffffffffffffffff).

use crate::checks::{BarKind, FlatResult, Tester, map_mmio_bar, wait_irq};
use core::pin::{Pin, pin};
use dma_buffer::ContiguousBuffer;
use fidl_next::Client;
use fidl_next_fuchsia_hardware_pci::{
    self as fpci, CapabilityId, DeviceInfo, ExtendedCapabilityId, InterruptMode, InterruptModes,
};
use fuchsia_async::OnInterrupt;
use mmio::region::MmioRegion;
use mmio::vmo::VmoMemory;
use mmio::{Mmio, Register, register, register_block};
use zx::Status;

// QEMU hw/misc/edu.c: PCI_VENDOR_ID_QEMU (0x1234), edu device ID (0x11e8).
pub const VID: u16 = 0x1234;
pub const DID: u16 = 0x11e8;

// QEMU hw/misc/edu.c: 1 MiB BAR0 MMIO region, 1 MSI vector at cap 0x40.
const BAR0_INDEX: u32 = 0;
const BAR0_SIZE: u64 = 1024 * 1024;
const MSI_VECTORS: u8 = 1;

const MSI_CAP_OFFSETS: &[u8] = &[0x40];
const ABSENT_CAPS: &[CapabilityId] = &[
    CapabilityId::PciPwrMgmt,
    CapabilityId::Agp,
    CapabilityId::Vendor,
    CapabilityId::PciExpress,
    CapabilityId::Msix,
];
const ABSENT_EXT_CAPS: &[ExtendedCapabilityId] = &[
    ExtendedCapabilityId::AdvancedErrorReporting,
    ExtendedCapabilityId::DeviceSerialNumber,
    ExtendedCapabilityId::Vendor,
    ExtendedCapabilityId::ResizableBar,
];

// QEMU docs/specs/edu.rst: ID register is 0xRRrr00ed (major, minor, 0xed signature).
const EDU_ID_MAJOR: u8 = 0x01;
const EDU_ID_MINOR: u8 = 0x00;
const EDU_ID_SIG: u8 = 0xed;
const LIVENESS_PATTERN: u32 = 0xa55a_1234;
// QEMU docs/specs/edu.rst: device-side address and size of the internal DMA buffer.
const EDU_DMA_BUF: u64 = 0x40000;
const EDU_DMA_BUF_SIZE: usize = 4096;

// Must stay within edu's 4096-byte internal DMA buffer.
const DMA_LEN: usize = 256;
const _: () = assert!(DMA_LEN <= EDU_DMA_BUF_SIZE);
const DMA_SRC_SEED: u8 = 0x5a;
const DMA_DST_SENTINEL: u8 = 0xcc;

// QEMU docs/specs/edu.rst.
register! {
    #[register(offset = 0x00, mode = RO)]
    pub struct IdReg(u32) {
        pub u8, signature, _: 7, 0;
        pub u8, minor, _: 23, 16;
        pub u8, major, _: 31, 24;
    }

    #[register(offset = 0x04, mode = RW)]
    pub struct LivenessReg(u32);

    #[register(offset = 0x24, mode = RO)]
    pub struct IrqStatusReg(u32) {
        pub bool, fact, _: 0;
        pub bool, dma, _: 8;
    }

    #[register(offset = 0x60, mode = WO)]
    pub struct IrqRaiseReg(u32) {
        _, set_fact: 0;
    }

    #[register(offset = 0x64, mode = WO)]
    pub struct IrqAckReg(u32) {
        _, set_fact: 0;
        _, set_dma: 8;
    }

    // EDU 64-bit DMA registers require single 8-byte writes (no +4 upper-dword handlers).
    #[register(offset = 0x80, mode = WO)]
    pub struct DmaSrcReg(u64);

    #[register(offset = 0x88, mode = WO)]
    pub struct DmaDstReg(u64);

    #[register(offset = 0x90, mode = WO)]
    pub struct DmaCountReg(u64);

    #[register(offset = 0x98, mode = RW)]
    pub struct DmaCmdReg(u64) {
        pub bool, run, set_run: 0;
        _, set_direction: 1;
        _, set_irq: 2;
    }
}

register_block! {
    pub struct EduRegs<M> {
        id: IdReg,
        liveness: LivenessReg,
        irq_status: IrqStatusReg,
        irq_raise: IrqRaiseReg,
        irq_ack: IrqAckReg,
        dma_src: DmaSrcReg,
        dma_dst: DmaDstReg,
        dma_count: DmaCountReg,
        dma_cmd: DmaCmdReg,
    }
}

pub async fn run(pci: &Client<fpci::Device>, info: &DeviceInfo) {
    let mut t = Tester::new(info, "edu");

    t.check_reset_unsupported(pci).await;
    t.check_device_info(pci, VID, DID).await;
    t.check_config_bounds(pci).await;
    t.check_bus_mastering(pci).await;

    t.check_bar_invalid_args(pci).await;
    t.check_bar(pci, BAR0_INDEX, BarKind::Mmio32, BAR0_SIZE).await;
    t.check_bar_absent(pci, 1).await;
    t.check_bar_absent(pci, 2).await;
    t.check_bar_absent(pci, 3).await;
    t.check_bar_absent(pci, 4).await;
    t.check_bar_absent(pci, 5).await;

    t.check_capabilities(pci, &[(CapabilityId::Msi, MSI_CAP_OFFSETS)], ABSENT_CAPS).await;
    t.check_extended_capabilities(pci, &[], ABSENT_EXT_CAPS).await;

    t.check_interrupt_modes(
        pci,
        InterruptModes { has_legacy: true, msi_count: MSI_VECTORS, msix_count: 0 },
    )
    .await;
    t.check_msi_enables_bus_mastering(pci, InterruptMode::Msi).await;
    t.check_map_interrupt_errors(pci, InterruptMode::Msi, u32::from(MSI_VECTORS)).await;
    t.check_map_interrupt_out_of_range(pci, InterruptMode::Msi, u32::from(MSI_VECTORS)).await;

    match map_mmio_bar(pci, BAR0_INDEX).await {
        Ok(mmio) => {
            let mut regs = EduRegs::new(mmio);
            check_id_and_liveness(&mut t, &mut regs);
            check_irq_delivery(&mut t, pci, &mut regs, InterruptMode::Legacy, "irq_intx").await;
            check_irq_delivery(&mut t, pci, &mut regs, InterruptMode::Msi, "irq_msi").await;
            check_dma_round_trip(&mut t, pci, &mut regs).await;
        }
        Err(status) => t.fail("edu_mmio", format!("map BAR0 failed: {status:?}")),
    }

    t.finish();
}

fn check_id_and_liveness(t: &mut Tester, regs: &mut EduRegs<MmioRegion<VmoMemory>>) {
    let id = regs.id().read();
    t.check_eq(
        "edu_id",
        (id.major(), id.minor(), id.signature()),
        (EDU_ID_MAJOR, EDU_ID_MINOR, EDU_ID_SIG),
    );
    regs.liveness_mut().write(LivenessReg(LIVENESS_PATTERN));
    t.check_eq("edu_liveness", regs.liveness().read().value(), !LIVENESS_PATTERN);
}

async fn check_irq_delivery(
    t: &mut Tester,
    pci: &Client<fpci::Device>,
    regs: &mut EduRegs<MmioRegion<VmoMemory>>,
    mode: InterruptMode,
    case: &str,
) {
    let mut raise = IrqRaiseReg::default();
    raise.set_fact(true);
    let mut ack = IrqAckReg::default();
    ack.set_fact(true);
    let res: Result<_, Status> = async {
        pci.set_interrupt_mode(mode, 1).await.flat()?;
        let irq = pci.map_interrupt(0).await.flat()?.interrupt;
        let status = async {
            let mut stream = pin!(OnInterrupt::new(irq));
            regs.irq_raise_mut().write(raise);
            wait_irq(stream.as_mut()).await?;
            let raised = regs.irq_status().read();
            regs.irq_ack_mut().write(ack);
            let cleared = regs.irq_status().read();
            (*stream).as_ref().ack()?;
            Ok((raised, cleared))
        }
        .await;
        pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat()?;
        status
    }
    .await;
    t.check_eq(case, res, Ok((IrqStatusReg::from_raw(raise.to_raw()), IrqStatusReg::default())));
}

async fn check_dma_round_trip(
    t: &mut Tester,
    pci: &Client<fpci::Device>,
    regs: &mut EduRegs<MmioRegion<VmoMemory>>,
) {
    let res: Result<_, Status> = async {
        let bti = pci.get_bti(0).await.flat()?.bti;
        let expected = pattern_bytes(DMA_LEN);
        let mut src = ContiguousBuffer::new(&bti, DMA_LEN)?;
        src.write(0, &expected)?;
        let mut dst = ContiguousBuffer::new(&bti, DMA_LEN)?;
        dst.write(0, &[DMA_DST_SENTINEL; DMA_LEN])?;

        let src_paddr = u64::try_from(src.phys()).map_err(|_| Status::OUT_OF_RANGE)?;
        let dst_paddr = u64::try_from(dst.phys()).map_err(|_| Status::OUT_OF_RANGE)?;

        pci.set_bus_mastering(true).await.flat()?;
        pci.set_interrupt_mode(InterruptMode::Msi, 1).await.flat()?;
        let irq = pci.map_interrupt(0).await.flat()?.interrupt;

        let xfer = async {
            let mut stream = pin!(OnInterrupt::new(irq));
            let mut cmd = DmaCmdReg::default();
            cmd.set_run(true);
            cmd.set_irq(true);
            run_dma_xfer(regs, stream.as_mut(), src_paddr, EDU_DMA_BUF, cmd).await?;
            cmd.set_direction(true);
            run_dma_xfer(regs, stream.as_mut(), EDU_DMA_BUF, dst_paddr, cmd).await
        }
        .await;

        pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat()?;
        xfer?;

        let mut actual = [0u8; DMA_LEN];
        dst.read(0, &mut actual)?;
        // SAFETY: EDU_DMA_CMD.RUN is clear after both transfers, so edu is not accessing RAM.
        unsafe { src.unpin().and(dst.unpin()) }?;
        let mismatch = expected
            .iter()
            .zip(&actual)
            .enumerate()
            .find(|(_, (e, a))| e != a)
            .map(|(idx, (&e, &a))| (idx, e, a));
        Ok(mismatch)
    }
    .await;
    t.check_eq("dma_round_trip", res, Ok(None));
}

async fn run_dma_xfer(
    regs: &mut EduRegs<MmioRegion<VmoMemory>>,
    mut stream: Pin<&mut OnInterrupt>,
    src: u64,
    dst: u64,
    cmd: DmaCmdReg,
) -> Result<(), Status> {
    let len = u64::try_from(DMA_LEN).map_err(|_| Status::OUT_OF_RANGE)?;
    regs.dma_src_mut().write(DmaSrcReg(src));
    regs.dma_dst_mut().write(DmaDstReg(dst));
    regs.dma_count_mut().write(DmaCountReg(len));
    // Order DMA source buffer writes before the EDU_DMA_CMD store that starts the transfer.
    regs.mmio.write_barrier();
    regs.dma_cmd_mut().write(cmd);
    wait_irq(stream.as_mut()).await?;

    let status = regs.irq_status().read();
    let mut ack = IrqAckReg::default();
    ack.set_dma(true);
    regs.irq_ack_mut().write(ack);
    (*stream).as_ref().ack()?;
    let cmd_after = regs.dma_cmd().read();
    if !status.dma() || cmd_after.run() {
        return Err(Status::BAD_STATE);
    }
    // Order the EDU_DMA_CMD.RUN clear load before reading the DMA destination buffer.
    regs.mmio.read_barrier();
    Ok(())
}

fn pattern_bytes(len: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(len);
    let mut val = DMA_SRC_SEED;
    for _ in 0..len {
        bytes.push(val);
        val = val.wrapping_add(1);
    }
    bytes
}
