// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <endian.h>
#include <fuchsia/hardware/pciroot/c/banjo.h>
#include <inttypes.h>
#include <lib/ddk/debug.h>
#include <lib/pci/constants.h>
#include <lib/pci/pciroot.h>
#include <lib/pci/pio.h>
#include <zircon/compiler.h>
#include <zircon/syscalls/resource.h>
#include <zircon/types.h>

#include <array>
#include <memory>

#include <acpica/acpi.h>
#include <ddktl/device.h>

#include "lib/ddk/driver.h"
#include "src/devices/board/lib/acpi/device.h"
#include "src/devices/board/lib/acpi/pci-internal.h"
#include "src/devices/lib/iommu/iommu.h"

AcpiPciroot::AcpiPciroot(PciRootHost* root_host, acpi::PciRootInfo info, zx_device_t* parent)
    : AcpiPcirootType(parent), PcirootBase(root_host), info_(std::move(info)) {
  banjo_legacy_irqs_.reserve(info_.legacy_irqs.size());
  for (const auto& [vector, interrupt] : info_.legacy_irqs) {
    banjo_legacy_irqs_.push_back({.interrupt = interrupt.get(), .vector = vector});
  }

  banjo_routing_.reserve(info_.routing.size());
  for (const auto& entry : info_.routing) {
    banjo_routing_.push_back({
        .port_device_id = entry.port_device_id,
        .port_function_id = entry.port_function_id,
        .device_id = entry.device_id,
        .pins = {entry.pins[0], entry.pins[1], entry.pins[2], entry.pins[3]},
    });
  }

  banjo_acpi_bdfs_.reserve(info_.acpi_bdfs.size());
  for (const auto& bdf : info_.acpi_bdfs) {
    banjo_acpi_bdfs_.push_back(
        {.bus_id = bdf.bus_id, .device_id = bdf.device_id, .function_id = bdf.function_id});
  }
}

zx_status_t AcpiPciroot::PcirootGetBti(uint32_t bdf, uint32_t index, zx::bti* bti) {
  // x86 uses PCI BDFs as hardware identifiers, and ARM uses PCI root complexes. There will be at
  // most one BTI per device.
  if (index != 0) {
    return ZX_ERR_OUT_OF_RANGE;
  }

  if (info_.iommu == nullptr) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  auto iommu = info_.iommu->IommuForPciDevice(bdf);
  const zx_status_t status = zx::bti::create(*iommu, 0, bdf, bti);
  if (status == ZX_OK) {
    char name[ZX_MAX_NAME_LEN]{};
    snprintf(name, std::size(name) - 1, "acpi bti %02x:%02x.%1x", (bdf >> 8) & 0xFF,
             (bdf >> 3) & 0x1F, bdf & 0x7);
    const zx_status_t name_status = bti->set_property(ZX_PROP_NAME, name, std::size(name));
    if (name_status != ZX_OK) {
      zxlogf(WARNING, "Couldn't set name for BTI '%s': %s", name,
             zx_status_get_string(name_status));
    }
  }

  return status;
}

zx_status_t AcpiPciroot::PcirootGetPciPlatformInfo(pci_platform_info_t* info) {
  *info = {};
  static_assert(sizeof(info_.name) <= sizeof(info->name));
  memcpy(info->name, info_.name, sizeof(info_.name));
  info->start_bus_num = info_.start_bus_num;
  info->end_bus_num = info_.end_bus_num;
  info->segment_group = info_.segment_group;
  if (info_.ecam) {
    info->cam.vmo = info_.ecam->get();
    info->cam.is_extended = true;
  }
  info->legacy_irqs_list = banjo_legacy_irqs_.data();
  info->legacy_irqs_count = banjo_legacy_irqs_.size();
  info->irq_routing_list = banjo_routing_.data();
  info->irq_routing_count = banjo_routing_.size();
  info->acpi_bdfs_list = banjo_acpi_bdfs_.data();
  info->acpi_bdfs_count = banjo_acpi_bdfs_.size();
  // ACPI platforms do not describe PCI devices via the devicetree.
  info->devicetree_bdfs_count = 0;

  return ZX_OK;
}

namespace {

bool PioOffsetInRange(uint16_t offset, size_t width) {
  return offset + width <= pci::kBaseConfigSize;
}

}  // namespace

// Config access over PIO only reaches the standard 256 byte configuration header.
zx_status_t AcpiPciroot::PcirootReadConfig8(const pci_bdf_t* address, uint16_t offset,
                                            uint8_t* value) {
  if (!PioOffsetInRange(offset, sizeof(uint8_t))) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  return pci_pio_read8(*address, static_cast<uint8_t>(offset), value);
}

zx_status_t AcpiPciroot::PcirootReadConfig16(const pci_bdf_t* address, uint16_t offset,
                                             uint16_t* value) {
  if (!PioOffsetInRange(offset, sizeof(uint16_t))) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  return pci_pio_read16(*address, static_cast<uint8_t>(offset), value);
}

zx_status_t AcpiPciroot::PcirootReadConfig32(const pci_bdf_t* address, uint16_t offset,
                                             uint32_t* value) {
  if (!PioOffsetInRange(offset, sizeof(uint32_t))) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  return pci_pio_read32(*address, static_cast<uint8_t>(offset), value);
}

zx_status_t AcpiPciroot::PcirootWriteConfig8(const pci_bdf_t* address, uint16_t offset,
                                             uint8_t value) {
  if (!PioOffsetInRange(offset, sizeof(uint8_t))) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  return pci_pio_write8(*address, static_cast<uint8_t>(offset), value);
}

zx_status_t AcpiPciroot::PcirootWriteConfig16(const pci_bdf_t* address, uint16_t offset,
                                              uint16_t value) {
  if (!PioOffsetInRange(offset, sizeof(uint16_t))) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  return pci_pio_write16(*address, static_cast<uint8_t>(offset), value);
}

zx_status_t AcpiPciroot::PcirootWriteConfig32(const pci_bdf_t* address, uint16_t offset,
                                              uint32_t value) {
  if (!PioOffsetInRange(offset, sizeof(uint32_t))) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  return pci_pio_write32(*address, static_cast<uint8_t>(offset), value);
}

zx_status_t AcpiPciroot::Create(PciRootHost* root_host, acpi::PciRootInfo info, zx_device_t* parent,
                                const char* name) {
  auto pciroot = new AcpiPciroot(root_host, std::move(info), parent);
  return pciroot->DdkAdd(ddk::DeviceAddArgs(name)
                             .set_proto_id(ZX_PROTOCOL_PCIROOT)
                             .set_inspect_vmo(pciroot->inspect().DuplicateVmo()));
}
