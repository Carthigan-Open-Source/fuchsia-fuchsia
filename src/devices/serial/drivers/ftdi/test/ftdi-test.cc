// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <dirent.h>
#include <endian.h>
#include <fcntl.h>
#include <fidl/fuchsia.hardware.serial/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.peripheral/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.virtual.bus/cpp/wire.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/fdio/cpp/caller.h>
#include <lib/fdio/directory.h>
#include <lib/fdio/watcher.h>
#include <lib/hid/boot.h>
#include <lib/usb-virtual-bus-launcher/usb-virtual-bus-launcher.h>
#include <sys/stat.h>
#include <unistd.h>
#include <zircon/syscalls.h>

#include <ctime>
#include <vector>

#include <fbl/string.h>
#include <usb/usb.h>
#include <zxtest/zxtest.h>

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_virtual_bus {
namespace {

zx_status_t WaitForAnyFile(int dirfd, int event, const char* name, void* cookie) {
  if (std::string_view{name} == ".") {
    return ZX_OK;
  }
  if (event != WATCH_EVENT_ADD_FILE) {
    return ZX_OK;
  }
  if (*name) {
    *reinterpret_cast<fbl::String*>(cookie) = fbl::String(name);
    return ZX_ERR_STOP;
  } else {
    return ZX_OK;
  }
}

using usb_virtual::BusLauncher;

class FtdiTest : public zxtest::Test {
 public:
  void SetUp() override {
    auto bus = BusLauncher::Create();
    ASSERT_OK(bus.status_value());
    bus_ = std::move(bus.value());

    ASSERT_NO_FATAL_FAILURE(InitFtdi(devpath_));
  }

  void TearDown() override {
    ASSERT_OK(bus_->ClearPeripheralDeviceFunctions());

    ASSERT_OK(bus_->Disable());
  }

 protected:
  // Initialize an FTDI USB device. Asserts on failure.
  void InitFtdi(fbl::String& devpath) {
    using ConfigurationDescriptor =
        ::fidl::VectorView<fuchsia_hardware_usb_peripheral::wire::FunctionDescriptor>;
    namespace usb_peripheral = fuchsia_hardware_usb_peripheral;

    usb_peripheral::wire::DeviceDescriptor device_desc = {};
    device_desc.bcd_usb = htole16(0x0200);
    device_desc.b_max_packet_size0 = 64;
    device_desc.bcd_device = htole16(0x0100);
    device_desc.b_num_configurations = 1;

    // Setting FTDI Vendor
    device_desc.id_vendor = htole16(0x403);
    // Setting 232H product
    device_desc.id_product = htole16(0x6014);

    usb_peripheral::wire::FunctionDescriptor ftdi_function_desc = {
        .interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVendor),
        .interface_subclass = fidl::ToUnderlying(fdescriptor::VendorSubclass::kVendor),
        .interface_protocol = fidl::ToUnderlying(fdescriptor::TestVendorProtocol::kTestFtdi),
    };

    std::vector<usb_peripheral::wire::FunctionDescriptor> function_descs;
    function_descs.push_back(ftdi_function_desc);
    std::vector<ConfigurationDescriptor> config_descs;
    config_descs.emplace_back(
        fidl::VectorView<usb_peripheral::wire::FunctionDescriptor>::FromExternal(function_descs));
    ASSERT_OK(bus_->SetupPeripheralDevice(std::move(device_desc), std::move(config_descs)));

    fbl::unique_fd fd;
    ASSERT_OK(fdio_open3_fd_at(bus_->GetRootFd(), "class/serial",
                               static_cast<uint64_t>(fuchsia_io::wire::kPermReadable),
                               fd.reset_and_get_address()));
    ASSERT_STATUS(fdio_watch_directory(fd.get(), WaitForAnyFile, ZX_TIME_INFINITE, &devpath),
                  ZX_ERR_STOP);
    devpath = fbl::String::Concat({fbl::String("class/serial/"), devpath});
  }

  void ConnectSerial(fidl::ClientEnd<fuchsia_hardware_serial::Device>* out_client) {
    zx::result result = component::ConnectAt<fuchsia_hardware_serial::DeviceProxy>(
        fdio_cpp::UnownedFdioCaller(bus_->GetRootFd()).directory(), devpath_.c_str());
    ASSERT_OK(result.status_value());
    auto [client_end, server] = fidl::Endpoints<fuchsia_hardware_serial::Device>::Create();
    ASSERT_OK(fidl::WireCall(result.value())->GetChannel(std::move(server)));
    *out_client = std::move(client_end);
  }

  std::optional<BusLauncher> bus_;
  fbl::String devpath_;
};

TEST_F(FtdiTest, ReadAndWriteTest) {
  fidl::ClientEnd<fuchsia_hardware_serial::Device> client_end;
  ASSERT_NO_FATAL_FAILURE(ConnectSerial(&client_end));

  auto assert_read = [&client_end = client_end](cpp20::span<uint8_t> write_data) {
    const fidl::WireResult result = fidl::WireCall(client_end)->Read();
    ASSERT_OK(result.status());
    const fit::result response = result.value();
    ASSERT_TRUE(response.is_ok(), "%s", zx_status_get_string(response.error_value()));
    cpp20::span data = response.value()->data.get();
    ASSERT_EQ(data.size_bytes(), write_data.size_bytes());
    ASSERT_BYTES_EQ(data.data(), write_data.data(), write_data.size_bytes());
  };

  {
    uint8_t write_data[] = {1, 2, 3};
    const fidl::WireResult result =
        fidl::WireCall(client_end)->Write(fidl::VectorView<uint8_t>::FromExternal(write_data));
    ASSERT_OK(result.status());
    const fit::result response = result.value();
    ASSERT_TRUE(response.is_ok(), "%s", zx_status_get_string(response.error_value()));
    ASSERT_NO_FATAL_FAILURE(assert_read(cpp20::span(write_data)));
  }

  {
    uint8_t write_data[] = {5, 4, 3, 2, 1};
    const fidl::WireResult result =
        fidl::WireCall(client_end)->Write(fidl::VectorView<uint8_t>::FromExternal(write_data));
    ASSERT_OK(result.status());
    const fit::result response = result.value();
    ASSERT_TRUE(response.is_ok(), "%s", zx_status_get_string(response.error_value()));
    ASSERT_NO_FATAL_FAILURE(assert_read(cpp20::span(write_data)));
  }
}

TEST_F(FtdiTest, ChunkedReadAndWriteTest) {
  fidl::ClientEnd<fuchsia_hardware_serial::Device> client_end;
  ASSERT_NO_FATAL_FAILURE(ConnectSerial(&client_end));

  // Write more than two 509-byte IN chunks and multiple 512-byte OUT packets to exercise
  // short-packet chunking and deferred draining in FakeFtdiFunction::DrainPendingIn().
  std::vector<uint8_t> write_data(1600);
  for (size_t i = 0; i < write_data.size(); ++i) {
    write_data[i] = static_cast<uint8_t>((i * 31 + 7) & 0xff);
  }

  const fidl::WireResult write_result =
      fidl::WireCall(client_end)->Write(fidl::VectorView<uint8_t>::FromExternal(write_data));
  ASSERT_OK(write_result.status());
  const fit::result write_response = write_result.value();
  ASSERT_TRUE(write_response.is_ok(), "%s", zx_status_get_string(write_response.error_value()));

  std::vector<uint8_t> read_data;
  read_data.reserve(write_data.size());
  while (read_data.size() < write_data.size()) {
    const fidl::WireResult read_result = fidl::WireCall(client_end)->Read();
    ASSERT_OK(read_result.status());
    const fit::result read_response = read_result.value();
    ASSERT_TRUE(read_response.is_ok(), "%s", zx_status_get_string(read_response.error_value()));
    cpp20::span data = read_response.value()->data.get();
    ASSERT_FALSE(data.empty());
    read_data.insert(read_data.end(), data.begin(), data.end());
  }

  ASSERT_EQ(read_data.size(), write_data.size());
  ASSERT_BYTES_EQ(read_data.data(), write_data.data(), write_data.size());
}

}  // namespace
}  // namespace usb_virtual_bus
