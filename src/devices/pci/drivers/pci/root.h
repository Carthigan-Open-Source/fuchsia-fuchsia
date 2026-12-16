// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_PCI_DRIVERS_PCI_ROOT_H_
#define SRC_DEVICES_PCI_DRIVERS_PCI_ROOT_H_

#include <zircon/compiler.h>

#include <fbl/macros.h>
#include <fbl/ref_ptr.h>

#include "src/devices/pci/drivers/pci/allocation.h"
#include "src/devices/pci/drivers/pci/ref_counted.h"
#include "src/devices/pci/drivers/pci/upstream_node.h"

namespace pci {
// Forward declaration of Bus to avoid recursive header inclusion between
// bus.h and root.h
class Bus;
class PciRoot : public UpstreamNode {
 public:
  // Implement refcounting for UpstreamNode
  PCI_IMPLEMENT_REFCOUNTED;

  // Disallow copying, assigning and moving.
  PciRoot(const PciRoot&) = delete;
  PciRoot(PciRoot&&) = delete;
  PciRoot& operator=(const PciRoot&) = delete;
  PciRoot& operator=(PciRoot&&) = delete;
  virtual ~PciRoot() {}

  PciAllocator& mmio32_regions() final { return mmio32_regions_; }
  PciAllocator& mmio64_regions() final { return mmio64_regions_; }
  PciAllocator& io_regions() final { return io_regions_; }
  zx_status_t SetBusMasteringUpstream(bool) override { return ZX_OK; }

 protected:
  // PciRootAllocators forward address space requests to fuchsia.hardware.pci.root.Root
  // across the three standard windows:
  //
  // - mmio32: 32-bit MMIO (< 4 GiB)
  // - mmio64: 64-bit MMIO
  // - io: I/O space
  PciRoot(uint32_t mbus_id, const fidl::WireSyncClient<fuchsia_hardware_pci_root::Root>& root)
      : UpstreamNode(UpstreamNode::Type::ROOT, mbus_id),
        mmio32_regions_(root, PciRootAllocator::WindowType::kMmio32),
        mmio64_regions_(root, PciRootAllocator::WindowType::kMmio64),
        io_regions_(root, PciRootAllocator::WindowType::kIo) {}

 private:
  PciRootAllocator mmio32_regions_;
  PciRootAllocator mmio64_regions_;
  PciRootAllocator io_regions_;

  // Only allow the bus driver to instantiate a PciRoot
  friend class Bus;
};

// The PcieRoot derived version exists for support of RCRB (root complex
// register block), but is not implemented yet.
class PcieRoot : public PciRoot {
  PcieRoot(uint32_t managed_bus_id,
           const fidl::WireSyncClient<fuchsia_hardware_pci_root::Root>& root)
      : PciRoot(managed_bus_id, root) {}
  virtual ~PcieRoot() {}
};

}  // namespace pci

#endif  // SRC_DEVICES_PCI_DRIVERS_PCI_ROOT_H_
