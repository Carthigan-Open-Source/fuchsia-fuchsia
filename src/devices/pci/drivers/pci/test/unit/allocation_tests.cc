// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/zx/result.h>
#include <zircon/limits.h>
#include <zircon/syscalls.h>

#include <memory>
#include <optional>

#include <gtest/gtest.h>

#include "src/devices/pci/drivers/pci/allocation.h"
#include "src/devices/pci/drivers/pci/test/fakes/fake_allocator.h"
#include "src/devices/pci/drivers/pci/test/fakes/fake_root_service.h"
#include "src/lib/testing/predicates/status.h"

namespace pci {
namespace {

class PciAllocationTests : public ::testing::Test {
 protected:
  void SetUp() override {
    ASSERT_OK(loop_.StartThread("allocation-fidl-thread"));
    auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_pci_root::Root>();
    ASSERT_OK(endpoints);
    root_server_.Bind(loop_.dispatcher(), std::move(endpoints->server));
    root_client_ =
        fidl::WireSyncClient<fuchsia_hardware_pci_root::Root>(std::move(endpoints->client));
  }

  void TearDown() override { loop_.Shutdown(); }

  FakeRootServer& root_server() { return root_server_; }
  const fidl::WireSyncClient<fuchsia_hardware_pci_root::Root>& root_client() {
    return root_client_;
  }

  void AllocationTypeHelper(PciRootAllocator::WindowType window_type,
                            fuchsia_hardware_pci_root::AddressSpace expected_type) {
    PciRootAllocator root_allocator(root_client(), window_type);
    EXPECT_EQ(root_allocator.type(), expected_type);

    size_t page_size = zx_system_get_page_size();
    auto root_result = root_allocator.Allocate(std::nullopt, page_size * 4);
    ASSERT_OK(root_result.status_value());
    ASSERT_EQ(root_result->type(), expected_type);

    PciRegionAllocator region_allocator;
    ASSERT_OK(region_allocator.SetParentAllocation(std::move(root_result.value())));
    ASSERT_EQ(region_allocator.type(), expected_type);

    auto region_allocator_result = region_allocator.Allocate(std::nullopt, page_size);
    ASSERT_OK(region_allocator_result.status_value());
    ASSERT_EQ(region_allocator_result->type(), expected_type);
  }

 private:
  fdf_testing::ScopedGlobalLogger logger_;
  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  FakeRootServer root_server_;
  fidl::WireSyncClient<fuchsia_hardware_pci_root::Root> root_client_;
};

// Tests that GetAddressSpace allocations are tracked through
// PciRootAllocation and PciRegionAllocation dtors.
TEST_F(PciAllocationTests, BalancedAllocation) {
  PciRootAllocator root_alloc(root_client(), PciRootAllocator::WindowType::kMmio64);
  {
    auto alloc1 = root_alloc.Allocate(std::nullopt, zx_system_get_page_size());
    EXPECT_TRUE(alloc1.is_ok());
    EXPECT_EQ(1u, root_server().allocation_eps().size());
    auto alloc2 = root_alloc.Allocate(1024u, zx_system_get_page_size());
    EXPECT_TRUE(alloc2.is_ok());
    EXPECT_EQ(2u, root_server().allocation_eps().size());
  }
}

TEST_F(PciAllocationTests, RootNaturalAlignment) {
  PciRootAllocator root_alloc(root_client(), PciRootAllocator::WindowType::kMmio64);

  // Allocate the front 1024 bytes.
  auto alloc1 = root_alloc.Allocate(std::nullopt, 0x400);
  ASSERT_TRUE(alloc1.is_ok());

  // Attempt to allocate 8192, which needs to be naturally aligned to the same
  // size. It cannot start at 1024 where the previous allocation ended.
  size_t alloc2_sz = 8192;
  auto alloc2 = root_alloc.Allocate(std::nullopt, alloc2_sz);
  ASSERT_TRUE(alloc2.is_ok());
  EXPECT_TRUE(alloc2->base() % alloc2_sz == 0);
  EXPECT_EQ(alloc2->size(), alloc2_sz);
}

TEST_F(PciAllocationTests, RegionNaturalAlignment) {
  PciRootAllocator root_alloc(root_client(), PciRootAllocator::WindowType::kMmio64);

  auto result = root_alloc.Allocate(std::nullopt, 0x1000000);
  std::unique_ptr<PciAllocation> root_allocation = std::move(result.value());
  PciRegionAllocator pci_allocator;
  pci_allocator.SetParentAllocation(std::move(root_allocation));

  // Allocate the front 1024 bytes.
  auto alloc1 = pci_allocator.Allocate(std::nullopt, 0x400);
  ASSERT_TRUE(alloc1.is_ok());

  // Attempt to allocate 16K, which needs to be naturally aligned to the same
  // size. It cannot start at 1024 where the previous allocation ended.
  size_t alloc2_sz = 0x10000;
  auto alloc2 = pci_allocator.Allocate(std::nullopt, alloc2_sz);
  ASSERT_TRUE(alloc2.is_ok());
  EXPECT_EQ(alloc2->size(), alloc2_sz);
  EXPECT_EQ(alloc2->base() & (alloc2_sz - 1), 0u);
}

TEST_F(PciAllocationTests, ZeroSize) {
  PciRootAllocator root_alloc(root_client(), PciRootAllocator::WindowType::kMmio64);

  ASSERT_TRUE(root_alloc.Allocate(0, 0).is_error());
}

// Since test allocations lack a valid resource they should fail when
// CreateVMObject is called
TEST_F(PciAllocationTests, VmoCreationFailure) {
  zx::vmo vmo;
  PciRootAllocator root(root_client(), PciRootAllocator::WindowType::kMmio64);
  PciAllocator* root_ptr = &root;
  auto alloc = root_ptr->Allocate(std::nullopt, zx_system_get_page_size());
  EXPECT_TRUE(alloc.is_ok());
  EXPECT_OK(alloc->CreateVmo().status_value());
}

TEST_F(PciAllocationTests, CreateVmoPrefix) {
  const size_t page_size = zx_system_get_page_size();
  PciRootAllocator root(root_client(), PciRootAllocator::WindowType::kMmio64);
  auto alloc = root.Allocate(std::nullopt, 4 * page_size);
  ASSERT_OK(alloc);

  {
    zx::result<zx::vmo> full_vmo = alloc->CreateVmo();
    ASSERT_OK(full_vmo);
    uint64_t vmo_size = 0;
    ASSERT_OK(full_vmo->get_size(&vmo_size));
    EXPECT_EQ(vmo_size, 4 * page_size);
    EXPECT_OK(full_vmo->set_cache_policy(ZX_CACHE_POLICY_UNCACHED_DEVICE));
  }

  {
    zx::result<zx::vmo> prefix_vmo = alloc->CreateVmo(2 * page_size);
    ASSERT_OK(prefix_vmo);
    uint64_t vmo_size = 0;
    ASSERT_OK(prefix_vmo->get_size(&vmo_size));
    EXPECT_EQ(vmo_size, 2 * page_size);
    EXPECT_OK(prefix_vmo->set_cache_policy(ZX_CACHE_POLICY_UNCACHED_DEVICE));
  }

  {
    // A length that isn't page aligned rounds up to a whole page.
    zx::result<zx::vmo> partial_vmo = alloc->CreateVmo(128);
    ASSERT_OK(partial_vmo);
    uint64_t vmo_size = 0;
    ASSERT_OK(partial_vmo->get_size(&vmo_size));
    EXPECT_EQ(vmo_size, page_size);
  }

  EXPECT_STATUS(alloc->CreateVmo(0), ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(alloc->CreateVmo(5 * page_size), ZX_ERR_OUT_OF_RANGE);
}

// Ensure that all allocator and allocation types report the correct address
// space type even as they're passed to downstream allocators.
TEST_F(PciAllocationTests, IoType) {
  EXPECT_NO_FATAL_FAILURE(AllocationTypeHelper(PciRootAllocator::WindowType::kIo,
                                               fuchsia_hardware_pci_root::AddressSpace::kIo));
}

TEST_F(PciAllocationTests, MmioType) {
  EXPECT_NO_FATAL_FAILURE(AllocationTypeHelper(PciRootAllocator::WindowType::kMmio64,
                                               fuchsia_hardware_pci_root::AddressSpace::kMemory));
}

TEST_F(PciAllocationTests, Mmio32RequestsLowMemory) {
  PciRootAllocator mmio32(root_client(), PciRootAllocator::WindowType::kMmio32);
  auto low_alloc = mmio32.Allocate(std::nullopt, zx_system_get_page_size());
  ASSERT_OK(low_alloc);
  EXPECT_EQ(low_alloc->base(), FakeRootServer::kDefaultLowMemoryAddress);

  PciRootAllocator mmio64(root_client(), PciRootAllocator::WindowType::kMmio64);
  auto high_alloc = mmio64.Allocate(std::nullopt, zx_system_get_page_size());
  ASSERT_OK(high_alloc);
  EXPECT_EQ(high_alloc->base(), FakeRootServer::kDefaultHighMemoryAddress);
}

TEST_F(PciAllocationTests, MmioBackedIoType) {
  root_server().set_io_type(fuchsia_hardware_pci_root::AddressSpace::kMemory);

  PciRootAllocator root_allocator(root_client(), PciRootAllocator::WindowType::kIo);
  EXPECT_EQ(root_allocator.type(), fuchsia_hardware_pci_root::AddressSpace::kIo);

  size_t page_size = zx_system_get_page_size();
  auto root_result = root_allocator.Allocate(std::nullopt, page_size * 4);
  ASSERT_OK(root_result.status_value());
  ASSERT_EQ(root_result->type(), fuchsia_hardware_pci_root::AddressSpace::kMemory);

  PciRegionAllocator region_allocator;
  ASSERT_OK(region_allocator.SetParentAllocation(std::move(root_result.value())));
  ASSERT_EQ(region_allocator.type(), fuchsia_hardware_pci_root::AddressSpace::kMemory);

  auto region_allocator_result = region_allocator.Allocate(std::nullopt, page_size);
  ASSERT_OK(region_allocator_result.status_value());
  ASSERT_EQ(region_allocator_result->type(), fuchsia_hardware_pci_root::AddressSpace::kMemory);
}

// A PciRegionAllocator has no type until it is given a backing allocation and should assert.
TEST(PciAllocationTest, RegionTypeNone) {
  fdf_testing::ScopedGlobalLogger logger;
  PciRegionAllocator allocator;
  ASSERT_DEATH(allocator.type(), "");

  fuchsia_hardware_pci_root::AddressSpace type = fuchsia_hardware_pci_root::AddressSpace::kMemory;
  auto allocation = std::make_unique<FakeAllocation>(type, std::nullopt, 1024);
  ASSERT_OK(allocator.SetParentAllocation(std::move(allocation)));
  EXPECT_EQ(allocator.type(), type);
}

TEST(PciAllocationTest, InvalidResourceReturnsBadHandle) {
  fdf_testing::ScopedGlobalLogger logger;
  const size_t page_size = zx_system_get_page_size();
  auto allocation = std::make_unique<FakeAllocation>(
      fuchsia_hardware_pci_root::AddressSpace::kMemory, 0, page_size, zx::resource());
  EXPECT_STATUS(allocation->PciAllocation::CreateVmo(page_size), ZX_ERR_BAD_HANDLE);
  EXPECT_STATUS(allocation->PciAllocation::CreateResource(), ZX_ERR_BAD_HANDLE);

  PciRegionAllocator allocator;
  ASSERT_OK(allocator.SetParentAllocation(std::move(allocation)));
  EXPECT_STATUS(allocator.Allocate(std::nullopt, page_size), ZX_ERR_BAD_HANDLE);
}

}  // namespace
}  // namespace pci
