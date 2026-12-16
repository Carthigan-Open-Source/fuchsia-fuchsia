// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#ifndef SRC_DEVICES_PCI_DRIVERS_PCI_TEST_FAKES_FAKE_CONFIG_H_
#define SRC_DEVICES_PCI_DRIVERS_PCI_TEST_FAKES_FAKE_CONFIG_H_

#include <lib/driver/mmio/cpp/mmio.h>

#include <cstdint>
#include <optional>

#include "src/devices/pci/drivers/pci/test/fakes/fake_ecam.h"
#include "src/devices/pci/drivers/pci/test/fakes/test_device.h"
#include "src/devices/pci/lib/cpp/config.h"

namespace pci {

// For most operations a real MmioConfig is fine for working with
// a fake ecam. However, for BAR probing we need to mock the side
// effects of the writes that are used to determine the size of
// the BAR. Fortunately, these writes are always UINT32_MAX and can
// be caught because they are not otherwise valid. If necessary, this
// class can be extended to handle other side-effects as well.
//
// Without |bar_sizes|, BARs take the sizes of kTestDeviceBars (or the virtio-input layout for
// virtio devices). With |bar_sizes|, every BAR is treated as a 32-bit BAR of the given size.
class FakeMmioConfig final : public MmioConfig {
 public:
  FakeMmioConfig(fuchsia_hardware_pci::wire::Bdf bdf, fdf::MmioView&& view,
                 std::optional<FakeBarSizes> bar_sizes = std::nullopt)
      : MmioConfig(bdf, view), bar_sizes_(bar_sizes) {}

  void MockBarProbeSideEffects(uint32_t bar_id) const {
    const uint16_t offset = static_cast<uint16_t>(config::BaseAddress(bar_id).addr());
    MmioConfig::Write32(FakeProbedBarValue(bar_id, MmioConfig::Read32(offset), BarSize(bar_id)),
                        offset);
  }

  const char* type() const final { return "mmio"; }

 protected:
  void Write32(uint32_t val, uint16_t offset) const final {
    // A 32-bit write of all 1s to a BAR register is reserved for querying the BAR size as long
    // as it's not the upper half of a 64 bit register.
    if (std::optional<uint32_t> bar_id = FakeBarIdForOffset(offset);
        bar_id && val == UINT32_MAX && !IsUpperHalf(*bar_id)) {
      MockBarProbeSideEffects(*bar_id);
      return;
    }
    MmioConfig::Write32(val, offset);
  }

 private:
  bool IsVirtio() const { return config::VendorId.ReadFrom(this).reg_value() == 0x1af4; }

  uint32_t BarSize(uint32_t bar_id) const {
    if (bar_sizes_) {
      return (*bar_sizes_)[bar_id];
    }
    if (IsVirtio()) {
      // Virtio-input config has BAR 1 and BAR 4 implemented (each 4KB), other BARs unimplemented.
      return (bar_id == 1 || bar_id == 4) ? 4096 : 0;
    }
    return kTestDeviceBars[bar_id].size;
  }

  bool IsUpperHalf(uint32_t bar_id) const {
    if (bar_sizes_) {
      return false;
    }
    return IsVirtio() ? (bar_id == 5) : kTestDeviceBars[bar_id].is_upper_half;
  }

  std::optional<FakeBarSizes> bar_sizes_;
};

}  // namespace pci

#endif  // SRC_DEVICES_PCI_DRIVERS_PCI_TEST_FAKES_FAKE_CONFIG_H_
