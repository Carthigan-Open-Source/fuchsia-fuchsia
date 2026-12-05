// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "aml-gpu.h"

#include <fidl/fuchsia.hardware.gpu.amlogic/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fake-registers/fake-registers.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/zx/vmo.h>

#include <gtest/gtest.h>
#include <soc/aml-common/aml-registers.h>

#include "s905d2-gpu.h"
#include "src/devices/registers/testing/mock-registers/mock-registers.h"

namespace aml_gpu {

class TestAmlGpu {
 public:
  TestAmlGpu() {
    aml_gpu_.gpu_block_ = &s905d2_gpu_blocks;
    loop_.StartThread();
    hiu_fake_.SetMask<uint32_t>(aml_registers::HHI_MALI_CLK_CNTL_OFFSET,
                                aml_registers::MALI_HIU_CLK_CNTL_MASK);
  }

  ~TestAmlGpu() { loop_.Shutdown(); }

  void InitHiuRegisters() {
    zx::result hiu_client = hiu_fake_.Connect();
    ASSERT_TRUE(hiu_client.is_ok());
    zx::result hiu_registers = registers::Registers::Create(std::move(*hiu_client));
    ASSERT_TRUE(hiu_registers.is_ok());
    aml_gpu_.hiu_registers_ = std::move(*hiu_registers);
  }

  void InitResetRegisters(mock_registers::MockRegisters& reset_mock) {
    auto [client, server] = fidl::Endpoints<fuchsia_hardware_registers::Device>::Create();
    reset_mock.Init(std::move(server));
    zx::result reset_registers = registers::Registers::Create(std::move(client));
    ASSERT_TRUE(reset_registers.is_ok());
    aml_gpu_.reset_registers_ = std::move(*reset_registers);
  }

  void TestSetClkFreq() {
    ASSERT_NO_FATAL_FAILURE(InitHiuRegisters());

    ASSERT_EQ(ZX_OK, aml_gpu_.SetClkFreqSource(1).status_value());
    auto clk_cntl =
        HhiMaliClkCntl::Get(s905d2_gpu_blocks.hhi_clock_cntl_offset)
            .FromValue(hiu_fake_.GetRegister<uint32_t>(aml_registers::HHI_MALI_CLK_CNTL_OFFSET));
    // Mux should be set to 1.
    EXPECT_TRUE(clk_cntl.final_mux_sel());
    EXPECT_EQ(S905D2_FCLK_DIV5, clk_cntl.clk1_sel());
    EXPECT_TRUE(clk_cntl.clk1_en());
    EXPECT_EQ(0u, clk_cntl.clk1_div());
    EXPECT_EQ(CalculateClockMux(true, S905D2_FCLK_DIV5, 1), clk_cntl.clk1_mux());
  }

  void TestInitialClkFreq() {
    zx::vmo vmo;
    constexpr uint32_t kGpuRegisterSize = 1024 * 16;
    ASSERT_EQ(ZX_OK, zx::vmo::create(kGpuRegisterSize, 0, &vmo));
    zx::result<fdf::MmioBuffer> gpu_result =
        fdf::MmioBuffer::Create(0, kGpuRegisterSize, std::move(vmo), ZX_CACHE_POLICY_CACHED);
    ASSERT_TRUE(gpu_result.is_ok());
    aml_gpu_.gpu_buffer_ = std::move(gpu_result.value());
    ASSERT_NO_FATAL_FAILURE(InitHiuRegisters());

    mock_registers::MockRegisters reset_mock(loop_.dispatcher());
    reset_mock.SetMask<uint32_t>(aml_gpu_.gpu_block_->reset0_mask_offset,
                                 aml_registers::MALI_RESET0_MASK);
    reset_mock.SetMask<uint32_t>(aml_gpu_.gpu_block_->reset0_level_offset,
                                 aml_registers::MALI_RESET0_MASK);
    reset_mock.SetMask<uint32_t>(aml_gpu_.gpu_block_->reset2_mask_offset,
                                 aml_registers::MALI_RESET2_MASK);
    reset_mock.SetMask<uint32_t>(aml_gpu_.gpu_block_->reset2_level_offset,
                                 aml_registers::MALI_RESET2_MASK);
    ASSERT_NO_FATAL_FAILURE(InitResetRegisters(reset_mock));
    reset_mock.ExpectWrite<uint32_t>(aml_gpu_.gpu_block_->reset0_mask_offset,
                                     aml_registers::MALI_RESET0_MASK, 0);
    reset_mock.ExpectWrite<uint32_t>(aml_gpu_.gpu_block_->reset0_level_offset,
                                     aml_registers::MALI_RESET0_MASK, 0);
    reset_mock.ExpectWrite<uint32_t>(aml_gpu_.gpu_block_->reset2_mask_offset,
                                     aml_registers::MALI_RESET2_MASK, 0);
    reset_mock.ExpectWrite<uint32_t>(aml_gpu_.gpu_block_->reset2_level_offset,
                                     aml_registers::MALI_RESET2_MASK, 0);
    reset_mock.ExpectWrite<uint32_t>(aml_gpu_.gpu_block_->reset0_level_offset,
                                     aml_registers::MALI_RESET0_MASK,
                                     aml_registers::MALI_RESET0_MASK);
    reset_mock.ExpectWrite<uint32_t>(aml_gpu_.gpu_block_->reset2_level_offset,
                                     aml_registers::MALI_RESET2_MASK,
                                     aml_registers::MALI_RESET2_MASK);
    aml_gpu_.gp0_init_succeeded_ = true;
    ASSERT_EQ(ZX_OK, aml_gpu_.InitClock().status_value());
    auto clk_cntl =
        HhiMaliClkCntl::Get(s905d2_gpu_blocks.hhi_clock_cntl_offset)
            .FromValue(hiu_fake_.GetRegister<uint32_t>(aml_registers::HHI_MALI_CLK_CNTL_OFFSET));
    // Glitch-free mux should stay unchanged.
    EXPECT_FALSE(clk_cntl.final_mux_sel());
    // S905D2 starts at the highest frequency by default.
    EXPECT_EQ(S905D2_GP0, clk_cntl.clk0_sel());
    EXPECT_TRUE(clk_cntl.clk0_en());
    EXPECT_EQ(0u, clk_cntl.clk0_div());
    EXPECT_EQ(CalculateClockMux(true, S905D2_GP0, 1), clk_cntl.clk0_mux());
    EXPECT_EQ(ZX_OK, reset_mock.VerifyAll());
  }

  void TestInitClockMissingGrant() {
    ASSERT_NO_FATAL_FAILURE(InitHiuRegisters());

    mock_registers::MockRegisters reset_mock(loop_.dispatcher());
    reset_mock.SetMask<uint32_t>(aml_gpu_.gpu_block_->reset0_mask_offset,
                                 aml_registers::MALI_RESET0_MASK);
    ASSERT_NO_FATAL_FAILURE(InitResetRegisters(reset_mock));
    reset_mock.ExpectWrite<uint32_t>(aml_gpu_.gpu_block_->reset0_mask_offset,
                                     aml_registers::MALI_RESET0_MASK, 0);

    EXPECT_EQ(ZX_ERR_OUT_OF_RANGE, aml_gpu_.InitClock().status_value());
    EXPECT_EQ(ZX_OK, reset_mock.VerifyAll());
  }

  void TestInitialClkFreqStartsEnabled() {
    // Pre-seed clk0 as enabled on division 1 of FCLK_DIV3, final mux selecting clk0.
    uint32_t initial_val = CalculateClockMux(true, S905D2_FCLK_DIV3, 1);
    hiu_fake_.SetRegister(aml_registers::HHI_MALI_CLK_CNTL_OFFSET, initial_val);
    ASSERT_NO_FATAL_FAILURE(InitHiuRegisters());

    // Initial clock source 1 should switch glitch-free onto clk1.
    ASSERT_EQ(ZX_OK, aml_gpu_.SetInitialClkFreqSource(1).status_value());
    auto clk_cntl =
        HhiMaliClkCntl::Get(s905d2_gpu_blocks.hhi_clock_cntl_offset)
            .FromValue(hiu_fake_.GetRegister<uint32_t>(aml_registers::HHI_MALI_CLK_CNTL_OFFSET));
    // Final mux should now select clk1.
    EXPECT_TRUE(clk_cntl.final_mux_sel());
    EXPECT_EQ(S905D2_FCLK_DIV5, clk_cntl.clk1_sel());
    EXPECT_TRUE(clk_cntl.clk1_en());
    EXPECT_EQ(0u, clk_cntl.clk1_div());
    EXPECT_EQ(CalculateClockMux(true, S905D2_FCLK_DIV5, 1), clk_cntl.clk1_mux());
  }

  void TestHiuWriteError() {
    ASSERT_NO_FATAL_FAILURE(InitHiuRegisters());

    hiu_fake_.InjectNextWriteError(ZX_ERR_IO);
    EXPECT_EQ(ZX_ERR_IO, aml_gpu_.SetClkFreqSource(1).status_value());
  }

  fdf_testing::ScopedGlobalLogger logger_;
  async::Loop loop_{&kAsyncLoopConfigNeverAttachToThread};
  fake_registers::FakeRegisters hiu_fake_{loop_.dispatcher()};
  aml_gpu::AmlGpu aml_gpu_;
};
}  // namespace aml_gpu

namespace {

TEST(AmlGpu, SetClkFreq) { aml_gpu::TestAmlGpu().TestSetClkFreq(); }

TEST(AmlGpu, InitialClkFreq) { aml_gpu::TestAmlGpu().TestInitialClkFreq(); }

TEST(AmlGpu, InitClockMissingGrant) { aml_gpu::TestAmlGpu().TestInitClockMissingGrant(); }

TEST(AmlGpu, InitialClkFreqStartsEnabled) {
  aml_gpu::TestAmlGpu().TestInitialClkFreqStartsEnabled();
}

TEST(AmlGpu, HiuWriteError) { aml_gpu::TestAmlGpu().TestHiuWriteError(); }

}  // namespace
