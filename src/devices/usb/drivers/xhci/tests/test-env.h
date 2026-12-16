// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_XHCI_TESTS_TEST_ENV_H_
#define SRC_DEVICES_USB_DRIVERS_XHCI_TESTS_TEST_ENV_H_

#include <lib/driver/fake-mmio-reg/cpp/fake-mmio-reg.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fpromise/promise.h>
#include <lib/synchronous-executor/executor.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <cstddef>
#include <cstdint>
#include <utility>

#include <gtest/gtest.h>

#include "src/devices/usb/drivers/xhci/usb-xhci.h"
#include "src/lib/testing/predicates/status.h"

namespace usb_xhci {

// Simulates a 64-bit MMIO register behind a 32-bit bridge where writing HI (+0x4) latches into
// hardware when LO (+0x0) is written. Because FakeMmioRegRegion does not pass access width to write
// callbacks, |OnWriteLo| combines |hi| only when |hi_pending| is set and |raw| fits in 32 bits.
struct Split64Reg {
  uint64_t value = 0;
  uint32_t hi = 0;
  bool hi_pending = false;
  bool wrote_hi_before_lo = false;
  size_t write_count = 0;
  size_t hi_before_lo_count = 0;

  void ResetTracking() {
    hi = 0;
    hi_pending = false;
    wrote_hi_before_lo = false;
    write_count = 0;
    hi_before_lo_count = 0;
  }

  uint64_t OnWriteLo(uint64_t raw) {
    ++write_count;
    const bool combine_hi = hi_pending && raw <= 0xffffffffULL;
    wrote_hi_before_lo = combine_hi;
    if (combine_hi) {
      ++hi_before_lo_count;
    }
    hi_pending = false;
    return combine_hi ? ((static_cast<uint64_t>(hi) << 32u) | raw) : raw;
  }
};

template <typename OnFullWrite>
inline void BindSplit64Reg(fake_mmio::FakeMmioRegRegion& region, zx_off_t lo_offset,
                           Split64Reg* reg, OnFullWrite on_full_write) {
  region[lo_offset + sizeof(uint32_t)].SetWriteCallback([reg](uint64_t value) {
    reg->hi = static_cast<uint32_t>(value);
    reg->hi_pending = true;
  });
  region[lo_offset].SetReadCallback([reg] { return reg->value; });
  region[lo_offset].SetWriteCallback([reg, on_full_write = std::move(on_full_write)](
                                         uint64_t value) { on_full_write(reg->OnWriteLo(value)); });
}

const zx::bti kFakeBti(42);

// Test-only helper. Provides the error-handling policy used by unit tests that stub
// EventRing::ScheduleTask without linking xhci-event-ring.cc. Production code does not
// use this helper - EventRing::ScheduleTask in xhci-event-ring.cc applies the same
// conditional logic inline.
inline void SchedulePromiseWithXhciExecutorPolicy(
    synchronous_executor::synchronous_executor& executor, UsbXhci* hci,
    fpromise::promise<void, zx_status_t> promise) {
  auto continuation =
      promise.or_else([hci](const zx_status_t& status) -> fpromise::result<void, zx_status_t> {
        if (status == ZX_ERR_BAD_STATE) {
          if (hci && hci->Running()) {
            fdf::error("Scheduled task returned a fatal error, shutting down");
            hci->Shutdown(status);
          } else {
            fdf::warn("Scheduled task returned ZX_ERR_BAD_STATE during shutdown; ignoring");
          }
        } else if (status != ZX_ERR_IO_NOT_PRESENT) {
          fdf::warn("Scheduled task failed: {}", zx_status_get_string(status));
        }
        return fpromise::ok();
      });
  executor.schedule_task(std::move(continuation));
}

class EmptyTestEnvironment : fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override { return zx::ok(); }
};

class EmptyTestConfig final {
 public:
  using DriverType = usb_xhci::UsbXhci;
  using EnvironmentType = EmptyTestEnvironment;
};

}  // namespace usb_xhci

#endif  // SRC_DEVICES_USB_DRIVERS_XHCI_TESTS_TEST_ENV_H_
