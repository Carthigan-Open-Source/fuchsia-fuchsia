// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#ifndef SRC_DEVICES_PCI_DRIVERS_PCI_BRIDGE_H_
#define SRC_DEVICES_PCI_DRIVERS_PCI_BRIDGE_H_

#include <lib/pci/constants.h>
#include <sys/types.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>

#include <fbl/macros.h>
#include <fbl/ref_ptr.h>
#include <region-alloc/region-alloc.h>

#include "src/devices/pci/drivers/pci/allocation.h"
#include "src/devices/pci/drivers/pci/device.h"
#include "src/devices/pci/drivers/pci/ref_counted.h"
#include "src/devices/pci/drivers/pci/upstream_node.h"
#include "src/devices/pci/lib/cpp/config.h"

namespace pci {

class Bridge : public pci::Device, public UpstreamNode {
 public:
  static zx_status_t Create(std::unique_ptr<Config>&& config, UpstreamNode* upstream,
                            BusDeviceInterface* bdi, uint8_t managed_bus_id,
                            fbl::RefPtr<pci::Bridge>* out_bridge);
  // Derived device objects need to have refcounting implemented
  PCI_IMPLEMENT_REFCOUNTED;

  // Disallow copying, assigning and moving.
  Bridge(const Bridge&) = delete;
  Bridge(Bridge&&) = delete;
  Bridge& operator=(const Bridge&) = delete;
  Bridge& operator=(Bridge&&) = delete;

  // UpstreamNode overrides
  PciAllocator& mmio32_regions() final { return mmio32_regions_; }
  PciAllocator& mmio64_regions() final { return mmio64_regions_; }
  PciAllocator& io_regions() final { return io_regions_; }

  // Property accessors
  uint64_t mmio64_base() const { return mmio64_base_; }
  uint64_t mmio64_limit() const { return mmio64_limit_; }
  uint32_t mmio32_base() const { return mmio32_base_; }
  uint32_t mmio32_limit() const { return mmio32_limit_; }
  uint32_t io_base() const { return io_base_; }
  uint32_t io_limit() const { return io_limit_; }
  bool supports_32bit_io() const { return supports_32bit_io_; }

  // Device overrides
  void Unplug() final __TA_EXCLUDES(dev_lock_);

 protected:
  zx::result<> AllocateBars() final __TA_EXCLUDES(dev_lock_);
  zx::result<> AllocateBridgeWindowsLocked() __TA_REQUIRES(dev_lock_);
  zx_status_t SetBusMasteringUpstream(bool enabled) override;
  void Disable() final __TA_EXCLUDES(dev_lock_);

 private:
  Bridge(std::unique_ptr<Config>&& config, UpstreamNode* upstream, BusDeviceInterface* bdi,
         uint8_t mbus_id);
  zx_status_t Init() __TA_EXCLUDES(dev_lock_);

  zx_status_t ParseBusWindowsLocked() __TA_REQUIRES(dev_lock_);

  PciRegionAllocator mmio32_regions_;
  PciRegionAllocator mmio64_regions_;
  PciRegionAllocator io_regions_;

  uint64_t mmio64_base_ = 0;
  uint64_t mmio64_limit_ = 0;
  uint32_t mmio32_base_ = 0;
  uint32_t mmio32_limit_ = 0;
  uint32_t io_base_ = 0;
  uint32_t io_limit_ = 0;
  uint32_t downstream_bus_mastering_cnt_ = 0;
  bool supports_32bit_io_ = false;
};

}  // namespace pci

#endif  // SRC_DEVICES_PCI_DRIVERS_PCI_BRIDGE_H_
