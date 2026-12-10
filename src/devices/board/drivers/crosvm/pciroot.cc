// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async/cpp/task.h>
#include <lib/driver/devicetree/visitors/drivers/pci/pci.h>
#include <lib/fdf/cpp/arena.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/result.h>
#include <lib/zx/vmo.h>
#include <stdint.h>
#include <zircon/rights.h>
#include <zircon/status.h>
#include <zircon/syscalls/iommu.h>

#include <algorithm>
#include <utility>
#include <vector>

#include "crosvm.h"

namespace board_crosvm {

namespace {

zx::result<uint32_t> InterruptOptionsFromFlags(pci_dt::Gicv3InterruptFlags flags, uint32_t vector) {
  switch (flags) {
    case pci_dt::Gicv3InterruptFlags::LevelTriggered:
      return zx::ok(ZX_INTERRUPT_MODE_LEVEL_HIGH);
    case pci_dt::Gicv3InterruptFlags::EdgeTriggered:
      return zx::ok(ZX_INTERRUPT_MODE_EDGE_HIGH);
    default:
      fdf::error("Unsupported GICv3 interrupt flags {:#x} for vector {:#x}",
                 static_cast<uint32_t>(flags), vector);
      return zx::error(ZX_ERR_INVALID_ARGS);
  }
}

}  // namespace

zx::result<> Pciroot::CreateInterruptsAndRouting(
    std::span<const pci_dt::Gicv3InterruptMapElement> interrupts) {
  // Validate all interrupt flags and ensure shared SPI vectors agree on trigger mode before
  // creating any kernel interrupt objects.
  std::vector<std::pair<uint32_t, uint32_t>> unique_vectors;
  for (const auto& entry : interrupts) {
    uint32_t vector = entry.parent.int_number;
    zx::result<uint32_t> options = InterruptOptionsFromFlags(entry.parent.flags, vector);
    if (options.is_error()) {
      return options.take_error();
    }
    fdf::debug("{}.{}.{}: pin {} int {:#x} {} {}", entry.child_unit_address.bus(),
               entry.child_unit_address.device(), entry.child_unit_address.function(), entry.pin,
               vector, pci_dt::Gicv3InterruptTypeLabel(entry.parent.type),
               pci_dt::Gicv3InterruptFlagsLabel(entry.parent.flags));
    auto existing = std::ranges::find_if(
        unique_vectors, [vector](const auto& item) { return item.first == vector; });
    if (existing == unique_vectors.end()) {
      unique_vectors.emplace_back(vector, options.value());
    } else if (existing->second != options.value()) {
      fdf::error("Conflicting GICv3 trigger modes ({:#x} vs {:#x}) for shared vector {:#x}",
                 existing->second, options.value(), vector);
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
  }

  // Create owned interrupt handles before committing so any mid-loop creation failure cleans up
  // earlier handles via RAII.
  std::vector<std::pair<uint32_t, zx::interrupt>> created_interrupts;
  created_interrupts.reserve(unique_vectors.size());
  for (const auto& [vector, options] : unique_vectors) {
    if (!std::ranges::any_of(interrupts_,
                             [vector](const auto& irq) { return irq.vector == vector; })) {
      zx::interrupt interrupt;
      zx_status_t status = zx::interrupt::create(/*resource=*/irq_resource_,
                                                 /*vector=*/vector,
                                                 /*options=*/options,
                                                 /*result=*/&interrupt);
      if (status != ZX_OK) {
        fdf::error("Couldn't create interrupt object for vector {:#x} (handle: {:#x}): {}", vector,
                   irq_resource_.get(), zx_status_get_string(status));
        return zx::error(status);
      }
      created_interrupts.emplace_back(vector, std::move(interrupt));
    }
  }

  for (auto& [vector, interrupt] : created_interrupts) {
    interrupts_.push_back(pci_legacy_irq_t{.interrupt = interrupt.release(), .vector = vector});
  }

  for (const auto& entry : interrupts) {
    pci_irq_routing_entry_t routing_entry{
        .port_device_id = PCI_IRQ_ROUTING_NO_PARENT,
        .port_function_id = PCI_IRQ_ROUTING_NO_PARENT,
        .device_id = static_cast<uint8_t>(entry.child_unit_address.device()),
    };
    // Pins in devicetree are indexed from 1.
    routing_entry.pins[entry.pin - 1] = static_cast<uint8_t>(entry.parent.int_number);
    irq_routing_entries_.push_back(routing_entry);
  }

  return zx::ok();
}

zx_status_t Pciroot::PcirootGetBti(uint32_t bdf, uint32_t index, zx::bti* bti) {
  // We are creating a fake iommu because we currently don't support a real one. This will
  // eventually need to change.
  zx_iommu_desc_stub_t desc;
  zx::iommu iommu;
  zx_status_t status =
      zx::iommu::create(iommu_resource_, ZX_IOMMU_TYPE_STUB, &desc, sizeof(desc), &iommu);
  if (status != ZX_OK) {
    return status;
  }
  return zx::bti::create(iommu, 0, bdf, bti);
}

zx_status_t Pciroot::PcirootGetPciPlatformInfo(pci_platform_info_t* info) {
  info->start_bus_num = 0;
  info->end_bus_num = 0;
  info->segment_group = 0;
  info->legacy_irqs_list = interrupts_.data();
  info->legacy_irqs_count = interrupts_.size();
  info->irq_routing_list = irq_routing_entries_.data();
  info->irq_routing_count = irq_routing_entries_.size();
  info->acpi_bdfs_count = 0;
  // Devices the pci-child-visitor wired up: the bus driver publishes only the
  // fragment for these and the devicetree owns their composite.
  info->devicetree_bdfs_list = devicetree_bdfs_.data();
  info->devicetree_bdfs_count = devicetree_bdfs_.size();
  node_name_.copy(info->name, node_name_.size(), 0);

  zx::vmo cam{};
  if (zx_status_t status = cam_.duplicate(ZX_RIGHT_SAME_RIGHTS, &cam); status != ZX_OK) {
    fdf::warn("couldn't duplicate ecam handle: {}", zx_status_get_string(status));
  }
  info->cam = {.vmo = cam.release(), .is_extended = is_extended_};
  return ZX_OK;
}

}  // namespace board_crosvm
