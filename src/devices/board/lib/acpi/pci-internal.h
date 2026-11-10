// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BOARD_LIB_ACPI_PCI_INTERNAL_H_
#define SRC_DEVICES_BOARD_LIB_ACPI_PCI_INTERNAL_H_

#include <fidl/fuchsia.hardware.pci.root/cpp/wire.h>
#include <fidl/fuchsia.hardware.pci/cpp/wire.h>
#include <fuchsia/hardware/pciroot/cpp/banjo.h>
#include <lib/ddk/device.h>
#include <lib/ddk/driver.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/resource.h>
#include <lib/zx/vmo.h>
#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>

#include <memory>
#include <optional>
#include <unordered_map>
#include <vector>

#include <acpica/acpi.h>
#include <acpica/actypes.h>
#include <ddktl/device.h>

#include "src/devices/board/lib/acpi/acpi.h"
#include "src/devices/board/lib/acpi/pci-root-windows.h"
#include "src/devices/board/lib/acpi/pci.h"

// A structure derived from ACPI _PRTs that represents a zx::interrupt to create and
// provide to the PCI bus driver.
struct acpi_legacy_irq {
  uint32_t vector;   // Hardware vector
  uint32_t options;  // Configuration for zx_interrupt_create
};

namespace iommu {
class IommuManagerInterface;
}  // namespace iommu

namespace acpi {

// Everything a PCI root learns about itself from ACPI. The handles it holds are owned here and
// stay valid for the life of the root.
struct PciRootInfo {
  char name[ACPI_NAMESEG_SIZE + 1] = {};
  iommu::IommuManagerInterface* iommu = nullptr;
  uint8_t start_bus_num = 0;
  uint8_t end_bus_num = 0;
  uint16_t segment_group = 0;
  // Present only when the MCFG table has an entry for this root's segment group.
  std::optional<zx::vmo> ecam;
  // The interrupts for each legacy vector found in the _PRTs, and the resources they were
  // created from.
  std::unordered_map<uint32_t, zx::interrupt> legacy_irqs;
  std::vector<zx::resource> irq_resources;
  std::vector<fuchsia_hardware_pci_root::wire::IrqRoutingEntry> routing;
  std::vector<fuchsia_hardware_pci::wire::Bdf> acpi_bdfs;
  // The address space this root produces, and the allocations made from it.
  std::unique_ptr<acpi::PciRootWindows> windows;
  zx::unowned_resource msi_resource;
};

}  // namespace acpi

class AcpiPciroot;
using AcpiPcirootType = ddk::Device<AcpiPciroot, ddk::GetProtocolable>;
class AcpiPciroot : ddk::PcirootProtocol<AcpiPciroot>, public AcpiPcirootType {
 public:
  static zx_status_t Create(acpi::PciRootInfo info, zx_device_t* parent, const char* name);
  zx_status_t PcirootGetBti(uint32_t bdf, uint32_t index, zx::bti* bti);
  zx_status_t PcirootGetPciPlatformInfo(pci_platform_info_t* info);
  bool PcirootDriverShouldProxyConfig();
  zx_status_t PcirootReadConfig8(const pci_bdf_t* address, uint16_t offset, uint8_t* value);
  zx_status_t PcirootReadConfig16(const pci_bdf_t* address, uint16_t offset, uint16_t* value);
  zx_status_t PcirootReadConfig32(const pci_bdf_t* address, uint16_t offset, uint32_t* value);
  zx_status_t PcirootWriteConfig8(const pci_bdf_t* address, uint16_t offset, uint8_t value);
  zx_status_t PcirootWriteConfig16(const pci_bdf_t* address, uint16_t offset, uint16_t value);
  zx_status_t PcirootWriteConfig32(const pci_bdf_t* address, uint16_t offset, uint32_t value);
  zx_status_t PcirootAllocateMsi(uint32_t msi_count, bool can_target_64bit, zx::msi* allocation,
                                 msi_allocation_info_t* out_info);
  zx_status_t PcirootGetMsiHandle(zx::msi allocation, uint32_t options, uint16_t msi_id,
                                  zx::vmo cfg_vmo, uint64_t cfg_offset,
                                  zx::interrupt* out_interrupt);
  zx_status_t PcirootGetAddressSpace(zx_paddr_t in_base, size_t size, pci_address_space_t type,
                                     bool low, uint64_t* out_base, zx::resource* out_resource,
                                     zx::eventpair* out_token);

  void DdkRelease() { delete this; }
  zx_status_t DdkGetProtocol(uint32_t proto_id, void* out) {
    if (proto_id != ZX_PROTOCOL_PCIROOT) {
      return ZX_ERR_NOT_SUPPORTED;
    }

    auto* proto = static_cast<ddk::AnyProtocol*>(out);
    proto->ops = &pciroot_protocol_ops_;
    proto->ctx = this;
    return ZX_OK;
  }

 private:
  AcpiPciroot(acpi::PciRootInfo info, zx_device_t* parent);
  virtual ~AcpiPciroot() = default;

  acpi::PciRootInfo info_;
  // Banjo copies of |info_| for PcirootGetPciPlatformInfo, which hands out pointers into them.
  // Interrupt and VMO handles in them are borrowed from |info_|.
  std::vector<pci_legacy_irq_t> banjo_legacy_irqs_;
  std::vector<pci_irq_routing_entry_t> banjo_routing_;
  std::vector<pci_bdf_t> banjo_acpi_bdfs_;
};

namespace acpi {

// Reads the root's _PRTs into |info|'s routing table, and the configuration of each legacy
// interrupt vector they reference into |irqs|.
ACPI_STATUS GetPciRootIrqRouting(acpi::Acpi* acpi, ACPI_HANDLE root_obj, acpi::PciRootInfo* info,
                                 std::unordered_map<uint32_t, acpi_legacy_irq>* irqs);

}  // namespace acpi

#endif  // SRC_DEVICES_BOARD_LIB_ACPI_PCI_INTERNAL_H_
