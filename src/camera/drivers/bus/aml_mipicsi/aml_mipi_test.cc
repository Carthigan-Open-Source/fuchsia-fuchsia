// Copyright 2024 The Fuchsia Authors. All rights reserved.  Use of
// this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/camera/drivers/bus/aml_mipicsi/aml_mipi.h"

#include <lib/async-loop/default.h>
#include <lib/async_patterns/testing/cpp/dispatcher_bound.h>
#include <lib/component/incoming/cpp/service.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/fake-platform-device/cpp/fake-pdev.h>

#include <atomic>
#include <limits>
#include <memory>
#include <unordered_map>

#include <fake-mmio-reg/fake-mmio-reg.h>
#include <zxtest/zxtest.h>

#include "src/camera/drivers/bus/aml_mipicsi/aml_mipi_regs.h"
#include "src/devices/testing/mock-ddk/mock-device.h"

namespace camera::test {

class IncomingNamespace {
 public:
  void Init(fidl::ServerEnd<fuchsia_io::Directory> outgoing_server) {
    fdf_fake::FakePDev::Config pdev_config{.use_fake_bti = true, .use_fake_irq = true};
    pdev_config.mmios[AmlMipiDevice::kCsiPhy0] = fake_mmio_.GetMmioBuffer();
    pdev_config.mmios[AmlMipiDevice::kAphy0] = fake_mmio_.GetMmioBuffer();
    pdev_config.mmios[AmlMipiDevice::kCsiHost0] = fake_mmio_.GetMmioBuffer();
    pdev_config.mmios[AmlMipiDevice::kMipiAdap] = fake_mmio_.GetMmioBuffer();
    pdev_config.mmios[AmlMipiDevice::kHiu] = fake_mmio_.GetMmioBuffer();
    ASSERT_OK(pdev_.SetConfig(std::move(pdev_config)));
    ASSERT_OK(outgoing_.AddService<fuchsia_hardware_platform_device::Service>(
        pdev_.GetInstanceHandler()));
    ASSERT_OK(outgoing_.Serve(std::move(outgoing_server)));
  }

  void TrackRegister(size_t offset) {
    auto state = std::make_shared<RegState>();
    tracked_regs_[offset] = state;
    fake_mmio_[offset].SetReadCallback([state]() { return state->value.load(); });
    fake_mmio_[offset].SetWriteCallback([state](uint64_t val) {
      state->value.store(static_cast<uint32_t>(val));
      state->writes.fetch_add(1);
    });
  }

  uint32_t ReadTrackedRegister(size_t offset) const {
    return tracked_regs_.at(offset)->value.load();
  }

  uint32_t TrackedRegisterWrites(size_t offset) const {
    return tracked_regs_.at(offset)->writes.load();
  }

 private:
  struct RegState {
    std::atomic<uint32_t> value{0};
    std::atomic<uint32_t> writes{0};
  };

  fdf_fake::FakePDev pdev_;
  component::OutgoingDirectory outgoing_{async_get_default_dispatcher()};
  ddk_fake::FakeMmioRegRegion fake_mmio_{sizeof(uint32_t), 0x6000};
  std::unordered_map<size_t, std::shared_ptr<RegState>> tracked_regs_;
};

class AmlMipiTest : public zxtest::Test {
 public:
  void SetUp() override {
    ASSERT_OK(incoming_loop_.StartThread("incoming-namespace"));
    zx::result endpoints = fidl::CreateEndpoints<fuchsia_io::Directory>();
    ASSERT_OK(endpoints);
    incoming_namespace_.SyncCall(&IncomingNamespace::Init, std::move(endpoints->server));
    parent_->AddFidlService(fuchsia_hardware_platform_device::Service::Name,
                            std::move(endpoints->client), "pdev");
    ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher_->async_dispatcher(), [&]() {
      ASSERT_OK(AmlMipiDevice::Bind(nullptr, parent_.get()));
    }));
  }

  void TearDown() override {
    if (parent_->child_count() > 0) {
      auto* child = parent_->GetLatestChild();
      ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher_->async_dispatcher(),
                                         [&]() { child->ReleaseOp(); }));
    }
  }

 protected:
  std::shared_ptr<MockDevice> parent_ = MockDevice::FakeRootParent();
  fdf::UnownedSynchronizedDispatcher driver_dispatcher_ =
      fdf_testing::DriverRuntime::GetInstance()->StartBackgroundDispatcher();

  async::Loop incoming_loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  async_patterns::TestDispatcherBound<IncomingNamespace> incoming_namespace_{
      incoming_loop_.dispatcher(), std::in_place};
};

// Verify that the aml-mipi driver can bind, serve fuchsia.hardware.mipicsi.Service,
// handle Init and DeInit requests, and clean up client channels upon device release.
TEST_F(AmlMipiTest, CanBind) {
  ASSERT_NO_FATAL_FAILURE();
  ASSERT_EQ(1, parent_->child_count());
  auto* child = parent_->GetLatestChild();
  ASSERT_NOT_NULL(child);
  std::string service_path =
      std::string("svc/") +
      component::MakeServiceMemberPath<fuchsia_hardware_mipicsi::Service::Device>(
          component::kDefaultInstance);
  zx::result client_end =
      component::ConnectAt<fuchsia_hardware_mipicsi::Device>(child->outgoing(), service_path);
  ASSERT_OK(client_end);
  fidl::WireSyncClient client(std::move(*client_end));

  fuchsia_hardware_mipicsi::wire::MipiInfo mipi_info = {
      .channel = 0,
      .lanes = 2,
      .ui_value = 1000 / 720,
      .csi_version = 0,
  };
  fuchsia_hardware_mipicsi::wire::MipiAdapInfo dir_adap_info = {
      .resolution = {.x = 1920, .y = 1080},
      .format = fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw10,
      .mode = fuchsia_hardware_mipicsi::wire::MipiModes::kDirMode,
      .path = fuchsia_hardware_mipicsi::wire::MipiPath::kPath0,
  };
  auto init_result = client->Init(mipi_info, dir_adap_info);
  ASSERT_TRUE(init_result.ok());
  ASSERT_TRUE(init_result->is_ok());

  fuchsia_hardware_mipicsi::wire::MipiAdapInfo dol_adap_info = dir_adap_info;
  dol_adap_info.mode = fuchsia_hardware_mipicsi::wire::MipiModes::kDolMode;
  auto dol_result = client->Init(mipi_info, dol_adap_info);
  ASSERT_TRUE(dol_result.ok());
  ASSERT_TRUE(dol_result->is_error());
  ASSERT_EQ(dol_result->error_value(), ZX_ERR_NOT_SUPPORTED);

  auto deinit_result = client->DeInit();
  ASSERT_TRUE(deinit_result.ok());
  ASSERT_TRUE(deinit_result->is_ok());

  ASSERT_OK(fdf::RunOnDispatcherSync(driver_dispatcher_->async_dispatcher(),
                                     [&]() { child->ReleaseOp(); }));
  auto closed_result = client->DeInit();
  ASSERT_FALSE(closed_result.ok());
  ASSERT_EQ(closed_result.status(), ZX_ERR_PEER_CLOSED);
}

TEST_F(AmlMipiTest, InitValidation) {
  ASSERT_NO_FATAL_FAILURE();
  ASSERT_EQ(1, parent_->child_count());
  auto* child = parent_->GetLatestChild();
  ASSERT_NOT_NULL(child);
  std::string service_path =
      std::string("svc/") +
      component::MakeServiceMemberPath<fuchsia_hardware_mipicsi::Service::Device>(
          component::kDefaultInstance);
  zx::result client_end =
      component::ConnectAt<fuchsia_hardware_mipicsi::Device>(child->outgoing(), service_path);
  ASSERT_OK(client_end);
  fidl::WireSyncClient client(std::move(*client_end));

  fuchsia_hardware_mipicsi::wire::MipiAdapInfo adap_info = {
      .resolution = {.x = 1920, .y = 1080},
      .format = fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw10,
      .mode = fuchsia_hardware_mipicsi::wire::MipiModes::kDirMode,
      .path = fuchsia_hardware_mipicsi::wire::MipiPath::kPath0,
  };

  fuchsia_hardware_mipicsi::wire::MipiInfo mipi_info_0_lanes = {
      .channel = 0,
      .lanes = 0,
      .ui_value = 1,
      .csi_version = 0,
  };
  auto result_0_lanes = client->Init(mipi_info_0_lanes, adap_info);
  ASSERT_TRUE(result_0_lanes.ok());
  ASSERT_TRUE(result_0_lanes->is_error());
  ASSERT_EQ(result_0_lanes->error_value(), ZX_ERR_INVALID_ARGS);

  fuchsia_hardware_mipicsi::wire::MipiInfo mipi_info_5_lanes = {
      .channel = 0,
      .lanes = 5,
      .ui_value = 1,
      .csi_version = 0,
  };
  auto result_5_lanes = client->Init(mipi_info_5_lanes, adap_info);
  ASSERT_TRUE(result_5_lanes.ok());
  ASSERT_TRUE(result_5_lanes->is_error());
  ASSERT_EQ(result_5_lanes->error_value(), ZX_ERR_INVALID_ARGS);

  fuchsia_hardware_mipicsi::wire::MipiInfo mipi_info_overflow_ui = {
      .channel = 0,
      .lanes = 2,
      .ui_value = ((UINT32_MAX - 230) / 16) + 1,
      .csi_version = 0,
  };
  auto result_overflow_ui = client->Init(mipi_info_overflow_ui, adap_info);
  ASSERT_TRUE(result_overflow_ui.ok());
  ASSERT_TRUE(result_overflow_ui->is_error());
  ASSERT_EQ(result_overflow_ui->error_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(AmlMipiTest, DdrModeBufferBoundsValidation) {
  ASSERT_EQ(1, parent_->child_count());
  auto* child = parent_->GetLatestChild();
  ASSERT_NOT_NULL(child);
  std::string service_path =
      std::string("svc/") +
      component::MakeServiceMemberPath<fuchsia_hardware_mipicsi::Service::Device>(
          component::kDefaultInstance);
  zx::result client_end =
      component::ConnectAt<fuchsia_hardware_mipicsi::Device>(child->outgoing(), service_path);
  ASSERT_OK(client_end);
  fidl::WireSyncClient client(std::move(*client_end));

  constexpr size_t kStridePixOffset = FRONTEND_BASE + CSI2_DDR_STRIDE_PIX;
  constexpr size_t kRdCntl1Offset = RD_BASE + MIPI_ADAPT_DDR_RD0_CNTL1;
  constexpr size_t kGenCtrl0Offset = FRONTEND_BASE + CSI2_GEN_CTRL0;
  constexpr size_t kPhyClkCntlOffset = HHI_MIPI_CSI_PHY_CLK_CNTL;
  incoming_namespace_.SyncCall(&IncomingNamespace::TrackRegister, kStridePixOffset);
  incoming_namespace_.SyncCall(&IncomingNamespace::TrackRegister, kRdCntl1Offset);
  incoming_namespace_.SyncCall(&IncomingNamespace::TrackRegister, kGenCtrl0Offset);
  incoming_namespace_.SyncCall(&IncomingNamespace::TrackRegister, kPhyClkCntlOffset);

  fuchsia_hardware_mipicsi::wire::MipiInfo mipi_info = {
      .channel = 0,
      .lanes = 4,
      .ui_value = 1,
      .csi_version = 0,
  };

  // PoC from b/524695912: 8151 x 8131 RAW14 requires ~116 MB > 48 MiB.
  fuchsia_hardware_mipicsi::wire::MipiAdapInfo oversized = {
      .resolution = {.x = 8151, .y = 8131},
      .format = fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw14,
      .mode = fuchsia_hardware_mipicsi::wire::MipiModes::kDdrMode,
      .path = fuchsia_hardware_mipicsi::wire::MipiPath::kPath0,
  };
  auto res_oversized = client->Init(mipi_info, oversized);
  ASSERT_TRUE(res_oversized.ok());
  ASSERT_TRUE(res_oversized->is_error());
  EXPECT_EQ(res_oversized->error_value(), ZX_ERR_OUT_OF_RANGE);

  // Exact boundary + 1 row: ceil(8151 * 14 / 128) = 892 blocks = 14272 bytes/row.
  // 14272 * 3527 = 50,337,344 > 48 MiB (50,331,648).
  fuchsia_hardware_mipicsi::wire::MipiAdapInfo one_row_over = oversized;
  one_row_over.resolution.y = 3527;
  auto res_one_row_over = client->Init(mipi_info, one_row_over);
  ASSERT_TRUE(res_one_row_over.ok());
  ASSERT_TRUE(res_one_row_over->is_error());
  EXPECT_EQ(res_one_row_over->error_value(), ZX_ERR_OUT_OF_RANGE);

  // Rejected calls must not touch pre-adapter clock/PHY registers or adapter registers.
  EXPECT_EQ(0u, incoming_namespace_.SyncCall(&IncomingNamespace::TrackedRegisterWrites,
                                             kPhyClkCntlOffset));
  EXPECT_EQ(
      0u, incoming_namespace_.SyncCall(&IncomingNamespace::TrackedRegisterWrites, kGenCtrl0Offset));
  EXPECT_EQ(0u, incoming_namespace_.SyncCall(&IncomingNamespace::TrackedRegisterWrites,
                                             kStridePixOffset));

  // Exact boundary that fits: 14272 * 3526 = 50,323,072 <= 48 MiB.
  fuchsia_hardware_mipicsi::wire::MipiAdapInfo exact_fit = oversized;
  exact_fit.resolution.y = 3526;
  auto res_exact_fit = client->Init(mipi_info, exact_fit);
  ASSERT_TRUE(res_exact_fit.ok());
  ASSERT_TRUE(res_exact_fit->is_ok());

  EXPECT_GT(
      incoming_namespace_.SyncCall(&IncomingNamespace::TrackedRegisterWrites, kPhyClkCntlOffset),
      0u);
  const uint32_t stride_reg =
      incoming_namespace_.SyncCall(&IncomingNamespace::ReadTrackedRegister, kStridePixOffset);
  EXPECT_EQ(892u << 4, stride_reg);
  const uint32_t rd_cntl1 =
      incoming_namespace_.SyncCall(&IncomingNamespace::ReadTrackedRegister, kRdCntl1Offset);
  EXPECT_EQ(3526u, (rd_cntl1 >> 16) & 0x1fff);
  EXPECT_EQ(892u, rd_cntl1 & 0x3ff);

  // Repeated kDdrMode Init() without DeInit() stops/resets DMA, reuses the pinned buffer,
  // skips spawning a duplicate IRQ thread, and reprograms registers cleanly.
  // 1280 x 720 RAW12: ceil(1280 * 12 / 128) = 120 blocks.
  fuchsia_hardware_mipicsi::wire::MipiAdapInfo reinit_ddr = exact_fit;
  reinit_ddr.resolution = {.x = 1280, .y = 720};
  reinit_ddr.format = fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw12;
  auto res_reinit = client->Init(mipi_info, reinit_ddr);
  ASSERT_TRUE(res_reinit.ok());
  ASSERT_TRUE(res_reinit->is_ok());

  EXPECT_EQ(120u << 4, incoming_namespace_.SyncCall(&IncomingNamespace::ReadTrackedRegister,
                                                    kStridePixOffset));
  const uint32_t reinit_rd_cntl1 =
      incoming_namespace_.SyncCall(&IncomingNamespace::ReadTrackedRegister, kRdCntl1Offset);
  EXPECT_EQ(720u, (reinit_rd_cntl1 >> 16) & 0x1fff);
  EXPECT_EQ(120u, reinit_rd_cntl1 & 0x3ff);
}

TEST_F(AmlMipiTest, ResolutionAndHardwareLimitsValidation) {
  ASSERT_EQ(1, parent_->child_count());
  auto* child = parent_->GetLatestChild();
  ASSERT_NOT_NULL(child);
  std::string service_path =
      std::string("svc/") +
      component::MakeServiceMemberPath<fuchsia_hardware_mipicsi::Service::Device>(
          component::kDefaultInstance);
  zx::result client_end =
      component::ConnectAt<fuchsia_hardware_mipicsi::Device>(child->outgoing(), service_path);
  ASSERT_OK(client_end);
  fidl::WireSyncClient client(std::move(*client_end));

  constexpr size_t kStridePixOffset = FRONTEND_BASE + CSI2_DDR_STRIDE_PIX;
  constexpr size_t kRdCntl1Offset = RD_BASE + MIPI_ADAPT_DDR_RD0_CNTL1;
  incoming_namespace_.SyncCall(&IncomingNamespace::TrackRegister, kStridePixOffset);
  incoming_namespace_.SyncCall(&IncomingNamespace::TrackRegister, kRdCntl1Offset);

  fuchsia_hardware_mipicsi::wire::MipiInfo mipi_info = {
      .channel = 0,
      .lanes = 2,
      .ui_value = 1,
      .csi_version = 0,
  };
  fuchsia_hardware_mipicsi::wire::MipiAdapInfo base = {
      .resolution = {.x = 2200, .y = 2720},
      .format = fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw10,
      .mode = fuchsia_hardware_mipicsi::wire::MipiModes::kDirMode,
      .path = fuchsia_hardware_mipicsi::wire::MipiPath::kPath0,
  };

  // Non-finite, negative, zero, and sub-pixel floats must return ZX_ERR_INVALID_ARGS, not crash.
  const float bad_floats[] = {
      std::numeric_limits<float>::quiet_NaN(),
      std::numeric_limits<float>::infinity(),
      -std::numeric_limits<float>::infinity(),
      -1.0f,
      0.0f,
      0.5f,
  };
  for (float bad : bad_floats) {
    auto bad_x = base;
    bad_x.resolution.x = bad;
    auto rx = client->Init(mipi_info, bad_x);
    ASSERT_TRUE(rx.ok());
    ASSERT_TRUE(rx->is_error());
    EXPECT_EQ(rx->error_value(), ZX_ERR_INVALID_ARGS);

    auto bad_y = base;
    bad_y.resolution.y = bad;
    auto ry = client->Init(mipi_info, bad_y);
    ASSERT_TRUE(ry.ok());
    ASSERT_TRUE(ry->is_error());
    EXPECT_EQ(ry->error_value(), ZX_ERR_INVALID_ARGS);
  }

  // Exceeding 13-bit alignment register bounds (width + 40 > 8191 or height + 60 > 8191).
  auto too_wide = base;
  too_wide.resolution.x = 8152;
  auto res_too_wide = client->Init(mipi_info, too_wide);
  ASSERT_TRUE(res_too_wide.ok());
  ASSERT_TRUE(res_too_wide->is_error());
  EXPECT_EQ(res_too_wide->error_value(), ZX_ERR_OUT_OF_RANGE);

  auto too_tall = base;
  too_tall.resolution.y = 8132;
  auto res_too_tall = client->Init(mipi_info, too_tall);
  ASSERT_TRUE(res_too_tall.ok());
  ASSERT_TRUE(res_too_tall->is_error());
  EXPECT_EQ(res_too_tall->error_value(), ZX_ERR_OUT_OF_RANGE);

  // Sherlock IMX227 mode (2200 x 2720 RAW10 DIR_MODE): ceil(2200 * 10 / 128) = 172 blocks.
  auto res_base = client->Init(mipi_info, base);
  ASSERT_TRUE(res_base.ok());
  ASSERT_TRUE(res_base->is_ok());
  EXPECT_EQ(172u << 4, incoming_namespace_.SyncCall(&IncomingNamespace::ReadTrackedRegister,
                                                    kStridePixOffset));
  EXPECT_EQ(172u,
            incoming_namespace_.SyncCall(&IncomingNamespace::ReadTrackedRegister, kRdCntl1Offset) &
                0x3ff);

  // Max alignment limits in DIR_MODE (8151 x 8131 RAW14) succeed since no DDR buffer is used.
  auto max_dir = base;
  max_dir.format = fuchsia_hardware_mipicsi::wire::MipiImageFormat::kAmRaw14;
  max_dir.resolution = {.x = 8151, .y = 8131};
  auto res_max_dir = client->Init(mipi_info, max_dir);
  ASSERT_TRUE(res_max_dir.ok());
  ASSERT_TRUE(res_max_dir->is_ok());
}

}  // namespace camera::test
