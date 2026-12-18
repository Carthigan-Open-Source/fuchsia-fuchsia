// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.bluetooth/cpp/fidl.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/component/cpp/node_properties.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/testing/cpp/driver_test.h>

#include <algorithm>
#include <array>
#include <limits>
#include <utility>
#include <vector>

#include <bind/fuchsia/usb/cpp/bind.h>
#include <gtest/gtest.h>

#include "device.h"
#include "src/storage/lib/vfs/cpp/pseudo_dir.h"
#include "src/storage/lib/vfs/cpp/synchronous_vfs.h"
#include "src/storage/lib/vfs/cpp/vmo_file.h"

namespace bt_hci_intel {
namespace {
namespace fhbt = fuchsia_hardware_bluetooth;

constexpr uint32_t kIntelVendorId = 0x8087;
constexpr uint32_t kThunderPeakProductId = 0x0025;
constexpr uint32_t kAx210ProductId = 0x0032;
constexpr uint32_t kLegacyWilkinsPeakProductId = 0x07dc;

constexpr std::array<uint8_t, 3> kHciResetCommand = {0x03, 0x0c, 0x00};
constexpr std::array<uint8_t, 3> kReadVersionCommand = {0x05, 0xfc, 0x00};
constexpr std::array<uint8_t, 4> kReadVersionTlvCommand = {0x05, 0xfc, 0x01, kVersionSupportTlv};

// Firmware binaries are a sequence of HCI commands containing the firmware as payloads. For
// testing, we use 1 HCI command with a 1 byte payload.
const std::vector<uint8_t> kFirmware = {
    0x01, 0x02,  // arbitrary "firmware opcode"
    0x01,        // parameter_total_size
    0x03         // payload
};
const char* kFirmwarePath = "ibt-0041-0041.sfi";

const std::array<uint8_t, 6> kResetCommandCompleteEvent = {
    static_cast<uint8_t>(pw::bluetooth::emboss::EventCode::COMMAND_COMPLETE),
    0x04,  // parameter_total_size
    0x01,  // num_hci_command_packets
    0x00,
    0x00,  // command opcode (hardcoded for simplicity since this isn't checked by the driver)
    0x00,  // return_code (success)
};

constexpr std::array<uint8_t, 6> kErrorCommandCompleteEvent = {
    std::to_underlying(pw::bluetooth::emboss::EventCode::COMMAND_COMPLETE),
    0x04,  // parameter_total_size
    0x01,  // num_hci_command_packets
    0x00,
    0x00,  // command opcode
    std::to_underlying(pw::bluetooth::emboss::StatusCode::UNSPECIFIED_ERROR),
};

constexpr std::array<uint8_t, 15> kReadVersionCompleteEvent = {
    std::to_underlying(pw::bluetooth::emboss::EventCode::COMMAND_COMPLETE),
    0x0d,  // parameter_total_size
    0x01,  // num_hci_command_packets
    0x05,
    0xfc,  // command opcode
    std::to_underlying(pw::bluetooth::emboss::StatusCode::SUCCESS),
    0x37,                      // hw_platform
    0x0c,                      // hw_variant
    0x00,                      // hw_revision
    kFirmwareFirmwareVariant,  // fw_variant (already in operational firmware mode)
    0x00,                      // fw_revision
    0x00,                      // fw_build_num
    0x00,                      // fw_build_week
    0x00,                      // fw_build_year
    0x00,                      // fw_patch_num
};

// Legacy (non-SFI) ReadVersion response with fw_variant == 0x00 (rejected by LoadSecureFirmware)
// and fw_patch_num == 1 (accepted as already patched by LoadLegacyFirmware).
constexpr std::array<uint8_t, 15> kLegacyPatchedReadVersionCompleteEvent = {
    std::to_underlying(pw::bluetooth::emboss::EventCode::COMMAND_COMPLETE),
    0x0d,  // parameter_total_size
    0x01,  // num_hci_command_packets
    0x05,
    0xfc,  // command opcode
    std::to_underlying(pw::bluetooth::emboss::StatusCode::SUCCESS),
    0x37,  // hw_platform
    0x07,  // hw_variant
    0x00,  // hw_revision
    0x00,  // fw_variant (non-SFI)
    0x00,  // fw_revision
    0x00,  // fw_build_num
    0x00,  // fw_build_week
    0x00,  // fw_build_year
    0x01,  // fw_patch_num (already patched)
};

// clang-format off
const std::array<uint8_t, 109> kReadVersionTlvCompleteEvent = {
    static_cast<uint8_t>(pw::bluetooth::emboss::EventCode::COMMAND_COMPLETE),
    0x6b,  // parameter_total_size
    0x01,  // num_hci_command_packets
    // command opcode
    0x05, 0xfc,
    // return_code (success)
    0x00,
    // Tlvs
    0x10, 0x04, 0x10, 0x04, 0x40, 0x00, 0x11, 0x04, 0x10, 0x04, 0x40, 0x00, 0x12, 0x04, 0x00, 0x37,
    0x17, 0x00, 0x13, 0x04, 0x20, 0x37, 0x12, 0x00, 0x15, 0x02, 0x13, 0x04, 0x16, 0x02, 0x00, 0x00,
    0x17, 0x02, 0x87, 0x80, 0x18, 0x02, 0x32, 0x00, 0x1c, 0x01, 0x03, 0x1d, 0x02, 0x30, 0x17, 0x1e,
    0x01, 0x01, 0x1f, 0x04, 0x3c, 0x26, 0x01, 0x00, 0x20, 0x01, 0x06, 0x21, 0x01, 0x06, 0x22, 0x01,
    0xa0, 0x23, 0x01, 0x00, 0x24, 0x02, 0x02, 0x00, 0x25, 0x02, 0x3c, 0x36, 0x26, 0x02, 0x3c, 0x36,
    0x2a, 0x01, 0x01, 0x2b, 0x01, 0x01, 0x32, 0x04, 0x58, 0xc5, 0xba, 0x23, 0x33, 0x01, 0x00, 0x34,
    0x00, 0x35, 0x04, 0x00, 0x00, 0x00,
    // End
};
// clang-format on

class FakeBtHciServer : public fidl::Server<fhbt::HciTransport> {
 public:
  FakeBtHciServer() = default;

  fhbt::HciService::InstanceHandler GetHciInstanceHandler() {
    return fhbt::HciService::InstanceHandler({
        .hci_transport = hci_transport_binding_.CreateHandler(
            this, fdf::Dispatcher::GetCurrent()->async_dispatcher(), fidl::kIgnoreBindingClosure),
    });
  }

  const std::vector<std::vector<uint8_t>>& sent_commands() const { return sent_commands_; }

  void set_read_version_reply(std::vector<uint8_t> reply) {
    read_version_reply_ = std::move(reply);
  }

  // fhbt::HciTransport request handler implementations:
  void Send(SendRequest& request, SendCompleter::Sync& completer) override {
    std::vector<uint8_t> reply;
    if (request.command().has_value()) {
      const std::vector<uint8_t>& command = request.command().value();
      sent_commands_.push_back(command);
      if (std::ranges::equal(command, kHciResetCommand)) {
        reply.assign(kResetCommandCompleteEvent.begin(), kResetCommandCompleteEvent.end());
      } else if (std::ranges::equal(command, kReadVersionTlvCommand)) {
        reply.assign(kReadVersionTlvCompleteEvent.begin(), kReadVersionTlvCompleteEvent.end());
      } else if (std::ranges::equal(command, kReadVersionCommand)) {
        reply = read_version_reply_;
      } else {
        ADD_FAILURE() << "Unexpected HCI command: " << ::testing::PrintToString(command);
        reply.assign(kErrorCommandCompleteEvent.begin(), kErrorCommandCompleteEvent.end());
      }
    } else {
      ADD_FAILURE() << "Expected HCI command packet, got tag="
                    << std::to_underlying(request.Which());
      reply.assign(kErrorCommandCompleteEvent.begin(), kErrorCommandCompleteEvent.end());
    }

    hci_transport_binding_.ForEachBinding(
        [&](const fidl::ServerBinding<fhbt::HciTransport>& binding) {
          auto received_packet = fhbt::ReceivedPacket::WithEvent(reply);
          fit::result<fidl::OneWayError> result =
              fidl::SendEvent(binding)->OnReceive(received_packet);
          EXPECT_FALSE(result.is_error());
        });

    completer.Reply();
  }

  void AckReceive(AckReceiveCompleter::Sync& completer) override {}
  void ConfigureSco(
      fidl::Server<fhbt::HciTransport>::ConfigureScoRequest& request,
      fidl::Server<fhbt::HciTransport>::ConfigureScoCompleter::Sync& completer) override {}
  void handle_unknown_method(::fidl::UnknownMethodMetadata<fhbt::HciTransport> metadata,
                             ::fidl::UnknownMethodCompleter::Sync& completer) override {
    ZX_PANIC("Unknown method in HciTransport requests");
  }

 private:
  std::vector<uint8_t> read_version_reply_{kReadVersionCompleteEvent.begin(),
                                           kReadVersionCompleteEvent.end()};
  std::vector<std::vector<uint8_t>> sent_commands_;
  fidl::ServerBindingGroup<fhbt::HciTransport> hci_transport_binding_;
};

class TestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    auto dir_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
    firmware_server_.SetDispatcher(fdf::Dispatcher::GetCurrent()->async_dispatcher());
    // Serve our firmware directory (will start serving FIDL requests on dir_endpoints with
    // dispatcher on previous line)
    ZX_ASSERT(firmware_server_.ServeDirectory(firmware_dir_, std::move(dir_endpoints.server)) ==
              ZX_OK);
    // Attach the firmware directory endpoint to "pkg/lib"
    ZX_ASSERT(to_driver_vfs.component()
                  .AddDirectoryAt(std::move(dir_endpoints.client), "pkg/lib", "firmware")
                  .is_ok());

    // Create vmo for firmware file.
    zx::vmo vmo;
    zx::vmo::create(4096, 0, &vmo);
    vmo.write(kFirmware.data(), 0, kFirmware.size());
    vmo.set_prop_content_size(kFirmware.size());

    //  Create firmware file, and add it to the "firmware" directory we added under pkg/lib.
    fbl::RefPtr<fs::VmoFile> firmware_file =
        fbl::MakeRefCounted<fs::VmoFile>(std::move(vmo), kFirmware.size());
    ZX_ASSERT(firmware_dir_->AddEntry(kFirmwarePath, firmware_file) == ZX_OK);

    zx::result<> result =
        to_driver_vfs.AddService<fhbt::HciService>(bt_hci_server_.GetHciInstanceHandler());
    EXPECT_TRUE(result.is_ok());
    return result;
  }

  FakeBtHciServer bt_hci_server_;
  fbl::RefPtr<fs::PseudoDir> firmware_dir_ = fbl::MakeRefCounted<fs::PseudoDir>();
  fs::SynchronousVfs firmware_server_;
};

class FixtureConfig {
 public:
  using DriverType = Device;
  using EnvironmentType = TestEnvironment;
};

class BtHciIntelStartTest : public ::testing::Test {
 protected:
  void TearDown() override {
    if (driver_started_) {
      zx::result<> result = driver_test_.StopDriver();
      ASSERT_EQ(ZX_OK, result.status_value());
    }
  }

  zx::result<> StartDriver() {
    zx::result<> result = driver_test_.StartDriver();
    driver_started_ = result.is_ok();
    return result;
  }

  zx::result<> StartDriverWithProperties(
      std::vector<fuchsia_driver_framework::NodeProperty2> properties) {
    zx::result<> result = driver_test_.StartDriverWithCustomStartArgs(
        [properties =
             std::move(properties)](fuchsia_driver_framework::DriverStartArgs& start_args) mutable {
          start_args.node_properties_2(std::vector<fuchsia_driver_framework::NodePropertyEntry2>{
              fuchsia_driver_framework::NodePropertyEntry2{{
                  .name = "default",
                  .properties = std::move(properties),
              }},
          });
        });
    driver_started_ = result.is_ok();
    return result;
  }

  std::vector<std::vector<uint8_t>> SentCommands() {
    return driver_test_.RunInEnvironmentTypeContext<std::vector<std::vector<uint8_t>>>(
        [](TestEnvironment& env) { return env.bt_hci_server_.sent_commands(); });
  }

  void SetReadVersionReply(std::vector<uint8_t> reply) {
    driver_test_.RunInEnvironmentTypeContext(
        [reply = std::move(reply)](TestEnvironment& env) mutable {
          env.bt_hci_server_.set_read_version_reply(std::move(reply));
        });
  }

  fdf_testing::BackgroundDriverTest<FixtureConfig>& driver_test() { return driver_test_; }

 private:
  fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test_;
  bool driver_started_ = false;
};

class BtHciIntelTest : public BtHciIntelStartTest {
 protected:
  void SetUp() override {
    zx::result<> result = StartDriverWithProperties({
        fdf::MakeProperty2(bind_fuchsia_usb::PID, kAx210ProductId),
    });
    ASSERT_EQ(ZX_OK, result.status_value());
  }
};

TEST_F(BtHciIntelTest, LifecycleTest) {
  const std::vector<std::vector<uint8_t>> expected_commands = {
      {kHciResetCommand.begin(), kHciResetCommand.end()},
      {kReadVersionTlvCommand.begin(), kReadVersionTlvCommand.end()},
  };
  EXPECT_EQ(SentCommands(), expected_commands);
}

TEST_F(BtHciIntelTest, ConnectVendorService) {
  zx::result<fidl::ClientEnd<fhbt::Vendor>> client_end =
      driver_test().Connect<fhbt::Service::Vendor>();
  ASSERT_TRUE(client_end.is_ok());
}

TEST_F(BtHciIntelStartTest, StartFailsWhenUsbPidPropertyMissing) {
  zx::result<> result = StartDriver();
  EXPECT_EQ(ZX_ERR_NOT_FOUND, result.status_value());
}

TEST_F(BtHciIntelStartTest, StartFailsWhenUsbPidPropertyWrongType) {
  zx::result<> result = StartDriverWithProperties({
      fdf::MakeProperty2(bind_fuchsia_usb::PID, "0x0032"),
  });
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, result.status_value());
}

TEST_F(BtHciIntelStartTest, StartFailsWhenUsbPidPropertyOutOfRange) {
  zx::result<> result = StartDriverWithProperties({
      fdf::MakeProperty2(bind_fuchsia_usb::PID, uint32_t{0x10000}),
  });
  EXPECT_EQ(ZX_ERR_OUT_OF_RANGE, result.status_value());
}

TEST_F(BtHciIntelStartTest, StartWithLegacySecurePidUsesLegacyReadVersion) {
  zx::result<> result = StartDriverWithProperties({
      fdf::MakeProperty2(bind_fuchsia_usb::VID, kIntelVendorId),
      fdf::MakeProperty2(bind_fuchsia_usb::PID, kThunderPeakProductId),
  });
  ASSERT_EQ(ZX_OK, result.status_value());

  const std::vector<std::vector<uint8_t>> expected_commands = {
      {kHciResetCommand.begin(), kHciResetCommand.end()},
      {kReadVersionCommand.begin(), kReadVersionCommand.end()},
  };
  EXPECT_EQ(SentCommands(), expected_commands);
}

TEST_F(BtHciIntelStartTest, StartWithNonSfiPidUsesLegacyFirmware) {
  SetReadVersionReply({kLegacyPatchedReadVersionCompleteEvent.begin(),
                       kLegacyPatchedReadVersionCompleteEvent.end()});
  zx::result<> result = StartDriverWithProperties({
      fdf::MakeProperty2(bind_fuchsia_usb::VID, kIntelVendorId),
      fdf::MakeProperty2(bind_fuchsia_usb::PID, kLegacyWilkinsPeakProductId),
  });
  ASSERT_EQ(ZX_OK, result.status_value());

  const std::vector<std::vector<uint8_t>> expected_commands = {
      {kHciResetCommand.begin(), kHciResetCommand.end()},
      {kReadVersionCommand.begin(), kReadVersionCommand.end()},
  };
  EXPECT_EQ(SentCommands(), expected_commands);
}

TEST_F(BtHciIntelStartTest, StartAcceptsMaxUint16Pid) {
  SetReadVersionReply({kLegacyPatchedReadVersionCompleteEvent.begin(),
                       kLegacyPatchedReadVersionCompleteEvent.end()});
  zx::result<> result = StartDriverWithProperties({
      fdf::MakeProperty2(bind_fuchsia_usb::PID, uint32_t{std::numeric_limits<uint16_t>::max()}),
  });
  ASSERT_EQ(ZX_OK, result.status_value());
}

}  // namespace
}  // namespace bt_hci_intel
