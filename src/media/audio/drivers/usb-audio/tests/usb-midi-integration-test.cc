// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <endian.h>
#include <fidl/fuchsia.hardware.midi/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.peripheral/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.virtual.bus/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/component/incoming/cpp/directory.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/device-watcher/cpp/device-watcher.h>
#include <lib/fdio/cpp/caller.h>
#include <lib/sync/cpp/completion.h>
#include <lib/usb-virtual-bus-launcher/usb-virtual-bus-launcher.h>
#include <lib/zx/time.h>
#include <zircon/fidl.h>
#include <zircon/status.h>

#include <cstdint>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <variant>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/testing/predicates/status.h"

namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fmidi = fuchsia_hardware_midi;
namespace fperipheral = fuchsia_hardware_usb_peripheral;
namespace fvirtualbus = fuchsia_hardware_usb_virtual_bus;

std::optional<zx_status_t> ReadEpitaph(const zx::channel& channel) {
  fidl_epitaph_t epitaph{};
  uint32_t actual_bytes = 0;
  uint32_t actual_handles = 0;
  if (channel.read(0, &epitaph, nullptr, sizeof(epitaph), 0, &actual_bytes, &actual_handles) ==
          ZX_OK &&
      actual_bytes == sizeof(epitaph) && epitaph.hdr.ordinal == kFidlOrdinalEpitaph) {
    return epitaph.error;
  }
  return std::nullopt;
}

class UsbMidiIntegrationTest : public ::testing::Test {
 public:
  void SetUp() override {
    zx::result bus = usb_virtual::BusLauncher::Create();
    ASSERT_OK(bus);
    bus_ = std::move(*bus);

    fperipheral::wire::DeviceDescriptor device_desc{};
    device_desc.bcd_usb = htole16(0x0200);
    device_desc.b_max_packet_size0 = 64;
    device_desc.bcd_device = htole16(0x0100);
    device_desc.b_num_configurations = 1;
    device_desc.id_vendor = htole16(0x18d1);
    device_desc.id_product = htole16(0x5043);

    fperipheral::wire::FunctionDescriptor midi_func_desc{
        .interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kAudio),
        .interface_subclass = fidl::ToUnderlying(fdescriptor::AudioSubclass::kControl),
        .interface_protocol = 0,
    };
    std::vector<fperipheral::wire::FunctionDescriptor> func_descs = {midi_func_desc};
    std::vector<usb_virtual::ConfigurationDescriptor> config_descs;
    config_descs.emplace_back(
        fidl::VectorView<fperipheral::wire::FunctionDescriptor>::FromExternal(func_descs));

    ASSERT_OK(bus_->SetupPeripheralDevice(std::move(device_desc), std::move(config_descs)));
    ASSERT_NO_FATAL_FAILURE(DiscoverMidiDevices());
  }

  void TearDown() override {
    sink_device_ = {};
    source_device_ = {};
    sink_controller_ = {};
    source_controller_ = {};
    if (bus_.has_value()) {
      EXPECT_OK(bus_->ClearPeripheralDeviceFunctions());
      EXPECT_OK(bus_->Disable());
    }
  }

 protected:
  void DiscoverMidiDevices() {
    fdio_cpp::UnownedFdioCaller caller(bus_->GetRootFd());
    zx::result midi_dir = component::OpenDirectoryAt(caller.directory(), "class/midi");
    ASSERT_OK(midi_dir);

    zx::result watch_result = device_watcher::WatchDirectoryForItems(
        *midi_dir, [&](std::string_view name) -> std::optional<std::monostate> {
          zx::result controller = component::ConnectAt<fmidi::Controller>(*midi_dir, name);
          if (controller.is_error()) {
            return std::nullopt;
          }
          fidl::WireSyncClient<fmidi::Controller> ctrl_client(std::move(*controller));
          auto [local, remote] = fidl::Endpoints<fmidi::Device>::Create();
          if (fidl::OneWayStatus status = ctrl_client->OpenSession(std::move(remote));
              !status.ok()) {
            return std::nullopt;
          }
          fidl::WireSyncClient<fmidi::Device> dev_client(std::move(local));
          fidl::WireResult info_res = dev_client->GetInfo();
          if (!info_res.ok()) {
            return std::nullopt;
          }
          if (info_res->info.is_sink && !info_res->info.is_source && !sink_device_.is_valid()) {
            sink_entry_name_ = std::string(name);
            sink_controller_ = std::move(ctrl_client);
            sink_device_ = std::move(dev_client);
          } else if (info_res->info.is_source && !info_res->info.is_sink &&
                     !source_device_.is_valid()) {
            source_entry_name_ = std::string(name);
            source_controller_ = std::move(ctrl_client);
            source_device_ = std::move(dev_client);
          }
          if (sink_device_.is_valid() && source_device_.is_valid()) {
            return std::monostate{};
          }
          return std::nullopt;
        });
    ASSERT_OK(watch_result);
    ASSERT_TRUE(sink_device_.is_valid());
    ASSERT_TRUE(source_device_.is_valid());
  }

  fidl::WireSyncClient<fmidi::Device> ReopenSession(
      fidl::WireSyncClient<fmidi::Controller>& controller) {
    // Wait for the previous session's server unbind to complete if OpenSession
    // races with closing the prior Device handle. Only retry while the server
    // explicitly rejects with ZX_ERR_ALREADY_BOUND.
    while (true) {
      zx_signals_t observed = 0;
      if (controller.client_end().channel().wait_one(
              ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), &observed) == ZX_OK) {
        ADD_FAILURE() << "MIDI controller channel closed while reopening session";
        return {};
      }

      auto [local, remote] = fidl::Endpoints<fmidi::Device>::Create();
      zx_status_t open_status = controller->OpenSession(std::move(remote)).status();
      EXPECT_OK(open_status);
      if (open_status != ZX_OK) {
        return {};
      }
      fidl::WireSyncClient<fmidi::Device> client(std::move(local));
      fidl::WireResult info = client->GetInfo();
      if (info.ok()) {
        return client;
      }
      EXPECT_STATUS(info.status(), ZX_ERR_PEER_CLOSED);
      if (info.status() != ZX_ERR_PEER_CLOSED) {
        return {};
      }
      const std::optional<zx_status_t> epitaph = ReadEpitaph(client.client_end().channel());
      if (epitaph != ZX_ERR_ALREADY_BOUND) {
        ADD_FAILURE() << "OpenSession rejected unexpectedly (epitaph="
                      << (epitaph.has_value() ? zx_status_get_string(*epitaph) : "none") << ")";
        return {};
      }
      std::this_thread::yield();
    }
  }

  void WriteMidi(std::vector<uint8_t> payload) {
    fidl::WireResult write_res =
        sink_device_->Write(fidl::VectorView<uint8_t>::FromExternal(payload));
    ASSERT_OK(write_res.status());
    ASSERT_TRUE(write_res->is_ok()) << zx_status_get_string(write_res->error_value());
  }

  void ExpectReadMidi(const std::vector<uint8_t>& expected) {
    fidl::WireResult read_res = source_device_->Read();
    ASSERT_OK(read_res.status());
    ASSERT_TRUE(read_res->is_ok()) << zx_status_get_string(read_res->error_value());
    const std::vector<uint8_t> actual(read_res->value()->event.begin(),
                                      read_res->value()->event.end());
    EXPECT_EQ(actual, expected);
  }

  std::optional<usb_virtual::BusLauncher> bus_;
  std::string sink_entry_name_;
  std::string source_entry_name_;
  fidl::WireSyncClient<fmidi::Controller> sink_controller_;
  fidl::WireSyncClient<fmidi::Controller> source_controller_;
  fidl::WireSyncClient<fmidi::Device> sink_device_;
  fidl::WireSyncClient<fmidi::Device> source_device_;
};

TEST_F(UsbMidiIntegrationTest, MidiLoopback) {
  // 3-byte Note On, 2-byte Program Change, and 1-byte Timing Clock.
  const std::vector<std::vector<uint8_t>> expected_events = {
      {0x90, 0x3C, 0x7F},
      {0xC0, 0x05},
      {0xF8},
  };

  for (const auto& event : expected_events) {
    ASSERT_NO_FATAL_FAILURE(WriteMidi(event));
    ASSERT_NO_FATAL_FAILURE(ExpectReadMidi(event));
  }

  // Send 25 back-to-back Note On messages in one Write() to exercise request
  // pool wrap-around beyond the 20-request pool size.
  constexpr size_t kMessageCount = 25;
  std::vector<uint8_t> batch;
  batch.reserve(kMessageCount * 3);
  for (size_t i = 0; i < kMessageCount; ++i) {
    batch.push_back(0x90);
    batch.push_back(static_cast<uint8_t>(0x20 + i));
    batch.push_back(0x64);
  }
  ASSERT_NO_FATAL_FAILURE(WriteMidi(std::move(batch)));

  for (size_t i = 0; i < kMessageCount; ++i) {
    ASSERT_NO_FATAL_FAILURE(ExpectReadMidi({0x90, static_cast<uint8_t>(0x20 + i), 0x64}));
  }
}

TEST_F(UsbMidiIntegrationTest, ReopenSessions) {
  ASSERT_NO_FATAL_FAILURE(WriteMidi({0x90, 0x40, 0x7F}));
  ASSERT_NO_FATAL_FAILURE(ExpectReadMidi({0x90, 0x40, 0x7F}));

  // Close and reopen both sessions, then verify loopback continues to work.
  sink_device_ = {};
  source_device_ = {};

  sink_device_ = ReopenSession(sink_controller_);
  source_device_ = ReopenSession(source_controller_);
  ASSERT_TRUE(sink_device_.is_valid());
  ASSERT_TRUE(source_device_.is_valid());

  ASSERT_NO_FATAL_FAILURE(WriteMidi({0x80, 0x40, 0x00}));
  ASSERT_NO_FATAL_FAILURE(ExpectReadMidi({0x80, 0x40, 0x00}));
}

TEST_F(UsbMidiIntegrationTest, DisconnectAndReconnect) {
  ASSERT_NO_FATAL_FAILURE(WriteMidi({0x90, 0x3C, 0x7F}));
  ASSERT_NO_FATAL_FAILURE(ExpectReadMidi({0x90, 0x3C, 0x7F}));

  // Watch class/midi before disconnecting so we wait for both old devfs entries
  // to be removed before discovering the rebound devices.
  fdio_cpp::UnownedFdioCaller caller(bus_->GetRootFd());
  zx::result midi_dir = component::OpenDirectoryAt(caller.directory(), "class/midi");
  ASSERT_OK(midi_dir);
  zx::result sink_watcher = device_watcher::DirWatcher::Create(*midi_dir);
  ASSERT_OK(sink_watcher);
  zx::result source_watcher = device_watcher::DirWatcher::Create(*midi_dir);
  ASSERT_OK(source_watcher);

  // Keep active Device sessions open across virtual-bus disconnect to exercise
  // driver Stop() with live session bindings.
  ASSERT_OK(bus_->Disconnect());

  zx_signals_t observed = 0;
  ASSERT_OK(sink_device_.client_end().channel().wait_one(ZX_CHANNEL_PEER_CLOSED,
                                                         zx::time::infinite(), &observed));
  ASSERT_OK(source_device_.client_end().channel().wait_one(ZX_CHANNEL_PEER_CLOSED,
                                                           zx::time::infinite(), &observed));
  ASSERT_OK(sink_controller_.client_end().channel().wait_one(ZX_CHANNEL_PEER_CLOSED,
                                                             zx::time::infinite(), &observed));
  ASSERT_OK(source_controller_.client_end().channel().wait_one(ZX_CHANNEL_PEER_CLOSED,
                                                               zx::time::infinite(), &observed));
  sink_device_ = {};
  source_device_ = {};
  sink_controller_ = {};
  source_controller_ = {};

  ASSERT_OK(sink_watcher->WaitForRemoval(sink_entry_name_, zx::duration::infinite()));
  ASSERT_OK(source_watcher->WaitForRemoval(source_entry_name_, zx::duration::infinite()));
  sink_entry_name_.clear();
  source_entry_name_.clear();

  // Reconnect the virtual bus to trigger function reconfiguration and usb-audio rebind.
  zx::result virtual_bus =
      component::ConnectAt<fvirtualbus::Bus>(caller.directory(), "usb-virtual-bus");
  ASSERT_OK(virtual_bus);
  fidl::WireResult connect_res = fidl::WireCall(*virtual_bus)->Connect();
  ASSERT_OK(connect_res.status());
  ASSERT_OK(connect_res->status);

  ASSERT_NO_FATAL_FAILURE(DiscoverMidiDevices());
  ASSERT_NO_FATAL_FAILURE(WriteMidi({0x80, 0x3C, 0x00}));
  ASSERT_NO_FATAL_FAILURE(ExpectReadMidi({0x80, 0x3C, 0x00}));
}

TEST_F(UsbMidiIntegrationTest, DisconnectWhileReadPending) {
  // Declare completion state before client_loop so the loop shuts down and runs
  // any canceled callbacks before these locals are destroyed.
  libsync::Completion read_done;
  zx_status_t read_status = ZX_OK;

  async::Loop client_loop(&kAsyncLoopConfigNeverAttachToThread);
  ASSERT_OK(client_loop.StartThread("midi-integration-client"));

  fidl::WireSharedClient<fmidi::Device> source(source_device_.TakeClientEnd(),
                                               client_loop.dispatcher());

  source->Read().ThenExactlyOnce([&](fidl::WireUnownedResult<fmidi::Device::Read>& result) {
    if (!result.ok()) {
      read_status = result.status();
    } else if (result->is_error()) {
      read_status = result->error_value();
    }
    read_done.Signal();
  });

  // FIFO causal barrier: GetInfo() returning guarantees Read() is parked on the driver.
  ASSERT_OK(source.sync()->GetInfo().status());

  ASSERT_OK(bus_->Disconnect());
  read_done.Wait();
  EXPECT_TRUE(read_status == ZX_ERR_IO_NOT_PRESENT || read_status == ZX_ERR_CANCELED ||
              read_status == ZX_ERR_PEER_CLOSED);
}

}  // namespace
