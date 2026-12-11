// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Reference: QEMU hw/misc/pci-testdev.c (-device pci-testdev,addr=10.0,membar=1M,membar-backed=on).

use crate::checks::{BarKind, Tester, map_mmio_bar};
use fidl_next::Client;
use fidl_next_fuchsia_hardware_pci::{
    self as fpci, CapabilityId, DeviceInfo, ExtendedCapabilityId, InterruptModes,
};
use mmio::Mmio;
use zx::Status;

// QEMU include/hw/pci/pci_ids.h: PCI_VENDOR_ID_REDHAT, PCI_DEVICE_ID_REDHAT_TEST.
pub const VID: u16 = 0x1b36;
pub const DID: u16 = 0x0005;

// BAR0/BAR1 sizes come from QEMU hw/misc/pci-testdev.c; BAR2 comes from membar=1M above.
const BAR0_SIZE: u64 = 4096;
const BAR1_SIZE: u64 = 256;
const BAR2_INDEX: u32 = 2;
const BAR2_SIZE: u64 = 1024 * 1024;

const PAGE_STRIDE: usize = 4096;
const TEST_PATTERN_SEED: u64 = 0x0123_4567_0000_a500;

const ABSENT_CAPS: &[CapabilityId] = &[
    CapabilityId::PciPwrMgmt,
    CapabilityId::Agp,
    CapabilityId::Msi,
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

pub async fn run(pci: &Client<fpci::Device>, info: &DeviceInfo) {
    let mut t = Tester::new(info, "pci-testdev");

    t.check_reset_unsupported(pci).await;
    t.check_device_info(pci, VID, DID).await;
    t.check_config_bounds(pci).await;
    t.check_bus_mastering(pci).await;

    t.check_bar_invalid_args(pci).await;
    t.check_bar(pci, 0, BarKind::Mmio32, BAR0_SIZE).await;
    t.check_bar(pci, 1, BarKind::Io, BAR1_SIZE).await;
    t.check_bar(pci, BAR2_INDEX, BarKind::Mmio64Prefetch, BAR2_SIZE).await;
    t.check_bar_absent(pci, 3).await;
    t.check_bar_absent(pci, 4).await;
    t.check_bar_absent(pci, 5).await;

    t.check_capabilities(pci, &[], ABSENT_CAPS).await;
    t.check_extended_capabilities(pci, &[], ABSENT_EXT_CAPS).await;
    t.check_interrupt_modes(pci, InterruptModes { has_legacy: false, msi_count: 0, msix_count: 0 })
        .await;
    t.check_eq("bar2_pattern", run_bar2_pattern(pci).await, Ok(None));

    t.finish();
}

fn pattern(page: usize) -> Result<u64, Status> {
    let page = u64::try_from(page).map_err(|_| Status::OUT_OF_RANGE)?;
    Ok(TEST_PATTERN_SEED ^ page)
}

async fn run_bar2_pattern(pci: &Client<fpci::Device>) -> Result<Option<(usize, u64, u64)>, Status> {
    let mut mmio = map_mmio_bar(pci, BAR2_INDEX).await?;
    let pages = mmio.len() / PAGE_STRIDE;
    for page in 0..pages {
        mmio.store64(page * PAGE_STRIDE, pattern(page)?);
    }
    for page in 0..pages {
        let expected = pattern(page)?;
        let actual = mmio.load64(page * PAGE_STRIDE);
        if actual != expected {
            return Ok(Some((page, expected, actual)));
        }
    }
    Ok(None)
}
