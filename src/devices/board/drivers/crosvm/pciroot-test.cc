// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/driver/fake-resource/cpp/fake-resource.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/pci/root_host.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/resource.h>
#include <lib/zx/vmo.h>
#include <zircon/compiler.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/object.h>
#include <zircon/syscalls/resource.h>

#include <array>
#include <mutex>
#include <vector>

#include <gtest/gtest.h>

#include "crosvm.h"
#include "src/lib/testing/predicates/status.h"

namespace {

struct RecordedInterruptCreate {
  zx_handle_t resource = ZX_HANDLE_INVALID;
  uint32_t vector = 0;
  uint32_t options = 0;
};

struct RecorderState {
  std::mutex mutex;
  std::vector<RecordedInterruptCreate> records;
};

RecorderState& InterruptRecorder() {
  static auto* const state = new RecorderState();
  return *state;
}

void ClearRecordedInterrupts() {
  auto& recorder = InterruptRecorder();
  std::scoped_lock lock(recorder.mutex);
  recorder.records.clear();
}

std::vector<RecordedInterruptCreate> SnapshotRecordedInterrupts() {
  auto& recorder = InterruptRecorder();
  std::scoped_lock lock(recorder.mutex);
  return recorder.records;
}

}  // namespace

__BEGIN_CDECLS

// Interpose zx_interrupt_create so Pciroot::CreateInterruptsAndRouting() exercises its production
// resource, vector, and trigger-mode option arguments while backing returned handles with kernel
// virtual interrupts.
__EXPORT
zx_status_t zx_interrupt_create(zx_handle_t src_obj, uint32_t src_num, uint32_t options,
                                zx_handle_t* out_handle) {
  zx_info_resource_t info{};
  zx_status_t status =
      zx_object_get_info(src_obj, ZX_INFO_RESOURCE, &info, sizeof(info), nullptr, nullptr);
  if (status != ZX_OK) {
    return status;
  }
  if (info.kind != ZX_RSRC_KIND_IRQ) {
    return ZX_ERR_WRONG_TYPE;
  }
  {
    auto& recorder = InterruptRecorder();
    std::scoped_lock lock(recorder.mutex);
    recorder.records.push_back({
        .resource = src_obj,
        .vector = src_num,
        .options = options,
    });
  }
  return _zx_interrupt_create(ZX_HANDLE_INVALID, src_num, ZX_INTERRUPT_VIRTUAL, out_handle);
}

__END_CDECLS

namespace board_crosvm {
namespace {

TEST(CrosvmPcirootTest, CreateInterruptsAndRoutingPassesExplicitTriggerMode) {
  fdf_testing::ScopedGlobalLogger logger;
  ClearRecordedInterrupts();

  zx::resource fake_msi_resource;
  zx::resource fake_mmio_resource;
  zx::resource fake_irq_resource;
  zx::resource fake_iommu_resource;
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_SYSTEM, fake_msi_resource.reset_and_get_address()));
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_MMIO, fake_mmio_resource.reset_and_get_address()));
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_IRQ, fake_irq_resource.reset_and_get_address()));
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_SYSTEM, fake_iommu_resource.reset_and_get_address()));
  const zx_handle_t expected_irq_resource = fake_irq_resource.get();

  PciRootHost root_host(fake_msi_resource.borrow(), fake_mmio_resource.borrow(),
                        zx::unowned_resource(), PCI_ADDRESS_SPACE_MEMORY);

  zx::vmo ecam;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &ecam));

  Pciroot pciroot("PCI0", &root_host, std::move(ecam), std::move(fake_irq_resource),
                  std::move(fake_iommu_resource), /*is_extended=*/true, {});

  const auto interrupt_map = std::to_array<pci_dt::Gicv3InterruptMapElement>({
      {
          .child_unit_address = pci_dt::BusAddress(1u << 11u),
          .pin = 1,
          .parent = pci_dt::Gicv3ParentInterruptSpecifier(
              pci_dt::Gicv3InterruptType::SPI, 4, pci_dt::Gicv3InterruptFlags::LevelTriggered),
      },
      // Second device sharing the same level-triggered SPI should reuse the interrupt object.
      {
          .child_unit_address = pci_dt::BusAddress(2u << 11u),
          .pin = 2,
          .parent = pci_dt::Gicv3ParentInterruptSpecifier(
              pci_dt::Gicv3InterruptType::SPI, 4, pci_dt::Gicv3InterruptFlags::LevelTriggered),
      },
      {
          .child_unit_address = pci_dt::BusAddress(3u << 11u),
          .pin = 1,
          .parent = pci_dt::Gicv3ParentInterruptSpecifier(
              pci_dt::Gicv3InterruptType::SPI, 5, pci_dt::Gicv3InterruptFlags::EdgeTriggered),
      },
  });

  ASSERT_OK(pciroot.CreateInterruptsAndRouting(interrupt_map).status_value());

  const auto created = SnapshotRecordedInterrupts();
  ASSERT_EQ(created.size(), 2u);
  EXPECT_EQ(created[0].resource, expected_irq_resource);
  EXPECT_EQ(created[0].vector, 36u);
  EXPECT_EQ(created[0].options, ZX_INTERRUPT_MODE_LEVEL_HIGH);
  EXPECT_EQ(created[1].resource, expected_irq_resource);
  EXPECT_EQ(created[1].vector, 37u);
  EXPECT_EQ(created[1].options, ZX_INTERRUPT_MODE_EDGE_HIGH);

  pci_platform_info_t info{};
  ASSERT_OK(pciroot.PcirootGetPciPlatformInfo(&info));
  zx::vmo owned_cam(info.cam.vmo);
  std::vector<zx::interrupt> owned_irqs;
  owned_irqs.reserve(info.legacy_irqs_count);
  for (size_t i = 0; i < info.legacy_irqs_count; i++) {
    owned_irqs.emplace_back(info.legacy_irqs_list[i].interrupt);
  }

  ASSERT_EQ(info.legacy_irqs_count, 2u);
  ASSERT_EQ(info.irq_routing_count, 3u);
  EXPECT_EQ(info.irq_routing_list[0].device_id, 1u);
  EXPECT_EQ(info.irq_routing_list[0].pins[0], 36u);
  EXPECT_EQ(info.irq_routing_list[1].device_id, 2u);
  EXPECT_EQ(info.irq_routing_list[1].pins[1], 36u);
  EXPECT_EQ(info.irq_routing_list[2].device_id, 3u);
  EXPECT_EQ(info.irq_routing_list[2].pins[0], 37u);
}

TEST(CrosvmPcirootTest, CreateInterruptsAndRoutingRejectsUnsupportedFlags) {
  fdf_testing::ScopedGlobalLogger logger(FUCHSIA_LOG_FATAL);
  ClearRecordedInterrupts();

  zx::resource fake_msi_resource;
  zx::resource fake_mmio_resource;
  zx::resource fake_irq_resource;
  zx::resource fake_iommu_resource;
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_SYSTEM, fake_msi_resource.reset_and_get_address()));
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_MMIO, fake_mmio_resource.reset_and_get_address()));
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_IRQ, fake_irq_resource.reset_and_get_address()));
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_SYSTEM, fake_iommu_resource.reset_and_get_address()));

  PciRootHost root_host(fake_msi_resource.borrow(), fake_mmio_resource.borrow(),
                        zx::unowned_resource(), PCI_ADDRESS_SPACE_MEMORY);

  zx::vmo ecam;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &ecam));

  Pciroot pciroot("PCI0", &root_host, std::move(ecam), std::move(fake_irq_resource),
                  std::move(fake_iommu_resource), /*is_extended=*/true, {});

  // A valid first entry followed by an invalid entry must fail without creating any interrupts.
  const auto interrupt_map = std::to_array<pci_dt::Gicv3InterruptMapElement>({
      {
          .child_unit_address = pci_dt::BusAddress(1u << 11u),
          .pin = 1,
          .parent = pci_dt::Gicv3ParentInterruptSpecifier(
              pci_dt::Gicv3InterruptType::SPI, 4, pci_dt::Gicv3InterruptFlags::LevelTriggered),
      },
      {
          .child_unit_address = pci_dt::BusAddress(2u << 11u),
          .pin = 2,
          .parent = pci_dt::Gicv3ParentInterruptSpecifier(pci_dt::Gicv3InterruptType::SPI, 5, 0),
      },
  });

  EXPECT_STATUS(pciroot.CreateInterruptsAndRouting(interrupt_map).status_value(),
                ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(SnapshotRecordedInterrupts().empty());
}

TEST(CrosvmPcirootTest, CreateInterruptsAndRoutingRejectsConflictingSharedVectorFlags) {
  fdf_testing::ScopedGlobalLogger logger(FUCHSIA_LOG_FATAL);
  ClearRecordedInterrupts();

  zx::resource fake_msi_resource;
  zx::resource fake_mmio_resource;
  zx::resource fake_irq_resource;
  zx::resource fake_iommu_resource;
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_SYSTEM, fake_msi_resource.reset_and_get_address()));
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_MMIO, fake_mmio_resource.reset_and_get_address()));
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_IRQ, fake_irq_resource.reset_and_get_address()));
  ASSERT_OK(fake_resource_create(ZX_RSRC_KIND_SYSTEM, fake_iommu_resource.reset_and_get_address()));

  PciRootHost root_host(fake_msi_resource.borrow(), fake_mmio_resource.borrow(),
                        zx::unowned_resource(), PCI_ADDRESS_SPACE_MEMORY);

  zx::vmo ecam;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &ecam));

  Pciroot pciroot("PCI0", &root_host, std::move(ecam), std::move(fake_irq_resource),
                  std::move(fake_iommu_resource), /*is_extended=*/true, {});

  const auto interrupt_map = std::to_array<pci_dt::Gicv3InterruptMapElement>({
      {
          .child_unit_address = pci_dt::BusAddress(1u << 11u),
          .pin = 1,
          .parent = pci_dt::Gicv3ParentInterruptSpecifier(
              pci_dt::Gicv3InterruptType::SPI, 4, pci_dt::Gicv3InterruptFlags::LevelTriggered),
      },
      {
          .child_unit_address = pci_dt::BusAddress(2u << 11u),
          .pin = 2,
          .parent = pci_dt::Gicv3ParentInterruptSpecifier(
              pci_dt::Gicv3InterruptType::SPI, 4, pci_dt::Gicv3InterruptFlags::EdgeTriggered),
      },
  });

  EXPECT_STATUS(pciroot.CreateInterruptsAndRouting(interrupt_map).status_value(),
                ZX_ERR_INVALID_ARGS);
  EXPECT_TRUE(SnapshotRecordedInterrupts().empty());
}

}  // namespace
}  // namespace board_crosvm
