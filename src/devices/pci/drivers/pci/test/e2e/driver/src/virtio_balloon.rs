// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Reference: QEMU hw/virtio/virtio-balloon-pci.c, hw/virtio/virtio-pci.c
// (-device virtio-balloon-pci,addr=11.0,disable-legacy=on,vectors=4).

use crate::checks::{BarKind, Tester};
use fidl_next::Client;
use fidl_next_fuchsia_hardware_pci::{
    self as fpci, CapabilityId, DeviceInfo, ExtendedCapabilityId, InterruptMode, InterruptModes,
};

// Virtual I/O Device (VIRTIO) Version 1.4 4.1.2: vendor 0x1af4, modern device ID is
// 0x1040 + device ID; 5 (traditional memory balloon).
const VIRTIO_PCI_MODERN_DID_BASE: u16 = 0x1040;
const VIRTIO_ID_BALLOON: u16 = 5;
pub const VID: u16 = 0x1af4;
pub const DID: u16 = VIRTIO_PCI_MODERN_DID_BASE + VIRTIO_ID_BALLOON;

// BAR4 size comes from QEMU hw/virtio/virtio-pci.c.
const BAR4_SIZE: u64 = 16 * 1024;
// Virtual I/O Device (VIRTIO) Version 1.4 4.1.5.1.2 makes MSI-X optional; 4 comes from vectors=4.
const MSIX_VECTORS: u16 = 4;

// Virtual I/O Device (VIRTIO) Version 1.4 4.1.4 does not fix capability order or offsets;
// offsets come from QEMU virtio_pci_device_plugged() in hw/virtio/virtio-pci.c.
const MSIX_CAP_OFFSETS: &[u8] = &[0x98];
// Prepend order in QEMU virtio_pci_device_plugged puts PCI/NOTIFY/DEVICE/ISR/COMMON caps in reverse walk order.
const VENDOR_CAP_OFFSETS: &[u8] = &[0x84, 0x70, 0x60, 0x50, 0x40];

const ABSENT_CAPS: &[CapabilityId] =
    &[CapabilityId::PciPwrMgmt, CapabilityId::Agp, CapabilityId::Msi, CapabilityId::PciExpress];

const ABSENT_EXT_CAPS: &[ExtendedCapabilityId] = &[
    ExtendedCapabilityId::AdvancedErrorReporting,
    ExtendedCapabilityId::DeviceSerialNumber,
    ExtendedCapabilityId::Vendor,
    ExtendedCapabilityId::ResizableBar,
];

pub async fn run(pci: &Client<fpci::Device>, info: &DeviceInfo) {
    let mut t = Tester::new(info, "virtio-balloon");

    t.check_reset_unsupported(pci).await;
    t.check_device_info(pci, VID, DID).await;
    t.check_config_bounds(pci).await;
    t.check_bus_mastering(pci).await;

    t.check_bar_invalid_args(pci).await;
    t.check_bar_absent(pci, 0).await;
    // BAR 1 holds the MSI-X table at offset 0, so bus-pci denies GetBar.
    t.check_bar_denied(pci, 1, BarKind::Mmio32).await;
    t.check_bar_absent(pci, 2).await;
    t.check_bar_absent(pci, 3).await;
    t.check_bar(pci, 4, BarKind::Mmio64Prefetch, BAR4_SIZE).await;
    t.check_bar_absent(pci, 5).await;

    t.check_capabilities(
        pci,
        &[(CapabilityId::Msix, MSIX_CAP_OFFSETS), (CapabilityId::Vendor, VENDOR_CAP_OFFSETS)],
        ABSENT_CAPS,
    )
    .await;
    t.check_extended_capabilities(pci, &[], ABSENT_EXT_CAPS).await;

    t.check_interrupt_modes(
        pci,
        InterruptModes { has_legacy: true, msi_count: 0, msix_count: MSIX_VECTORS },
    )
    .await;
    t.check_msi_enables_bus_mastering(pci, InterruptMode::MsiX).await;
    t.check_map_interrupt_errors(pci, InterruptMode::MsiX, u32::from(MSIX_VECTORS)).await;
    t.check_map_interrupt_out_of_range(pci, InterruptMode::MsiX, u32::from(MSIX_VECTORS)).await;
    t.check_msix_hold(pci, u32::from(MSIX_VECTORS)).await;

    t.finish();
}
