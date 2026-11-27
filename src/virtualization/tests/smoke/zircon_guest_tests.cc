// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async/dispatcher.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <array>
#include <span>
#include <string>
#include <string_view>
#include <utility>

#include <gtest/gtest.h>

#include "src/virtualization/tests/lib/enclosed_guest.h"
#include "src/virtualization/tests/lib/guest_test.h"

namespace {

// TODO(fxbug.dev/353616233): Investigate flaky timeouts when running asan variants.
#if !__has_feature(address_sanitizer)

constexpr char kZirconSmokeGuestUrl[] =
    "zircon_smoke_guest_manager#meta/zircon_smoke_guest_manager.cm";

class ZirconSmokeEnclosedGuest : public ZirconEnclosedGuest {
 public:
  ZirconSmokeEnclosedGuest(async_dispatcher_t* dispatcher, RunLoopUntilFunc run_loop_until)
      : ZirconEnclosedGuest(dispatcher, std::move(run_loop_until)) {}

  zx_status_t BuildLaunchInfo(GuestLaunchInfo* launch_info) override {
    if (zx_status_t status = ZirconEnclosedGuest::BuildLaunchInfo(launch_info); status != ZX_OK) {
      return status;
    }
    launch_info->url = kZirconSmokeGuestUrl;
    // EnclosedGuest::LaunchInternal connects to vsock unless explicitly disabled.
    launch_info->config.set_virtio_vsock(false);
    return ZX_OK;
  }

 protected:
  std::span<const std::string_view> ExpectedReadyProcesses() const override {
    static constexpr std::array<std::string_view, 2> kExpectedProcesses = {
        "driver_manager",
        "console-launcher",
    };
    return kExpectedProcesses;
  }
};

class ZirconSmokeTest : public GuestTest<ZirconSmokeEnclosedGuest> {};

TEST_F(ZirconSmokeTest, Boot) {
  std::string result;
  zx_status_t status = Execute({"echo", "Boot Complete!"}, &result);

  EXPECT_EQ(ZX_OK, status);
  EXPECT_EQ(result, "Boot Complete!\n");
}

#endif

}  // namespace
