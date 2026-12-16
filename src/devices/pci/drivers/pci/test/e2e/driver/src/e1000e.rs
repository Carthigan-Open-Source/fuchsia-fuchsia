// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Reference: QEMU hw/net/e1000e.c, hw/net/e1000e_core.c, hw/net/e1000x_regs.h,
// and Intel 82574 GbE Controller Family Datasheet Section 10.2.4 (-device e1000e,addr=13.0).

use crate::checks::{BarKind, FlatResult, Tester, map_mmio_bar, wait_irq};
use fidl_next::Client;
use fidl_next_fuchsia_hardware_pci::{
    self as fpci, CapabilityId, DeviceInfo, ExtendedCapabilityId, InterruptMode, InterruptModes,
};
use fuchsia_async::OnInterrupt;
use mmio::{register, register_block};
use zx::Status;

// Intel 82574L: QEMU hw/net/e1000e.c (PCI_VENDOR_ID_INTEL),
// hw/net/e1000x_regs.h (E1000_DEV_ID_82574L).
pub const VID: u16 = 0x8086;
pub const DID: u16 = 0x10d3;

// BAR sizes and vector counts come from QEMU hw/net/e1000e.c (Intel 82574L).
const BAR0_INDEX: u32 = 0;
const BAR0_SIZE: u64 = 128 * 1024;
const BAR1_SIZE: u64 = 128 * 1024;
const BAR2_SIZE: u64 = 32;

const MSI_VECTORS: u8 = 1;
const MSIX_VECTORS: u16 = 5;

// Capability and extended capability offsets reflect QEMU placement (hw/net/e1000e.c).
const PM_CAP_OFFSETS: &[u8] = &[0xc8];
const MSI_CAP_OFFSETS: &[u8] = &[0xd0];
const PCIE_CAP_OFFSETS: &[u8] = &[0xe0];
const MSIX_CAP_OFFSETS: &[u8] = &[0xa0];
const ABSENT_CAPS: &[CapabilityId] = &[CapabilityId::Agp, CapabilityId::Vendor];

const AER_EXT_CAP_OFFSETS: &[u16] = &[0x100];
const DSN_EXT_CAP_OFFSETS: &[u16] = &[0x140];
const ABSENT_EXT_CAPS: &[ExtendedCapabilityId] =
    &[ExtendedCapabilityId::Vendor, ExtendedCapabilityId::ResizableBar];

register! {
    // Intel 82574 Datasheet 10.2.4.1.
    #[register(offset = 0x000c0, mode = RO)]
    pub struct Icr(u32) {
        pub bool, rxq0, _: 20;
        pub bool, rxq1, _: 21;
        pub bool, txq0, _: 22;
        pub bool, txq1, _: 23;
        pub bool, other, _: 24;
    }

    // Intel 82574 Datasheet 10.2.4.4.
    #[register(offset = 0x000c8, mode = WO)]
    pub struct Ics(u32) {
        _, set_rxq0: 20;
        _, set_rxq1: 21;
        _, set_txq0: 22;
        _, set_txq1: 23;
        _, set_other: 24;
    }

    // Intel 82574 Datasheet 10.2.4.5.
    #[register(offset = 0x000d0, mode = WO)]
    pub struct Ims(u32) {
        _, set_rxq0: 20;
        _, set_rxq1: 21;
        _, set_txq0: 22;
        _, set_txq1: 23;
        _, set_other: 24;
    }

    // Intel 82574 Datasheet 10.2.4.6.
    #[register(offset = 0x000d8, mode = WO)]
    pub struct Imc(u32);

    // Intel 82574 Datasheet 10.2.4.7.
    #[register(offset = 0x000dc, mode = WO)]
    pub struct Eiac(u32);

    // Intel 82574 Datasheet 10.2.4.8.
    #[register(offset = 0x000e0, mode = WO)]
    pub struct Iam(u32);

    // Intel 82574 Datasheet 10.2.4.9.
    #[register(offset = 0x000e4, mode = WO)]
    pub struct Ivar(u32) {
        u8, _, set_rxq0_vec: 2, 0;
        _, set_rxq0_valid: 3;
        u8, _, set_rxq1_vec: 6, 4;
        _, set_rxq1_valid: 7;
        u8, _, set_txq0_vec: 10, 8;
        _, set_txq0_valid: 11;
        u8, _, set_txq1_vec: 14, 12;
        _, set_txq1_valid: 15;
        u8, _, set_other_vec: 18, 16;
        _, set_other_valid: 19;
    }
}

impl Imc {
    // Writing 1s masks every interrupt cause; writing 0s has no effect (Datasheet 10.2.4.6).
    const MASK_ALL: Self = Self(u32::MAX);
}

register_block! {
    pub struct E1000eRegs<M> {
        icr: Icr,
        ics: Ics,
        ims: Ims,
        imc: Imc,
        eiac: Eiac,
        iam: Iam,
        ivar: Ivar,
    }
}

pub async fn run(pci: &Client<fpci::Device>, info: &DeviceInfo) {
    let mut t = Tester::new(info, "e1000e");

    t.check_reset_unsupported(pci).await;
    t.check_device_info(pci, VID, DID).await;
    t.check_config_bounds(pci).await;
    t.check_bus_mastering(pci).await;

    t.check_bar_invalid_args(pci).await;
    t.check_bar(pci, BAR0_INDEX, BarKind::Mmio32, BAR0_SIZE).await;
    t.check_bar(pci, 1, BarKind::Mmio32, BAR1_SIZE).await;
    t.check_bar(pci, 2, BarKind::Io, BAR2_SIZE).await;
    // BAR 3 holds the MSI-X table at offset 0, so bus-pci denies GetBar.
    t.check_bar_denied(pci, 3, BarKind::Mmio32).await;
    t.check_bar_absent(pci, 4).await;
    t.check_bar_absent(pci, 5).await;

    t.check_capabilities(
        pci,
        &[
            (CapabilityId::PciPwrMgmt, PM_CAP_OFFSETS),
            (CapabilityId::Msi, MSI_CAP_OFFSETS),
            (CapabilityId::PciExpress, PCIE_CAP_OFFSETS),
            (CapabilityId::Msix, MSIX_CAP_OFFSETS),
        ],
        ABSENT_CAPS,
    )
    .await;
    t.check_extended_capabilities(
        pci,
        &[
            (ExtendedCapabilityId::AdvancedErrorReporting, AER_EXT_CAP_OFFSETS),
            (ExtendedCapabilityId::DeviceSerialNumber, DSN_EXT_CAP_OFFSETS),
        ],
        ABSENT_EXT_CAPS,
    )
    .await;

    t.check_interrupt_modes(
        pci,
        InterruptModes { has_legacy: true, msi_count: MSI_VECTORS, msix_count: MSIX_VECTORS },
    )
    .await;
    t.check_msi_enables_bus_mastering(pci, InterruptMode::Msi).await;
    t.check_msi_enables_bus_mastering(pci, InterruptMode::MsiX).await;
    // bus-pci accepts MSI-X indices up to its power-of-two vector allocation, so indices 5-7 map
    // on this 5-entry table.
    t.check_map_interrupt_errors(pci, InterruptMode::MsiX, u32::from(MSIX_VECTORS)).await;
    t.check_msix_hold(pci, u32::from(MSIX_VECTORS)).await;

    check_msix_vectors(&mut t, pci).await;

    t.finish();
}

async fn check_msix_vectors(t: &mut Tester, pci: &Client<fpci::Device>) {
    let setup: Result<_, Status> = async {
        let mut regs = E1000eRegs::new(map_mmio_bar(pci, BAR0_INDEX).await?);
        pci.set_interrupt_mode(InterruptMode::MsiX, u32::from(MSIX_VECTORS)).await.flat()?;
        let mut streams = Vec::with_capacity(usize::from(MSIX_VECTORS));
        for vec in 0..u32::from(MSIX_VECTORS) {
            streams
                .push(Box::pin(OnInterrupt::new(pci.map_interrupt(vec).await.flat()?.interrupt)));
        }
        // Leave EIAC = 0 so QEMU does not auto-clear IMS between vector triggers.
        regs.imc_mut().write(Imc::MASK_ALL);
        regs.eiac_mut().write(Eiac(0));
        regs.iam_mut().write(Iam(0));
        let _ = regs.icr().read();
        let mut ivar = Ivar::default();
        ivar.set_rxq0_vec(0);
        ivar.set_rxq0_valid(true);
        ivar.set_rxq1_vec(1);
        ivar.set_rxq1_valid(true);
        ivar.set_txq0_vec(2);
        ivar.set_txq0_valid(true);
        ivar.set_txq1_vec(3);
        ivar.set_txq1_valid(true);
        ivar.set_other_vec(4);
        ivar.set_other_valid(true);
        regs.ivar_mut().write(ivar);
        let mut ims = Ims::default();
        ims.set_rxq0(true);
        ims.set_rxq1(true);
        ims.set_txq0(true);
        ims.set_txq1(true);
        ims.set_other(true);
        regs.ims_mut().write(ims);
        Ok((regs, streams))
    }
    .await;

    let (mut regs, mut streams) = match setup {
        Ok(pair) => pair,
        Err(status) => {
            let _: Result<(), Status> =
                pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat();
            t.fail("msix_setup", format!("status={status:?}"));
            return;
        }
    };

    for vec in 0..usize::from(MSIX_VECTORS) {
        let res: Result<[bool; 5], Status> = async {
            regs.ics_mut().write(cause_for_vector(vec));
            wait_irq(streams[vec].as_mut()).await?;
            let icr = regs.icr().read();
            (*streams[vec]).as_ref().ack()?;
            Ok(icr_causes(&icr))
        }
        .await;
        if res.is_err() {
            // Clear any latched cause bit on error so later vectors stay independent.
            let _ = regs.icr().read();
        }
        let mut expected = [false; 5];
        expected[vec] = true;
        t.check_eq(&format!("msix_vec{vec}"), res, Ok(expected));
    }

    let cleanup = async {
        regs.imc_mut().write(Imc::MASK_ALL);
        let _ = regs.icr().read();
        drop(streams);
        pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat()
    }
    .await;
    t.check_eq("msix_cleanup", cleanup, Ok(()));
}

fn cause_for_vector(vec: usize) -> Ics {
    let mut ics = Ics::default();
    match vec {
        0 => ics.set_rxq0(true),
        1 => ics.set_rxq1(true),
        2 => ics.set_txq0(true),
        3 => ics.set_txq1(true),
        4 => ics.set_other(true),
        other => unreachable!("unexpected MSI-X vector {other}"),
    }
    ics
}

fn icr_causes(icr: &Icr) -> [bool; 5] {
    [icr.rxq0(), icr.rxq1(), icr.txq0(), icr.txq1(), icr.other()]
}
