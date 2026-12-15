// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/aml-canvas/aml-canvas.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/driver/fake-bti/cpp/fake-bti.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/mmio/cpp/mmio-buffer.h>
#include <lib/driver/mock-mmio/cpp/globally-ordered-region.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>

#include <algorithm>
#include <vector>

#include <gtest/gtest.h>

#include "src/graphics/display/drivers/aml-canvas/dmc-regs.h"
#include "src/lib/testing/predicates/status.h"

namespace aml_canvas {

namespace {

const uint32_t kVmoTestSize = zx_system_get_page_size();

constexpr fuchsia_hardware_amlogiccanvas::wire::CanvasInfo test_canvas_info = {
    .height = 240,
    .stride_bytes = 16,
    .blkmode = fuchsia_hardware_amlogiccanvas::CanvasBlockMode::kLinear,
};

constexpr fuchsia_hardware_amlogiccanvas::wire::CanvasInfo invalid_canvas_info = {
    .height = 240,
    .stride_bytes = 15,
    .blkmode = fuchsia_hardware_amlogiccanvas::CanvasBlockMode::kLinear,
};

// Register addresses from the A311D datasgeet section 13.1.2 "DDR" >
// "Register description". DMC is typo-ed as DC.
constexpr zx_off_t kCanvasLutDataLowOffset = zx_off_t{0x0012} * 4;
constexpr zx_off_t kCanvasLutDataHighOffset = zx_off_t{0x0013} * 4;
constexpr zx_off_t kCanvasLutAddressOffset = zx_off_t{0x0014} * 4;

class AmlCanvasTest : public testing::Test {
 protected:
  void SetUp() override {
    zx::result bti = fake_bti::CreateFakeBti();
    ASSERT_OK(bti);
    ASSERT_OK(bti->duplicate(ZX_RIGHT_SAME_RIGHTS, &bti_));

    for (size_t i = 0; i < kNumCanvasEntries; i++) {
      if (i == kBootloaderSplashCanvasIndex) {
        continue;
      }
      ExpectClearLutEntry(static_cast<uint8_t>(i));
    }

    auto endpoints = fidl::Endpoints<fuchsia_hardware_amlogiccanvas::Device>::Create();

    // TODO(136015): This test should invoke ::Create(), which requires a FakePDevFidl.
    zx::result<std::unique_ptr<AmlCanvas>> canvas_result = AmlCanvas::Create(
        mmio_range_.GetMmioBuffer(), std::move(bti.value()), inspect::Inspector{});
    ASSERT_OK(canvas_result);
    canvas_ = std::move(canvas_result).value();

    canvas_->BindClient(std::move(endpoints.server));
    canvas_client_.Bind(std::move(endpoints.client));
  }

  void TearDown() override {
    canvas_.reset();
    mmio_range_.CheckAllAccessesReplayed();
  }

 public:
  // Because this test is using a fidl::WireSyncClient, we need to run any ops on the client on
  // their own thread because the testing thread is shared with the client end.
  static void RunSyncClientTask(fit::closure task) {
    async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
    loop.StartThread();
    zx::result result = fdf::RunOnDispatcherSync(loop.dispatcher(), std::move(task));
    ASSERT_OK(result);
  }

  zx_status_t CreateNewCanvas() {
    zx::vmo vmo;
    EXPECT_OK(zx::vmo::create(kVmoTestSize, 0, &vmo));

    zx_status_t status{ZX_OK};
    RunSyncClientTask([&]() {
      fidl::WireResult result = canvas_client_->Config(std::move(vmo), 0, test_canvas_info);
      if (!result.ok()) {
        status = result.error().status();
      } else if (result->is_error()) {
        status = result->error_value();
      } else {
        canvas_indices_.push_back(result->value()->canvas_idx);
      }
    });
    return status;
  }

  zx_status_t CreateNewCanvasInvalid() {
    zx::vmo vmo;
    EXPECT_OK(zx::vmo::create(kVmoTestSize, 0, &vmo));

    zx_status_t status = ZX_OK;
    RunSyncClientTask([&]() {
      fidl::WireResult result = canvas_client_->Config(std::move(vmo), 0, invalid_canvas_info);
      if (!result.ok()) {
        status = result.error().status();
      } else if (result->is_error()) {
        status = result->error_value();
      }
    });

    // We should be returning an error since we are creating an invalid canvas.
    EXPECT_NE(ZX_OK, status);
    return status;
  }

  zx_status_t FreeCanvas(uint8_t index) {
    auto it = std::find(canvas_indices_.begin(), canvas_indices_.end(), index);
    if (it != canvas_indices_.end()) {
      canvas_indices_.erase(it);
      ExpectClearLutEntry(index);
    }

    zx_status_t status{ZX_OK};
    RunSyncClientTask([&]() {
      fidl::WireResult result = canvas_client_->Free(index);
      if (!result.ok()) {
        status = result.error().status();
      } else if (result->is_error()) {
        status = result->error_value();
      }
    });
    return status;
  }

  zx_status_t FreeAllCanvases() {
    zx_status_t status{ZX_OK};
    while (!canvas_indices_.empty()) {
      uint8_t index = canvas_indices_.back();
      canvas_indices_.pop_back();
      ExpectClearLutEntry(index);

      RunSyncClientTask([&]() {
        auto result = canvas_client_->Free(index);
        if (!result.ok()) {
          status = result.error().status();
        } else if (result->is_error()) {
          status = result->error_value();
        };
      });
      if (status != ZX_OK) {
        return status;
      }
    }
    return status;
  }

  void SetRegisterExpectations() {
    // TODO(costan): Remove the read expectations when we get rid of the unnecessary R/M/W.
    mmio_range_.Expect(mock_mmio::GloballyOrderedRegion::AccessList({
        {.address = kCanvasLutDataLowOffset, .value = CanvasLutDataLowValue(), .write = true},
        {.address = kCanvasLutDataHighOffset, .value = CanvasLutDataHighValue(), .write = true},
        {.address = kCanvasLutAddressOffset,
         .value = CanvasLutAddrValue(NextCanvasIndex()),
         .write = true},
        {.address = kCanvasLutDataHighOffset, .value = CanvasLutDataHighValue()},
    }));
  }

  void SetRegisterExpectations(uint8_t index) {
    // TODO(costan): Remove the read expectations when we get rid of the unnecessary R/M/W.
    mmio_range_.Expect(mock_mmio::GloballyOrderedRegion::AccessList({
        {.address = kCanvasLutDataLowOffset, .value = CanvasLutDataLowValue(), .write = true},
        {.address = kCanvasLutDataHighOffset, .value = CanvasLutDataHighValue(), .write = true},
        {.address = kCanvasLutAddressOffset, .value = CanvasLutAddrValue(index), .write = true},
        {.address = kCanvasLutDataHighOffset, .value = CanvasLutDataHighValue()},
    }));
  }

  void ExpectClearLutEntry(uint8_t index) {
    mmio_range_.Expect(mock_mmio::GloballyOrderedRegion::AccessList({
        {
            .address = kCanvasLutDataLowOffset,
            .value = PlaceholderCanvasLutDataLowValue(),
            .write = true,
        },
        {
            .address = kCanvasLutDataHighOffset,
            .value = PlaceholderCanvasLutDataHighValue(),
            .write = true,
        },
        {.address = kCanvasLutAddressOffset, .value = CanvasLutAddrValue(index), .write = true},
        {.address = kCanvasLutDataHighOffset, .value = PlaceholderCanvasLutDataHighValue()},
    }));
  }

  zx_status_t ReleaseBootloaderCanvas() {
    zx_status_t status = ZX_OK;
    RunSyncClientTask([&] {
      fidl::WireResult result = canvas_client_->Free(kBootloaderSplashCanvasIndex);
      if (!result.ok()) {
        status = result.error().status();
      } else if (result->is_error()) {
        status = result->error_value();
      }
    });
    if (status == ZX_OK) {
      bootloader_splash_reserved_ = false;
    }
    return status;
  }

  fidl::WireSyncClient<fuchsia_hardware_amlogiccanvas::Device> ConnectNewClient() {
    auto [client_end, server_end] =
        fidl::Endpoints<fuchsia_hardware_amlogiccanvas::Device>::Create();
    canvas_->BindClient(std::move(server_end));
    return fidl::WireSyncClient<fuchsia_hardware_amlogiccanvas::Device>(std::move(client_end));
  }

  static zx::result<uint8_t> ConfigCanvasOnClient(
      const fidl::WireSyncClient<fuchsia_hardware_amlogiccanvas::Device>& client) {
    zx::vmo vmo;
    EXPECT_OK(zx::vmo::create(kVmoTestSize, 0, &vmo));

    zx::result<uint8_t> out = zx::error(ZX_ERR_INTERNAL);
    RunSyncClientTask([&] {
      fidl::WireResult result = client->Config(std::move(vmo), 0, test_canvas_info);
      if (!result.ok()) {
        out = zx::error(result.error().status());
      } else if (result->is_error()) {
        out = zx::error(result->error_value());
      } else {
        out = zx::ok(result->value()->canvas_idx);
      }
    });
    return out;
  }

  static zx_status_t FreeCanvasOnClient(
      const fidl::WireSyncClient<fuchsia_hardware_amlogiccanvas::Device>& client, uint8_t index) {
    zx_status_t status = ZX_OK;
    RunSyncClientTask([&] {
      fidl::WireResult result = client->Free(index);
      if (!result.ok()) {
        status = result.error().status();
      } else if (result->is_error()) {
        status = result->error_value();
      }
    });
    return status;
  }

  size_t PinnedVmoCount() const {
    zx::result pinned = fake_bti::GetPinnedVmo(bti_.borrow());
    EXPECT_OK(pinned);
    return pinned.is_ok() ? pinned->size() : 0;
  }

 protected:
  static uint32_t CanvasLutAddrValue(uint8_t index) {
    auto lut_addr = CanvasLutAddr::Get().FromValue(0);
    lut_addr.set_dmc_cav_addr_index(index);
    lut_addr.set_dmc_cav_addr_wr(1);
    return lut_addr.reg_value();
  }

  fdf_testing::DriverRuntime runtime_;
  fdf_testing::ScopedGlobalLogger logger_;

  std::vector<uint8_t> canvas_indices_;

  static constexpr int kMmioRangeSize = 0x100;
  mock_mmio::GloballyOrderedRegion mmio_range_{kMmioRangeSize,
                                               mock_mmio::GloballyOrderedRegion::Size::k32};

  // Note, set up to execute on testing thread.
  std::unique_ptr<AmlCanvas> canvas_;

  fidl::WireSyncClient<fuchsia_hardware_amlogiccanvas::Device> canvas_client_;

 private:
  uint8_t NextCanvasIndex() const {
    uint8_t next = static_cast<uint8_t>(canvas_indices_.size());
    if (bootloader_splash_reserved_ && next >= kBootloaderSplashCanvasIndex) {
      next++;
    }
    return next;
  }

  static uint32_t PlaceholderCanvasLutDataLowValue() {
    auto data_low = CanvasLutDataLow::Get().FromValue(0);
    data_low.SetDmcCavWidth(32u >> 3u);
    data_low.set_dmc_cav_addr(static_cast<uint32_t>(FAKE_BTI_PHYS_ADDR) >> 3u);
    return data_low.reg_value();
  }

  static uint32_t PlaceholderCanvasLutDataHighValue() {
    auto data_high = CanvasLutDataHigh::Get().FromValue(0);
    data_high.SetDmcCavWidth(32u >> 3u);
    data_high.set_dmc_cav_height(1);
    data_high.set_dmc_cav_blkmode(
        static_cast<uint32_t>(fuchsia_hardware_amlogiccanvas::CanvasBlockMode::kLinear));
    data_high.set_dmc_cav_xwrap(1);
    data_high.set_dmc_cav_ywrap(1);
    data_high.set_dmc_cav_endianness(0);
    return data_high.reg_value();
  }

  static uint32_t CanvasLutDataLowValue() {
    auto data_low = CanvasLutDataLow::Get().FromValue(0);
    data_low.SetDmcCavWidth(test_canvas_info.stride_bytes >> 3u);
    data_low.set_dmc_cav_addr(static_cast<uint32_t>(FAKE_BTI_PHYS_ADDR) >> 3u);
    return data_low.reg_value();
  }

  static uint32_t CanvasLutDataHighValue() {
    auto data_high = CanvasLutDataHigh::Get().FromValue(0);
    data_high.SetDmcCavWidth(test_canvas_info.stride_bytes >> 3u);
    data_high.set_dmc_cav_height(test_canvas_info.height);
    data_high.set_dmc_cav_blkmode(static_cast<uint32_t>(test_canvas_info.blkmode));
    data_high.set_dmc_cav_xwrap(
        test_canvas_info.flags & fuchsia_hardware_amlogiccanvas::CanvasFlags::kWrapHorizontal ? 1
                                                                                              : 0);
    data_high.set_dmc_cav_ywrap(
        test_canvas_info.flags & fuchsia_hardware_amlogiccanvas::CanvasFlags::kWrapVertical ? 1
                                                                                            : 0);
    data_high.set_dmc_cav_endianness(static_cast<uint32_t>(test_canvas_info.endianness));
    return data_high.reg_value();
  }

  zx::bti bti_;
  bool bootloader_splash_reserved_ = true;
};

TEST_F(AmlCanvasTest, CanvasConfigFreeSingle) {
  SetRegisterExpectations();
  EXPECT_OK(CreateNewCanvas());

  EXPECT_OK(FreeAllCanvases());
}

TEST_F(AmlCanvasTest, CanvasConfigFreeMultipleSequential) {
  // Create 5 canvases in sequence and verify that their indices are 0 through 4.
  for (int i = 0; i < 5; i++) {
    SetRegisterExpectations();
    EXPECT_OK(CreateNewCanvas());
  }

  // Free all 5 canvases created above.
  EXPECT_OK(FreeAllCanvases());
}

TEST_F(AmlCanvasTest, CanvasConfigFreeMultipleInterleaved) {
  // Create 5 canvases in sequence.
  for (int i = 0; i < 5; i++) {
    SetRegisterExpectations();
    EXPECT_OK(CreateNewCanvas());
  }

  // Free canvas index 1, so the next one created has index 1.
  EXPECT_OK(FreeCanvas(1));

  SetRegisterExpectations(1);
  EXPECT_OK(CreateNewCanvas());

  // Free canvas index 3, so the next one created has index 3.
  EXPECT_OK(FreeCanvas(3));

  SetRegisterExpectations(3);
  EXPECT_OK(CreateNewCanvas());

  EXPECT_OK(FreeAllCanvases());
}

TEST_F(AmlCanvasTest, CanvasFreeInvalidIndex) {
  // Free a canvas without having created any.
  EXPECT_STATUS(FreeCanvas(0), ZX_ERR_INVALID_ARGS);
}

TEST_F(AmlCanvasTest, CanvasConfigMaxLimit) {
  // While the bootloader splash slot (0x40) is reserved, 255 slots are available.
  for (size_t i = 0; i < kNumCanvasEntries - 1; i++) {
    SetRegisterExpectations();
    EXPECT_OK(CreateNewCanvas());
  }

  // Slot 0x40 must not have been handed out yet.
  EXPECT_EQ(std::ranges::find(canvas_indices_, kBootloaderSplashCanvasIndex),
            canvas_indices_.end());

  // Trying to create another canvas before releasing the bootloader slot fails.
  EXPECT_STATUS(CreateNewCanvas(), ZX_ERR_NOT_FOUND);

  // Freeing the bootloader splash slot clears it to the placeholder page and
  // makes it available for allocation.
  ExpectClearLutEntry(kBootloaderSplashCanvasIndex);
  EXPECT_OK(ReleaseBootloaderCanvas());

  // Calling Free(0x40) again once released returns ZX_ERR_INVALID_ARGS (no MMIO writes).
  EXPECT_STATUS(ReleaseBootloaderCanvas(), ZX_ERR_INVALID_ARGS);

  SetRegisterExpectations(kBootloaderSplashCanvasIndex);
  EXPECT_OK(CreateNewCanvas());
  EXPECT_EQ(canvas_indices_.back(), kBootloaderSplashCanvasIndex);

  // All 256 slots are now in use.
  EXPECT_STATUS(CreateNewCanvas(), ZX_ERR_NOT_FOUND);

  EXPECT_OK(FreeAllCanvases());
}

TEST_F(AmlCanvasTest, CanvasConfigUnaligned) {
  // Try to create a canvas with unaligned fuchsia_hardware_amlogiccanvas::wire::CanvasInfo width,
  // and verify that it fails.
  EXPECT_STATUS(CreateNewCanvasInvalid(), ZX_ERR_INVALID_ARGS);
}

TEST_F(AmlCanvasTest, CrossClientFreeRejectedAndDisconnectCleansUp) {
  // The pinned placeholder page accounts for 1 baseline pinned VMO.
  EXPECT_EQ(PinnedVmoCount(), 1u);

  fidl::WireSyncClient client1 = ConnectNewClient();
  fidl::WireSyncClient client2 = ConnectNewClient();

  SetRegisterExpectations(0);
  zx::result<uint8_t> idx1 = ConfigCanvasOnClient(client1);
  ASSERT_OK(idx1);
  EXPECT_EQ(PinnedVmoCount(), 2u);

  // Another client cannot free client1's canvas or unpin its PMT.
  EXPECT_STATUS(FreeCanvasOnClient(client2, idx1.value()), ZX_ERR_ACCESS_DENIED);
  EXPECT_EQ(PinnedVmoCount(), 2u);

  // Closing client1 clears its LUT entry to the placeholder page and unpins its PMT automatically.
  ExpectClearLutEntry(idx1.value());
  client1 = {};
  runtime_.RunUntilIdle();
  EXPECT_EQ(PinnedVmoCount(), 1u);
}

}  // namespace

}  //  namespace aml_canvas
