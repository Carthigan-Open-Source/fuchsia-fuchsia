// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fit/defer.h>
#include <lib/inspect/cpp/reader.h>

#include <atomic>
#include <format>
#include <memory>
#include <string>

#include <gtest/gtest.h>

#include "src/devices/usb/drivers/dwc3/dwc3-regs.h"
#include "src/devices/usb/drivers/dwc3/dwc3-test-fixture.h"
#include "src/devices/usb/drivers/dwc3/dwc3.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace dwc3 {

class Dwc3CommandsTest : public TestFixture<true> {
 protected:
  void SetUp() override {
    TestFixture<true>::SetUp();
    dut_.RunInDriverContext([](Dwc3& drv) { Dwc3TestHelper::SetPowerOn(drv, true); });
  }

  std::atomic<uint32_t> depcmd_val_{0};
  std::atomic<uint32_t> last_depcmd_raw_{0};
  std::atomic<uint32_t> depcfg0_val_{0};
  std::atomic<uint32_t> depcfg1_val_{0};
  std::atomic<uint32_t> depcmdpar0_val_{0};
  std::atomic<uint32_t> depcmdpar1_val_{0};
  std::atomic<bool> cmd_written_{false};
  std::atomic<uint32_t> command_param_{0xFFFFFFFFu};

  void MockDepCmd(uint8_t ep_num, std::atomic<bool>* out_written = nullptr, bool timeout = false,
                  std::atomic<uint32_t>* out_command_param = nullptr) {
    dut_.RunInEnvironmentTypeContext(
        [this, ep_num, out_written, timeout, out_command_param](Environment& env) {
          auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
          depcmd.SetReadCallback([this]() -> uint32_t { return depcmd_val_.load(); });
          depcmd.SetWriteCallback(
              [this, out_written, timeout, out_command_param, ep_num](uint64_t val_raw) {
                uint32_t val = static_cast<uint32_t>(val_raw);
                if (out_written) {
                  out_written->store(true, std::memory_order_relaxed);
                }
                last_depcmd_raw_.store(val, std::memory_order_relaxed);
                depcmd_val_.store(timeout ? val : (val & ~(1 << 10)));
                if (out_command_param) {
                  out_command_param->store(DEPCMD::Get(ep_num).FromValue(val).COMMANDPARAM(),
                                           std::memory_order_relaxed);
                }
              });
        });
  }

  struct DepCmdHelper {
    const char* name;
    // Invokes the helper and returns its zx_status_t (bool helpers map true -> ZX_OK and
    // false -> ZX_ERR_BAD_STATE).
    zx_status_t (*invoke)(Dwc3&, Endpoint&);
  };

  static constexpr DepCmdHelper kAllDepCmdHelpers[] = {
      {"CmdStartNewConfig",
       [](Dwc3& drv, Endpoint& ep) { return Dwc3TestHelper::CmdStartNewConfig(drv, ep, 2); }},
      {"CmdEpSetConfig",
       [](Dwc3& drv, Endpoint& ep) { return Dwc3TestHelper::CmdEpSetConfig(drv, ep, false); }},
      {"CmdEpTransferConfig",
       [](Dwc3& drv, Endpoint& ep) { return Dwc3TestHelper::CmdEpTransferConfig(drv, ep); }},
      {"CmdEpStartTransfer",
       [](Dwc3& drv, Endpoint& ep) { return Dwc3TestHelper::CmdEpStartTransfer(drv, ep, 0x1000); }},
      {"CmdEpUpdateTransfer",
       [](Dwc3& drv, Endpoint& ep) {
         return Dwc3TestHelper::CmdEpUpdateTransfer(drv, ep) ? ZX_OK : ZX_ERR_BAD_STATE;
       }},
      {"CmdEpEndTransfer",
       [](Dwc3& drv, Endpoint& ep) {
         return Dwc3TestHelper::CmdEpEndTransfer(drv, ep, /*cmd_ioc=*/true) ? ZX_OK
                                                                            : ZX_ERR_BAD_STATE;
       }},
      {"CmdEpSetStall",
       [](Dwc3& drv, Endpoint& ep) { return Dwc3TestHelper::CmdEpSetStall(drv, ep); }},
      {"CmdEpClearStall",
       [](Dwc3& drv, Endpoint& ep) { return Dwc3TestHelper::CmdEpClearStall(drv, ep); }},
  };
};

TEST_F(Dwc3CommandsTest, CmdEpSetConfig) {
  MockDepCmd(2);

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto& depcfg0 = env.reg_region()[DEPCFG_DEPCMDPAR0::Get(2).addr()];
    auto& depcfg1 = env.reg_region()[DEPCFG_DEPCMDPAR1::Get(2).addr()];

    depcfg0.SetWriteCallback([this](uint64_t val_raw) {
      uint32_t val = static_cast<uint32_t>(val_raw);
      depcfg0_val_.store(val);
    });
    depcfg1.SetWriteCallback([this](uint64_t val_raw) {
      uint32_t val = static_cast<uint32_t>(val_raw);
      depcfg1_val_.store(val);
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;
    ep.type = fdescriptor::EndpointType::kBulk;
    ep.max_packet_size = 512;
    ep.interval = 0;

    Dwc3TestHelper::CmdEpSetConfig(drv, ep, false);
  });

  // Verify register writes
  auto expected_par0 = DEPCFG_DEPCMDPAR0::Get(2)
                           .FromValue(0)
                           .set_FIFO_NUM(0)
                           .set_MAX_PACKET_SIZE(512)
                           .set_EP_TYPE(2)
                           .set_ACTION(DEPCFG_DEPCMDPAR0::ACTION_INITIALIZE)
                           .reg_value();
  auto expected_par1 = DEPCFG_DEPCMDPAR1::Get(2)
                           .FromValue(0)
                           .set_EP_NUMBER(2)
                           .set_INTERVAL(0)
                           .set_XFER_NOT_READY_EN(1)
                           .set_XFER_COMPLETE_EN(1)
                           .set_XFER_IN_PROGRESS_EN(1)
                           .set_INTR_NUM(0)
                           .reg_value();
  EXPECT_EQ(depcfg0_val_.load(), expected_par0);
  EXPECT_EQ(depcfg1_val_.load(), expected_par1);
}

TEST_F(Dwc3CommandsTest, CmdEpSetConfigInterval) {
  MockDepCmd(2);

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto& depcfg1 = env.reg_region()[DEPCFG_DEPCMDPAR1::Get(2).addr()];
    depcfg1.SetWriteCallback(
        [this](uint64_t val_raw) { depcfg1_val_.store(static_cast<uint32_t>(val_raw)); });
  });

  struct IntervalCase {
    fdescriptor::UsbSpeed speed;
    fdescriptor::EndpointType type;
    uint16_t max_packet_size;
    uint8_t interval;
    uint32_t expected_interval_m1;
  };
  constexpr IntervalCase kCases[] = {
      // High-Speed / SuperSpeed interrupt: 1-based exponent, so bInterval_m1 = bInterval - 1.
      // bInterval = 0 must not underflow, and bInterval >= 15 (2^14+ microframes) exceeds the
      // 14-bit microframe counter and clamps to 13.
      {fdescriptor::UsbSpeed::kSuper, fdescriptor::EndpointType::kInterrupt, 512, 0, 0},
      {fdescriptor::UsbSpeed::kSuper, fdescriptor::EndpointType::kInterrupt, 512, 1, 0},
      {fdescriptor::UsbSpeed::kHigh, fdescriptor::EndpointType::kInterrupt, 512, 4, 3},
      {fdescriptor::UsbSpeed::kSuper, fdescriptor::EndpointType::kInterrupt, 512, 14, 13},
      {fdescriptor::UsbSpeed::kSuper, fdescriptor::EndpointType::kInterrupt, 512, 15, 13},
      {fdescriptor::UsbSpeed::kSuper, fdescriptor::EndpointType::kInterrupt, 512, 16, 13},
      {fdescriptor::UsbSpeed::kSuper, fdescriptor::EndpointType::kInterrupt, 512, 255, 13},

      // Full-Speed / Low-Speed interrupt: linear 1 ms frame count, so bInterval_m1 =
      // floor(log2(bInterval)), e.g. 10 -> 3 (8 frames) and 255 -> 7 (128 frames).
      {fdescriptor::UsbSpeed::kFull, fdescriptor::EndpointType::kInterrupt, 64, 0, 0},
      {fdescriptor::UsbSpeed::kFull, fdescriptor::EndpointType::kInterrupt, 64, 1, 0},
      {fdescriptor::UsbSpeed::kFull, fdescriptor::EndpointType::kInterrupt, 64, 10, 3},
      {fdescriptor::UsbSpeed::kFull, fdescriptor::EndpointType::kInterrupt, 64, 255, 7},
      {fdescriptor::UsbSpeed::kLow, fdescriptor::EndpointType::kInterrupt, 8, 255, 7},

      // Isochronous: 1-based exponent at every speed, clamped to 13.
      {fdescriptor::UsbSpeed::kHigh, fdescriptor::EndpointType::kIsochronous, 1024, 0, 0},
      {fdescriptor::UsbSpeed::kHigh, fdescriptor::EndpointType::kIsochronous, 1024, 1, 0},
      {fdescriptor::UsbSpeed::kFull, fdescriptor::EndpointType::kIsochronous, 1023, 4, 3},
      {fdescriptor::UsbSpeed::kSuper, fdescriptor::EndpointType::kIsochronous, 1024, 14, 13},
      {fdescriptor::UsbSpeed::kSuper, fdescriptor::EndpointType::kIsochronous, 1024, 16, 13},
      {fdescriptor::UsbSpeed::kSuper, fdescriptor::EndpointType::kIsochronous, 1024, 255, 13},

      // Bulk with a non-zero bInterval (e.g. a High-Speed NAK rate) must still program 0.
      {fdescriptor::UsbSpeed::kHigh, fdescriptor::EndpointType::kBulk, 512, 4, 0},
      {fdescriptor::UsbSpeed::kHigh, fdescriptor::EndpointType::kBulk, 512, 255, 0},
  };

  for (const IntervalCase& test_case : kCases) {
    SCOPED_TRACE(testing::Message() << "speed=" << fidl::ToUnderlying(test_case.speed)
                                    << " type=" << +fidl::ToUnderlying(test_case.type)
                                    << " bInterval=" << +test_case.interval);
    depcfg1_val_.store(0xFFFFFFFFu);
    dut_.RunInDriverContext([&](Dwc3& drv) {
      Dwc3TestHelper::SetConnectionSpeed(drv, test_case.speed);
      auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
      ASSERT_NE(uep, nullptr);
      auto& ep = uep->ep;
      ep.type = test_case.type;
      ep.max_packet_size = test_case.max_packet_size;
      ep.interval = test_case.interval;
      Dwc3TestHelper::CmdEpSetConfig(drv, ep, false);
    });
    const auto depcfg1 = DEPCFG_DEPCMDPAR1::Get(2).FromValue(depcfg1_val_.load());
    EXPECT_EQ(depcfg1.INTERVAL(), test_case.expected_interval_m1);
    if (test_case.type == fdescriptor::EndpointType::kInterrupt) {
      EXPECT_EQ(depcfg1.XFER_IN_PROGRESS_EN(), 0u);
    }
  }
}

TEST_F(Dwc3CommandsTest, CmdEpStartTransfer) {
  MockDepCmd(2);

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto& depcmdpar0 = env.reg_region()[DEPCMDPAR0::Get(2).addr()];
    auto& depcmdpar1 = env.reg_region()[DEPCMDPAR1::Get(2).addr()];

    depcmdpar0.SetWriteCallback([this](uint64_t val_raw) {
      uint32_t val = static_cast<uint32_t>(val_raw);
      depcmdpar0_val_.store(val);
    });
    depcmdpar1.SetWriteCallback([this](uint64_t val_raw) {
      uint32_t val = static_cast<uint32_t>(val_raw);
      depcmdpar1_val_.store(val);
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;

    // Use a specific address to verify splitting.
    uint64_t phys_addr = 0x1234567890ABCDEF;
    Dwc3TestHelper::CmdEpStartTransfer(drv, ep, phys_addr);
  });

  // Per the Synopsys DWC3 Databook specification for the StartTransfer command,
  // the 64-bit TRB address must be mapped as follows:
  // - DEPCMDPAR0 (offset 0x08) receives the High Address (bits 63:32)
  // - DEPCMDPAR1 (offset 0x04) receives the Low Address (bits 31:0)
  // This matches little-endian layout where the lower 32-bits sit at the lower offset.
  // 0x1234567890ABCDEF -> High Address: 0x12345678, Low Address: 0x90ABCDEF
  EXPECT_EQ(depcmdpar0_val_.load(), 0x12345678u);
  EXPECT_EQ(depcmdpar1_val_.load(), 0x90ABCDEFu);
}

TEST_F(Dwc3CommandsTest, CmdEpEndTransfer) {
  MockDepCmd(2, &cmd_written_);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;
    ep.rsrc_id = 1;  // Valid resource ID

    EXPECT_TRUE(Dwc3TestHelper::CmdEpEndTransfer(drv, ep));
  });

  ASSERT_TRUE(cmd_written_.load());
  const auto cmd = DEPCMD::Get(2).FromValue(last_depcmd_raw_.load());
  EXPECT_EQ(cmd.CMDTYP(), DEPCMD::DEPENDXFER);
  EXPECT_EQ(cmd.COMMANDPARAM(), 1u);
  EXPECT_EQ(cmd.CMDACT(), 1u);
  EXPECT_EQ(cmd.CMDIOC(), 1u);
  EXPECT_EQ(cmd.HIPRI_FORCERM(), 1u);
}

TEST_F(Dwc3CommandsTest, UserEpResetGuardsInvalidRsrc) {
  MockDepCmd(2, &cmd_written_);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;
    ep.transfer_state = Dwc3TestHelper::TransferState::kStartingSingle;
    ep.rsrc_id = 0xFFFFFFFFu;  // kInvalidResourceId

    Dwc3TestHelper::SetPowerOn(drv, true);
    Dwc3TestHelper::SetControllerStarted(drv, true);
    Dwc3TestHelper::UserEpReset(drv, *uep);
  });

  // Should NOT write to register if resource ID is invalid.
  EXPECT_FALSE(cmd_written_.load());
}

TEST_F(Dwc3CommandsTest, CmdEpEndTransferNoIoc) {
  auto depcmd_written_val = std::make_shared<std::atomic<uint32_t>>(0);
  dut_.RunInEnvironmentTypeContext([this, depcmd_written_val](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(2).addr()];
    depcmd.SetReadCallback([this]() -> uint32_t { return depcmd_val_.load(); });
    depcmd.SetWriteCallback([this, depcmd_written_val](uint64_t val_raw) {
      uint32_t val = static_cast<uint32_t>(val_raw);
      cmd_written_.store(true, std::memory_order_relaxed);
      depcmd_written_val->store(val, std::memory_order_relaxed);
      depcmd_val_.store(val & ~(1 << 10));
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;
    ep.rsrc_id = 3;

    Dwc3TestHelper::SetPowerOn(drv, true);
    EXPECT_TRUE(Dwc3TestHelper::CmdEpEndTransfer(drv, ep, /*cmd_ioc=*/false));
  });

  ASSERT_TRUE(cmd_written_.load());
  const auto cmd = DEPCMD::Get(2).FromValue(depcmd_written_val->load());
  EXPECT_EQ(cmd.CMDTYP(), DEPCMD::DEPENDXFER);
  EXPECT_EQ(cmd.COMMANDPARAM(), 3u);
  EXPECT_EQ(cmd.CMDIOC(), 0u);
  EXPECT_EQ(cmd.HIPRI_FORCERM(), 1u);
}

// Update Transfer is issued as an acknowledged command without parameters and polled until the
// controller clears CMDACT.
TEST_F(Dwc3CommandsTest, CmdEpUpdateTransfer) {
  constexpr uint32_t kCmdActBusyReads = 3;
  auto depcmd_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto busy_reads_remaining = std::make_shared<std::atomic<uint32_t>>(0);
  auto reads_after_write = std::make_shared<std::atomic<uint32_t>>(0);
  auto par_writes = std::make_shared<std::atomic<uint32_t>>(0);

  dut_.RunInEnvironmentTypeContext([this, depcmd_writes, busy_reads_remaining, reads_after_write,
                                    par_writes](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(2).addr()];
    depcmd.SetReadCallback([depcmd_writes, busy_reads_remaining, reads_after_write]() -> uint32_t {
      if (depcmd_writes->load() > 0) {
        reads_after_write->fetch_add(1);
      }
      if (busy_reads_remaining->load() > 0) {
        busy_reads_remaining->fetch_sub(1);
        return DEPCMD::Get(2).FromValue(0).set_CMDACT(1).reg_value();
      }
      return 0;
    });
    depcmd.SetWriteCallback([this, depcmd_writes, busy_reads_remaining](uint64_t val_raw) {
      const uint32_t val = static_cast<uint32_t>(val_raw);
      last_depcmd_raw_.store(val);
      depcmd_writes->fetch_add(1);
      busy_reads_remaining->store(DEPCMD::Get(2).FromValue(val).CMDACT() ? kCmdActBusyReads : 0);
    });

    for (uint32_t addr :
         {DEPCMDPAR0::Get(2).addr(), DEPCMDPAR1::Get(2).addr(), DEPCMDPAR2::Get(2).addr()}) {
      env.reg_region()[addr].SetWriteCallback([par_writes](uint64_t) { par_writes->fetch_add(1); });
    }
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    uep->ep.rsrc_id = 5;
    EXPECT_TRUE(Dwc3TestHelper::CmdEpUpdateTransfer(drv, uep->ep));
  });

  ASSERT_EQ(depcmd_writes->load(), 1u);
  const auto cmd = DEPCMD::Get(2).FromValue(last_depcmd_raw_.load());
  EXPECT_EQ(cmd.CMDTYP(), DEPCMD::DEPUPDXFER);
  EXPECT_EQ(cmd.CMDACT(), 1u);
  EXPECT_EQ(cmd.CMDIOC(), 0u);
  EXPECT_EQ(cmd.COMMANDPARAM(), 5u);
  EXPECT_EQ(par_writes->load(), 0u);
  // Polled DEPCMD until CMDACT cleared.
  EXPECT_EQ(busy_reads_remaining->load(), 0u);
  EXPECT_GT(reads_after_write->load(), kCmdActBusyReads);
}

// With CMDIOC=0 there is no command complete event, so a rejection is only visible in
// DEPCMD.CMDSTATUS once CMDACT clears.
TEST_F(Dwc3CommandsTest, CmdEpUpdateTransferRejected) {
  constexpr uint32_t kNoResource = 1;
  dut_.RunInEnvironmentTypeContext([this](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(2).addr()];
    depcmd.SetReadCallback([this]() -> uint32_t { return depcmd_val_.load(); });
    depcmd.SetWriteCallback([this](uint64_t val_raw) {
      cmd_written_.store(true);
      depcmd_val_.store(DEPCMD::Get(2)
                            .FromValue(static_cast<uint32_t>(val_raw))
                            .set_CMDACT(0)
                            .set_CMDSTATUS(kNoResource)
                            .reg_value());
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    uep->ep.rsrc_id = 5;
    EXPECT_FALSE(Dwc3TestHelper::CmdEpUpdateTransfer(drv, uep->ep));
  });

  EXPECT_TRUE(cmd_written_.load());
}

TEST_F(Dwc3CommandsTest, CmdEpUpdateTransferTimeout) {
  MockDepCmd(2, &cmd_written_, /*timeout=*/true);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    uep->ep.rsrc_id = 5;
    const uint64_t timeouts_before = Dwc3TestHelper::GetCmdActTimeouts(drv);
    EXPECT_FALSE(Dwc3TestHelper::CmdEpUpdateTransfer(drv, uep->ep));
    EXPECT_EQ(Dwc3TestHelper::GetCmdActTimeouts(drv), timeouts_before + 1);
  });

  EXPECT_TRUE(cmd_written_.load());
}

TEST_F(Dwc3CommandsTest, CmdEpSetStall) {
  MockDepCmd(2, &cmd_written_);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;

    EXPECT_EQ(Dwc3TestHelper::CmdEpSetStall(drv, ep), ZX_OK);
  });

  ASSERT_TRUE(cmd_written_.load());
  const auto cmd = DEPCMD::Get(2).FromValue(last_depcmd_raw_.load());
  EXPECT_EQ(cmd.CMDTYP(), DEPCMD::DEPSSTALL);
  EXPECT_EQ(cmd.CMDACT(), 1u);
  EXPECT_EQ(cmd.CMDIOC(), 0u);
}

TEST_F(Dwc3CommandsTest, CmdEpClearStall) {
  MockDepCmd(2, &cmd_written_);
  MockDepCmd(3);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* out_uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    auto* in_uep = Dwc3TestHelper::GetUserEndpoint(drv, 3);
    ASSERT_NE(out_uep, nullptr);
    ASSERT_NE(in_uep, nullptr);

    // Default test fixture core version is DWC_usb3 1.60a (< 2.60a), where DEPCMD.CLEARPENDIN is
    // reserved and must remain 0 even on SuperSpeed+ IN endpoints.
    EXPECT_FALSE(drv.supports_clear_pend_in());
    Dwc3TestHelper::SetConnectionSpeed(drv, fdescriptor::UsbSpeed::kSuper);
    EXPECT_EQ(Dwc3TestHelper::CmdEpClearStall(drv, in_uep->ep), ZX_OK);
    EXPECT_EQ(DEPCMD::Get(3).FromValue(last_depcmd_raw_.load()).CLEARPENDIN(), 0u);

    Dwc3TestHelper::SetConnectionSpeed(drv, fdescriptor::UsbSpeed::kEnhancedSuper);
    EXPECT_EQ(Dwc3TestHelper::CmdEpClearStall(drv, in_uep->ep), ZX_OK);
    EXPECT_EQ(DEPCMD::Get(3).FromValue(last_depcmd_raw_.load()).CLEARPENDIN(), 0u);

    // On DWC_usb3 >= 2.60a and DWC_usb31, CLEARPENDIN is set on SuperSpeed+ IN endpoints only.
    Dwc3TestHelper::SetSupportsClearPendIn(drv, true);
    Dwc3TestHelper::SetConnectionSpeed(drv, fdescriptor::UsbSpeed::kSuper);
    EXPECT_EQ(Dwc3TestHelper::CmdEpClearStall(drv, in_uep->ep), ZX_OK);
    const auto ss_in_cmd = DEPCMD::Get(3).FromValue(last_depcmd_raw_.load());
    EXPECT_EQ(ss_in_cmd.CMDTYP(), DEPCMD::DEPCSTALL);
    EXPECT_EQ(ss_in_cmd.CMDACT(), 1u);
    EXPECT_EQ(ss_in_cmd.CMDIOC(), 0u);
    EXPECT_EQ(ss_in_cmd.CLEARPENDIN(), 1u);

    EXPECT_EQ(Dwc3TestHelper::CmdEpClearStall(drv, out_uep->ep), ZX_OK);
    const auto ss_out_cmd = DEPCMD::Get(2).FromValue(last_depcmd_raw_.load());
    EXPECT_EQ(ss_out_cmd.CMDTYP(), DEPCMD::DEPCSTALL);
    EXPECT_EQ(ss_out_cmd.CMDACT(), 1u);
    EXPECT_EQ(ss_out_cmd.CMDIOC(), 0u);
    EXPECT_EQ(ss_out_cmd.CLEARPENDIN(), 0u);

    Dwc3TestHelper::SetConnectionSpeed(drv, fdescriptor::UsbSpeed::kEnhancedSuper);
    EXPECT_EQ(Dwc3TestHelper::CmdEpClearStall(drv, in_uep->ep), ZX_OK);
    EXPECT_EQ(DEPCMD::Get(3).FromValue(last_depcmd_raw_.load()).CLEARPENDIN(), 1u);

    EXPECT_EQ(Dwc3TestHelper::CmdEpClearStall(drv, out_uep->ep), ZX_OK);
    EXPECT_EQ(DEPCMD::Get(2).FromValue(last_depcmd_raw_.load()).CLEARPENDIN(), 0u);

    Dwc3TestHelper::SetConnectionSpeed(drv, fdescriptor::UsbSpeed::kHigh);
    EXPECT_EQ(Dwc3TestHelper::CmdEpClearStall(drv, in_uep->ep), ZX_OK);
    EXPECT_EQ(DEPCMD::Get(3).FromValue(last_depcmd_raw_.load()).CLEARPENDIN(), 0u);
  });

  EXPECT_TRUE(cmd_written_.load());
}

TEST_F(Dwc3CommandsTest, CmdStartNewConfig) {
  MockDepCmd(2, &cmd_written_, false, &command_param_);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;

    Dwc3TestHelper::CmdStartNewConfig(drv, ep, 2);
  });

  EXPECT_TRUE(cmd_written_.load());
  EXPECT_EQ(command_param_.load(), 2u);
}

TEST_F(Dwc3CommandsTest, CmdEpTransferConfig) {
  MockDepCmd(2, &cmd_written_);

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto& depcmdpar0 = env.reg_region()[DEPCMDPAR0::Get(2).addr()];

    depcmdpar0.SetWriteCallback([this](uint64_t val_raw) {
      uint32_t val = static_cast<uint32_t>(val_raw);
      depcmdpar0_val_.store(val);
    });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;

    Dwc3TestHelper::CmdEpTransferConfig(drv, ep);
  });

  EXPECT_TRUE(cmd_written_.load());
  EXPECT_EQ(depcmdpar0_val_.load(), 1u);
}

TEST_F(Dwc3CommandsTest, WaitForCmdActTimeout) {
  MockDepCmd(2, &cmd_written_, true);

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;

    // This should trigger the timeout and log a warning, but not hang.
    Dwc3TestHelper::CmdEpTransferConfig(drv, ep);
  });

  EXPECT_TRUE(cmd_written_.load());
}

TEST_F(Dwc3CommandsTest, WaitForCmdActReportsCmdStatusErrors) {
  auto mock_cmd_status = std::make_shared<std::atomic<uint32_t>>(0);
  auto mock_timeout = std::make_shared<std::atomic<bool>>(false);
  auto depcmd_val = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_depcmd2 = DeferClearDepcmdCallbacks(2);

  dut_.RunInEnvironmentTypeContext([mock_cmd_status, mock_timeout, depcmd_val](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(2).addr()];
    depcmd.SetReadCallback([depcmd_val]() -> uint32_t { return depcmd_val->load(); });
    depcmd.SetWriteCallback([mock_cmd_status, mock_timeout, depcmd_val](uint64_t val_raw) {
      auto reg = DEPCMD::Get(2).FromValue(static_cast<uint32_t>(val_raw));
      if (mock_timeout->load()) {
        reg.set_CMDACT(1);
      } else {
        reg.set_CMDACT(0).set_CMDSTATUS(mock_cmd_status->load());
      }
      depcmd_val->store(reg.reg_value());
    });
  });

  struct StatusCase {
    const char* name;
    bool timeout;
    uint32_t cmd_status;
    zx_status_t expected_status;
    bool expects_failure_increment;
    bool expects_timeout_increment;
  };
  constexpr StatusCase kCases[] = {
      {"Success", false, 0, ZX_OK, false, false},
      {"NoTransferResource", false, 1, ZX_ERR_NO_RESOURCES, true, false},
      {"BusExpiry", false, 2, ZX_ERR_SHOULD_WAIT, true, false},
      {"OtherError", false, 3, ZX_ERR_IO, true, false},
      {"CmdActTimeout", true, 0, ZX_ERR_TIMED_OUT, true, true},
  };

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;
    ep.type = fdescriptor::EndpointType::kBulk;
    ep.max_packet_size = 512;
    ep.interval = 0;

    uint64_t expected_failures = ep.command_failures;
    uint64_t expected_timeouts = Dwc3TestHelper::GetCmdActTimeouts(drv);

    for (const StatusCase& test_case : kCases) {
      SCOPED_TRACE(test_case.name);
      mock_timeout->store(test_case.timeout);
      mock_cmd_status->store(test_case.cmd_status);

      auto verify_command = [&](const char* cmd_name, auto invoke) {
        SCOPED_TRACE(cmd_name);
        // Clear any CMDACT=1 latched by a previous CmdActTimeout iteration so each helper
        // executes and exercises WaitForCmdAct() rather than the pre-write CMDACT guard.
        depcmd_val->store(0);
        const zx_status_t status = invoke();
        EXPECT_EQ(status, test_case.expected_status);
        if (test_case.expects_failure_increment) {
          expected_failures++;
        }
        if (test_case.expects_timeout_increment) {
          expected_timeouts++;
        }
        EXPECT_EQ(ep.command_failures, expected_failures);
        EXPECT_EQ(Dwc3TestHelper::GetCmdActTimeouts(drv), expected_timeouts);
      };

      verify_command("CmdEpStartTransfer",
                     [&]() { return Dwc3TestHelper::CmdEpStartTransfer(drv, ep, 0x1000); });
      verify_command("CmdEpSetConfig",
                     [&]() { return Dwc3TestHelper::CmdEpSetConfig(drv, ep, false); });
      verify_command("CmdStartNewConfig",
                     [&]() { return Dwc3TestHelper::CmdStartNewConfig(drv, ep, 2); });
      verify_command("CmdEpSetStall", [&]() { return Dwc3TestHelper::CmdEpSetStall(drv, ep); });
      verify_command("CmdEpClearStall", [&]() { return Dwc3TestHelper::CmdEpClearStall(drv, ep); });
    }

    inspect::Inspector inspector = Dwc3TestHelper::RecordMetrics(drv);
    auto hierarchy = inspect::ReadFromVmo(inspector.DuplicateVmo()).take_value();
    const auto* history = hierarchy.GetByPath({"event_history"});
    ASSERT_NE(history, nullptr);
    bool saw_timeout_msg = false;
    bool saw_bogus_cmdstatus_0 = false;
    for (const auto& child : history->children()) {
      const auto* msg = child.node().get_property<inspect::StringPropertyValue>("event");
      if (msg != nullptr) {
        if (msg->value().find("timed out waiting for CMDACT") != std::string::npos) {
          saw_timeout_msg = true;
        }
        if (msg->value().find("CMDSTATUS=0") != std::string::npos) {
          saw_bogus_cmdstatus_0 = true;
        }
      }
    }
    EXPECT_TRUE(saw_timeout_msg);
    EXPECT_FALSE(saw_bogus_cmdstatus_0);
  });
}

// Verifies that all eight DEPCMD helpers clear GUSB2PHYCFG(0).SUSPENDUSB20 and ENBLSLPM across
// both command write and CMDACT polling, restore the saved value afterward, and skip writing
// GUSB2PHYCFG(0) when neither bit is set.
TEST_F(Dwc3CommandsTest, AllDepCmdHelpersUngateUsb2PhyClock) {
  constexpr uint8_t kEpNum = 2;
  constexpr uint32_t kBusyReads = 2;
  constexpr uint32_t kPreservedUsbTrdTim = 9;

  auto phycfg_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto phycfg_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto phycfg_on_write = std::make_shared<std::atomic<uint32_t>>(0);
  auto phycfg_poll_all_ungated = std::make_shared<std::atomic<bool>>(true);
  auto depcmd_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto busy_reads_remaining = std::make_shared<std::atomic<uint32_t>>(0);
  auto poll_reads = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_depcmd = DeferClearDepcmdCallbacks(kEpNum);
  auto cleanup_phycfg = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      auto& phycfg = env.reg_region()[GUSB2PHYCFG::Get(0).addr()];
      phycfg.SetReadCallback([]() -> uint64_t { return 0; });
      phycfg.SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([phycfg_val, phycfg_writes, phycfg_on_write,
                                    phycfg_poll_all_ungated, depcmd_writes, busy_reads_remaining,
                                    poll_reads](Environment& env) {
    auto& phycfg = env.reg_region()[GUSB2PHYCFG::Get(0).addr()];
    phycfg.SetReadCallback([phycfg_val]() -> uint64_t { return phycfg_val->load(); });
    phycfg.SetWriteCallback([phycfg_val, phycfg_writes](uint64_t val_raw) {
      phycfg_writes->fetch_add(1);
      phycfg_val->store(static_cast<uint32_t>(val_raw));
    });

    auto& depcmd = env.reg_region()[DEPCMD::Get(kEpNum).addr()];
    depcmd.SetReadCallback([phycfg_val, phycfg_poll_all_ungated, depcmd_writes,
                            busy_reads_remaining, poll_reads]() -> uint32_t {
      if (depcmd_writes->load() > 0) {
        poll_reads->fetch_add(1);
        const auto cur_phy = GUSB2PHYCFG::Get(0).FromValue(phycfg_val->load());
        if (cur_phy.SUSPENDUSB20() != 0 || cur_phy.ENBLSLPM() != 0 ||
            cur_phy.USBTRDTIM() != kPreservedUsbTrdTim) {
          phycfg_poll_all_ungated->store(false);
        }
      }
      if (busy_reads_remaining->load() > 0) {
        busy_reads_remaining->fetch_sub(1);
        return DEPCMD::Get(kEpNum).FromValue(0).set_CMDACT(1).reg_value();
      }
      return 0;
    });
    depcmd.SetWriteCallback(
        [phycfg_val, phycfg_on_write, depcmd_writes, busy_reads_remaining](uint64_t val_raw) {
          phycfg_on_write->store(phycfg_val->load());
          depcmd_writes->fetch_add(1);
          const auto cmd = DEPCMD::Get(kEpNum).FromValue(static_cast<uint32_t>(val_raw));
          busy_reads_remaining->store(cmd.CMDACT() ? kBusyReads : 0);
        });
  });

  const uint32_t ungated_phycfg =
      GUSB2PHYCFG::Get(0).FromValue(0).set_USBTRDTIM(kPreservedUsbTrdTim).reg_value();
  struct GatedCase {
    const char* label;
    uint32_t phycfg;
  };
  const GatedCase kGatedCases[] = {
      {"SUSPENDUSB20+ENBLSLPM", GUSB2PHYCFG::Get(0)
                                    .FromValue(ungated_phycfg)
                                    .set_SUSPENDUSB20(1)
                                    .set_ENBLSLPM(1)
                                    .reg_value()},
      {"SUSPENDUSB20 only",
       GUSB2PHYCFG::Get(0).FromValue(ungated_phycfg).set_SUSPENDUSB20(1).reg_value()},
      {"ENBLSLPM only", GUSB2PHYCFG::Get(0).FromValue(ungated_phycfg).set_ENBLSLPM(1).reg_value()},
  };

  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, kEpNum);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;
    ep.type = fdescriptor::EndpointType::kBulk;
    ep.max_packet_size = 512;
    ep.interval = 0;
    ep.rsrc_id = 1;

    for (const DepCmdHelper& helper : kAllDepCmdHelpers) {
      for (const GatedCase& gated_case : kGatedCases) {
        SCOPED_TRACE(std::format("{} ({})", helper.name, gated_case.label));
        phycfg_val->store(gated_case.phycfg);
        phycfg_writes->store(0);
        phycfg_on_write->store(gated_case.phycfg);
        phycfg_poll_all_ungated->store(true);
        depcmd_writes->store(0);
        busy_reads_remaining->store(0);
        poll_reads->store(0);

        EXPECT_EQ(helper.invoke(drv, ep), ZX_OK);
        EXPECT_EQ(depcmd_writes->load(), 1u);
        EXPECT_GT(poll_reads->load(), kBusyReads);
        const auto on_write = GUSB2PHYCFG::Get(0).FromValue(phycfg_on_write->load());
        EXPECT_EQ(on_write.SUSPENDUSB20(), 0u);
        EXPECT_EQ(on_write.ENBLSLPM(), 0u);
        EXPECT_EQ(on_write.USBTRDTIM(), kPreservedUsbTrdTim);
        EXPECT_TRUE(phycfg_poll_all_ungated->load());
        EXPECT_EQ(phycfg_val->load(), gated_case.phycfg);
        EXPECT_EQ(phycfg_writes->load(), 2u);
      }

      {
        SCOPED_TRACE(std::format("{} (already ungated)", helper.name));
        phycfg_val->store(ungated_phycfg);
        phycfg_writes->store(0);
        phycfg_poll_all_ungated->store(true);
        depcmd_writes->store(0);
        busy_reads_remaining->store(0);
        poll_reads->store(0);

        EXPECT_EQ(helper.invoke(drv, ep), ZX_OK);
        EXPECT_EQ(depcmd_writes->load(), 1u);
        EXPECT_EQ(phycfg_writes->load(), 0u);
        EXPECT_EQ(phycfg_val->load(), ungated_phycfg);
      }
    }
  });
}

// Verifies that all eight DEPCMD helpers refuse to touch DEPCMDPAR0-2, DEPCMD, or GUSB2PHYCFG(0)
// when DEPCMD.CMDACT is already set, record a failure and Inspect event, and do not increment the
// CMDACT timeout counter.
TEST_F(Dwc3CommandsTest, AllDepCmdHelpersSkipWhenPreviousCommandActive) {
  constexpr uint8_t kEpNum = 2;
  const uint32_t gated_phycfg =
      GUSB2PHYCFG::Get(0).FromValue(0).set_SUSPENDUSB20(1).set_ENBLSLPM(1).reg_value();

  auto par_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto depcmd_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto phycfg_reads = std::make_shared<std::atomic<uint32_t>>(0);
  auto phycfg_writes = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_depcmd = DeferClearDepcmdCallbacks(kEpNum);
  auto cleanup_extra = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      for (uint32_t addr : {DEPCMDPAR0::Get(kEpNum).addr(), DEPCMDPAR1::Get(kEpNum).addr(),
                            DEPCMDPAR2::Get(kEpNum).addr()}) {
        env.reg_region()[addr].SetWriteCallback([](uint64_t) {});
      }
      auto& phycfg = env.reg_region()[GUSB2PHYCFG::Get(0).addr()];
      phycfg.SetReadCallback([]() -> uint64_t { return 0; });
      phycfg.SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([gated_phycfg, par_writes, depcmd_writes, phycfg_reads,
                                    phycfg_writes](Environment& env) {
    auto& depcmd = env.reg_region()[DEPCMD::Get(kEpNum).addr()];
    depcmd.SetReadCallback(
        []() -> uint32_t { return DEPCMD::Get(kEpNum).FromValue(0).set_CMDACT(1).reg_value(); });
    depcmd.SetWriteCallback([depcmd_writes](uint64_t) { depcmd_writes->fetch_add(1); });

    for (uint32_t addr : {DEPCMDPAR0::Get(kEpNum).addr(), DEPCMDPAR1::Get(kEpNum).addr(),
                          DEPCMDPAR2::Get(kEpNum).addr()}) {
      env.reg_region()[addr].SetWriteCallback([par_writes](uint64_t) { par_writes->fetch_add(1); });
    }

    auto& phycfg = env.reg_region()[GUSB2PHYCFG::Get(0).addr()];
    phycfg.SetReadCallback([gated_phycfg, phycfg_reads]() -> uint64_t {
      phycfg_reads->fetch_add(1);
      return gated_phycfg;
    });
    phycfg.SetWriteCallback([phycfg_writes](uint64_t) { phycfg_writes->fetch_add(1); });
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::SetPowerOn(drv, true);
    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, kEpNum);
    ASSERT_NE(uep, nullptr);
    auto& ep = uep->ep;
    ep.type = fdescriptor::EndpointType::kBulk;
    ep.max_packet_size = 512;
    ep.interval = 0;
    ep.rsrc_id = 1;

    uint64_t expected_failures = ep.command_failures;
    const uint64_t timeouts_before = Dwc3TestHelper::GetCmdActTimeouts(drv);

    for (const DepCmdHelper& helper : kAllDepCmdHelpers) {
      SCOPED_TRACE(helper.name);
      par_writes->store(0);
      depcmd_writes->store(0);
      phycfg_reads->store(0);
      phycfg_writes->store(0);

      EXPECT_EQ(helper.invoke(drv, ep), ZX_ERR_BAD_STATE);
      expected_failures++;

      EXPECT_EQ(par_writes->load(), 0u);
      EXPECT_EQ(depcmd_writes->load(), 0u);
      EXPECT_EQ(phycfg_reads->load(), 0u);
      EXPECT_EQ(phycfg_writes->load(), 0u);
      EXPECT_EQ(ep.command_failures, expected_failures);
      EXPECT_EQ(Dwc3TestHelper::GetCmdActTimeouts(drv), timeouts_before);
    }

    inspect::Inspector inspector = Dwc3TestHelper::RecordMetrics(drv);
    auto hierarchy = inspect::ReadFromVmo(inspector.DuplicateVmo()).take_value();
    const auto* history = hierarchy.GetByPath({"event_history"});
    ASSERT_NE(history, nullptr);
    for (const DepCmdHelper& helper : kAllDepCmdHelpers) {
      const std::string expected_event =
          std::format("{} for ep{} skipped: previous command still active", helper.name, kEpNum);
      bool saw_skip_event = false;
      for (const auto& child : history->children()) {
        const auto* msg = child.node().get_property<inspect::StringPropertyValue>("event");
        if (msg != nullptr && msg->value() == expected_event) {
          saw_skip_event = true;
          break;
        }
      }
      EXPECT_TRUE(saw_skip_event) << "missing Inspect event: " << expected_event;
    }
  });
}

// Verifies that skipping CmdEpEndTransfer when DEPCMD.CMDACT is set marks dma_quiesce_uncertain
// on user endpoints (to retain deferred pinned VMOs) and leaves it false on EP0.
TEST_F(Dwc3CommandsTest, CmdEpEndTransferSkippedSetsUncertainDmaOnlyForUserEndpoints) {
  auto ep0_out_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_in_writes = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep2_writes = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_ep0_out = DeferClearDepcmdCallbacks(0);
  auto cleanup_ep0_in = DeferClearDepcmdCallbacks(1);
  auto cleanup_ep2 = DeferClearDepcmdCallbacks(2);

  dut_.RunInEnvironmentTypeContext([ep0_out_writes, ep0_in_writes, ep2_writes](Environment& env) {
    auto install_busy = [&](uint8_t ep_num, const std::shared_ptr<std::atomic<uint32_t>>& writes) {
      auto& depcmd = env.reg_region()[DEPCMD::Get(ep_num).addr()];
      depcmd.SetReadCallback([ep_num]() -> uint32_t {
        return DEPCMD::Get(ep_num).FromValue(0).set_CMDACT(1).reg_value();
      });
      depcmd.SetWriteCallback([writes](uint64_t) { writes->fetch_add(1); });
    };
    install_busy(0, ep0_out_writes);
    install_busy(1, ep0_in_writes);
    install_busy(2, ep2_writes);
  });

  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::SetPowerOn(drv, true);
    const uint64_t timeouts_before = Dwc3TestHelper::GetCmdActTimeouts(drv);

    auto& ep0_out = Dwc3TestHelper::GetEp0Endpoint(drv, 0);
    ep0_out.rsrc_id = 1;
    ep0_out.dma_quiesce_uncertain = false;
    const uint64_t ep0_out_failures_before = ep0_out.command_failures;
    EXPECT_FALSE(Dwc3TestHelper::CmdEpEndTransfer(drv, ep0_out, /*cmd_ioc=*/false));
    EXPECT_FALSE(ep0_out.dma_quiesce_uncertain);
    EXPECT_EQ(ep0_out.command_failures, ep0_out_failures_before + 1);

    auto& ep0_in = Dwc3TestHelper::GetEp0Endpoint(drv, 1);
    ep0_in.rsrc_id = 2;
    ep0_in.dma_quiesce_uncertain = false;
    const uint64_t ep0_in_failures_before = ep0_in.command_failures;
    EXPECT_FALSE(Dwc3TestHelper::CmdEpEndTransfer(drv, ep0_in, /*cmd_ioc=*/false));
    EXPECT_FALSE(ep0_in.dma_quiesce_uncertain);
    EXPECT_EQ(ep0_in.command_failures, ep0_in_failures_before + 1);

    auto* uep = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep, nullptr);
    uep->ep.rsrc_id = 3;
    uep->ep.dma_quiesce_uncertain = false;
    const uint64_t ep2_failures_before = uep->ep.command_failures;
    EXPECT_FALSE(Dwc3TestHelper::CmdEpEndTransfer(drv, uep->ep, /*cmd_ioc=*/false));
    EXPECT_TRUE(uep->ep.dma_quiesce_uncertain);
    EXPECT_EQ(uep->ep.command_failures, ep2_failures_before + 1);

    EXPECT_EQ(Dwc3TestHelper::GetCmdActTimeouts(drv), timeouts_before);
  });

  EXPECT_EQ(ep0_out_writes->load(), 0u);
  EXPECT_EQ(ep0_in_writes->load(), 0u);
  EXPECT_EQ(ep2_writes->load(), 0u);
}

}  // namespace dwc3
