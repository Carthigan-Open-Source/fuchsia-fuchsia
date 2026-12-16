// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_PCI_DRIVERS_PCI_TEST_FAKES_FAKE_UPSTREAM_NODE_H_
#define SRC_DEVICES_PCI_DRIVERS_PCI_TEST_FAKES_FAKE_UPSTREAM_NODE_H_

#include "src/devices/pci/drivers/pci/ref_counted.h"
#include "src/devices/pci/drivers/pci/test/fakes/fake_allocator.h"
#include "src/devices/pci/drivers/pci/upstream_node.h"

namespace pci {

class FakeUpstreamNode : public UpstreamNode {
 public:
  FakeUpstreamNode(Type type, uint32_t mbus_id)
      : UpstreamNode(type, mbus_id),
        mmio64_alloc_(fuchsia_hardware_pci_root::AddressSpace::kMemory),
        mmio32_alloc_(fuchsia_hardware_pci_root::AddressSpace::kMemory),
#ifdef __x86_64__
        io_alloc_(fuchsia_hardware_pci_root::AddressSpace::kIo)
#elif defined(__aarch64__) || defined(__riscv)
        io_alloc_(fuchsia_hardware_pci_root::AddressSpace::kMemory)
#endif
  {
  }

  PciAllocator& mmio64_regions() final { return mmio64_alloc_; }
  PciAllocator& mmio32_regions() final { return mmio32_alloc_; }
  PciAllocator& io_regions() final { return io_alloc_; }

  FakeAllocator& fake_mmio64_regions() { return mmio64_alloc_; }
  FakeAllocator& fake_mmio32_regions() { return mmio32_alloc_; }
  FakeAllocator& fake_io_regions() { return io_alloc_; }

  void ConfigureDownstreamDevices() final { UpstreamNode::ConfigureDownstreamDevices(); }
  void UnplugDownstream() final { UpstreamNode::UnplugDownstream(); }
  void DisableDownstream() final { UpstreamNode::DisableDownstream(); }
  zx_status_t SetBusMasteringUpstream(bool) final { return ZX_OK; }

  PCI_IMPLEMENT_REFCOUNTED;

 private:
  FakeAllocator mmio64_alloc_;
  FakeAllocator mmio32_alloc_;
  FakeAllocator io_alloc_;
};

}  // namespace pci

#endif  // SRC_DEVICES_PCI_DRIVERS_PCI_TEST_FAKES_FAKE_UPSTREAM_NODE_H_
