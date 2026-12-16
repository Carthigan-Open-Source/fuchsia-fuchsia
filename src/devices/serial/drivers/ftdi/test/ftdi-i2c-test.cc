// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "ftdi-i2c.h"

#include <fidl/fuchsia.hardware.i2c.businfo/cpp/fidl.h>
#include <fidl/fuchsia.hardware.i2cimpl/cpp/driver/wire.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/driver/metadata/cpp/metadata.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fdio/directory.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>

#include <list>
#include <mutex>
#include <print>
#include <vector>

#include <gtest/gtest.h>

#include "ftdi.h"
#include "src/lib/testing/predicates/status.h"

namespace ftdi_mpsse {
namespace {

class FakeSerial : public ftdi_serial::FtdiSerial {
 public:
  void PushExpectedRead(std::vector<uint8_t> read) {
    std::scoped_lock lock(mutex_);
    expected_reads_.push_back(std::move(read));
  }

  void PushExpectedWrite(std::vector<uint8_t> write) {
    std::scoped_lock lock(mutex_);
    expected_writes_.push_back(std::move(write));
  }

  void FailOnUnexpectedReadWrite(bool b) {
    std::scoped_lock lock(mutex_);
    unexpected_is_error_ = b;
  }

  zx_status_t Read(uint8_t* out_buf_buffer, size_t buf_size) override {
    std::scoped_lock lock(mutex_);
    uint8_t* out_buf = out_buf_buffer;
    if (expected_reads_.empty()) {
      if (unexpected_is_error_) {
        std::println("Read with no expected read set");
        return ZX_ERR_INTERNAL;
      }
      return ZX_OK;
    }
    std::vector<uint8_t>& read = expected_reads_.front();
    if (buf_size != read.size()) {
      std::println("Read size mismatch ({:x} != {:x})", buf_size, read.size());
      return ZX_ERR_INTERNAL;
    }

    for (size_t i = 0; i < buf_size; i++) {
      out_buf[i] = read[i];
    }

    expected_reads_.pop_front();
    return ZX_OK;
  }

  zx_status_t Write(uint8_t* buf_buffer, size_t buf_size) override {
    std::scoped_lock lock(mutex_);
    const uint8_t* out_buf = buf_buffer;
    if (expected_writes_.empty()) {
      if (unexpected_is_error_) {
        std::println("Write with no expected write set");
        return ZX_ERR_INTERNAL;
      }
      return ZX_OK;
    }
    std::vector<uint8_t>& write = expected_writes_.front();
    if (buf_size != write.size()) {
      std::println("Write size mismatch (0x{:x} != 0x{:x})", buf_size, write.size());
      return ZX_ERR_INTERNAL;
    }

    for (size_t i = 0; i < buf_size; i++) {
      if (out_buf[i] != write[i]) {
        std::println("Write data mismatch index {} (0x{:x} != 0x{:x})", i, out_buf[i], write[i]);
        return ZX_ERR_INTERNAL;
      }
    }
    expected_writes_.pop_front();
    return ZX_OK;
  }

 private:
  std::mutex mutex_;
  bool unexpected_is_error_ = false;
  std::list<std::vector<uint8_t>> expected_reads_;
  std::list<std::vector<uint8_t>> expected_writes_;
};

class FtdiI2cTest : public testing::Test {
 protected:
  struct StartResult {
    zx_status_t enable_status = ZX_ERR_BAD_STATE;
    std::vector<fuchsia_driver_framework::Offer> offers;
  };

  FtdiI2c FtdiBasicInit() {
    FtdiI2c::I2cLayout layout = {.scl = 0, .sda_out = 1, .sda_in = 2};
    std::vector<FtdiI2c::I2cDevice> i2c_devices(1);
    i2c_devices[0].address = 0x3c;
    return FtdiI2c(&serial_, layout, std::move(i2c_devices));
  }

  void RunWithStartedI2c(fdf::OutgoingDirectory& outgoing,
                         fit::function<void(const StartResult&)> verify) {
    FtdiI2c device = FtdiBasicInit();
    StartResult result;
    libsync::Completion shutdown_done;

    ASSERT_OK(device
                  .Start(
                      outgoing, runtime().GetForegroundDispatcher()->async_dispatcher(),
                      [&](zx_status_t status, std::vector<fuchsia_driver_framework::Offer> offers) {
                        result.enable_status = status;
                        result.offers = std::move(offers);
                        runtime().Quit();
                      },
                      [&] { shutdown_done.Signal(); })
                  .status_value());

    runtime().Run();
    runtime().ResetQuit();
    verify(result);
    device.ShutdownAsync();
    shutdown_done.Wait();
  }

  FakeSerial& serial() { return serial_; }
  fdf_testing::DriverRuntime& runtime() { return runtime_; }

 private:
  FakeSerial serial_;
  fdf_testing::ScopedGlobalLogger logger_;
  fdf_testing::DriverRuntime runtime_;
};

TEST_F(FtdiI2cTest, TrivialLifetimeTest) { FtdiI2c device = FtdiBasicInit(); }

TEST_F(FtdiI2cTest, StartLifetimeTest) {
  fdf::OutgoingDirectory outgoing =
      fdf::OutgoingDirectory::Create(runtime().GetForegroundDispatcher()->get());

  // These Reads and Writes are to sync the device during Enable().
  serial().PushExpectedWrite({0xAB});
  serial().PushExpectedRead({0xFA, 0xAB});

  RunWithStartedI2c(outgoing, [](const StartResult& result) {
    EXPECT_OK(result.enable_status);
    ASSERT_EQ(result.offers.size(), 2u);

    ASSERT_TRUE(result.offers[0].driver_transport().has_value());
    ASSERT_TRUE(result.offers[0].driver_transport()->service().has_value());
    EXPECT_EQ(result.offers[0].driver_transport()->service()->source_name(),
              fuchsia_hardware_i2cimpl::Service::Name);

    ASSERT_TRUE(result.offers[1].zircon_transport().has_value());
    ASSERT_TRUE(result.offers[1].zircon_transport()->service().has_value());
    EXPECT_EQ(result.offers[1].zircon_transport()->service()->source_name(),
              fuchsia_hardware_i2c_businfo::I2CBusMetadata::kSerializableName);
  });
}

TEST_F(FtdiI2cTest, StartLifetimeFailedInit) {
  fdf::OutgoingDirectory outgoing =
      fdf::OutgoingDirectory::Create(runtime().GetForegroundDispatcher()->get());

  // These Reads and Writes are to sync the device during Enable().
  serial().PushExpectedWrite({0xAB});
  // Set bad read data so Enable() fails MPSSE sync.
  serial().PushExpectedRead({0x00, 0x00});

  RunWithStartedI2c(outgoing, [](const StartResult& result) {
    EXPECT_EQ(result.enable_status, ZX_ERR_INTERNAL);
  });
}

TEST_F(FtdiI2cTest, PingTest) {
  FtdiI2c device = FtdiBasicInit();
  std::vector<uint8_t> ping_data = {
      0x80, 0x3, 0x3,  0x82, 0x0, 0x0,  0x80, 0x1, 0x3,  0x82, 0x0,  0x0, 0x80, 0x0,  0x3,  0x82,
      0x0,  0x0, 0x11, 0x0,  0x0, 0x78, 0x80, 0x2, 0x3,  0x82, 0x0,  0x0, 0x22, 0x0,  0x11, 0x0,
      0x0,  0x0, 0x80, 0x2,  0x3, 0x82, 0x0,  0x0, 0x22, 0x0,  0x80, 0x0, 0x3,  0x82, 0x0,  0x0,
      0x80, 0x1, 0x3,  0x82, 0x0, 0x0,  0x80, 0x3, 0x3,  0x82, 0x0,  0x0, 0x87};
  serial().PushExpectedWrite(std::move(ping_data));

  zx_status_t status = device.Ping(0x3c);
  ASSERT_OK(status);
}

TEST_F(FtdiI2cTest, ReadTest) {
  namespace fhi2cimpl = fuchsia_hardware_i2cimpl::wire;

  FtdiI2c device = FtdiBasicInit();

  serial().FailOnUnexpectedReadWrite(false);
  std::vector<uint8_t> serial_read_data = {
      0x00,  // The ACK for writing bus address.
      0x00,  // The ACK for writing register value.
      0x00,  // The ACK for initiating a read.
      0xDE,  // The Value we will be reading out.
  };
  serial().PushExpectedRead(std::move(serial_read_data));

  fdf::Arena arena('I2CI');

  fhi2cimpl::I2cImplOp op_list[2] = {};
  op_list[0].stop = false;
  uint8_t write_data = 0xAB;
  op_list[0].type = fhi2cimpl::I2cImplOpType::WithWriteData(arena, &write_data, &write_data + 1);

  op_list[1].stop = true;
  op_list[1].type = fuchsia_hardware_i2cimpl::wire::I2cImplOpType::WithReadSize(1);

  auto [client_end, server_end] = fdf::Endpoints<fuchsia_hardware_i2cimpl::Device>::Create();

  fdf::ServerBinding binding(runtime().GetForegroundDispatcher()->get(), std::move(server_end),
                             &device, fidl::kIgnoreBindingClosure);

  fdf::WireClient client(std::move(client_end), runtime().GetForegroundDispatcher()->get());

  client.buffer(arena)
      ->Transact(fidl::VectorView<fhi2cimpl::I2cImplOp>::FromExternal(op_list, 2))
      .Then([this](fdf::WireUnownedResult<fuchsia_hardware_i2cimpl::Device::Transact>& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_ok());
        ASSERT_EQ(result->value()->read.size(), 1u);
        ASSERT_EQ(result->value()->read[0].data.size(), 1u);
        EXPECT_EQ(result->value()->read[0].data[0], 0xDE);
        runtime().Quit();
      });
  runtime().Run();
}

TEST_F(FtdiI2cTest, NackReadTest) {
  namespace fhi2cimpl = fuchsia_hardware_i2cimpl::wire;

  FtdiI2c device = FtdiBasicInit();

  serial().FailOnUnexpectedReadWrite(false);
  std::vector<uint8_t> serial_read_data = {
      0x01,  // The NACK for writing bus address.
      0x01,  // The NACK for writing register value.
      0x01,  // The NACK for initiating a read.
      0x00,  // The Value we will be reading out.
  };
  serial().PushExpectedRead(std::move(serial_read_data));

  fdf::Arena arena('I2CI');

  fhi2cimpl::I2cImplOp op_list[2] = {};
  op_list[0].stop = false;
  uint8_t write_data = 0xAB;
  op_list[0].type = fhi2cimpl::I2cImplOpType::WithWriteData(arena, &write_data, &write_data + 1);

  op_list[1].stop = true;
  op_list[1].type = fuchsia_hardware_i2cimpl::wire::I2cImplOpType::WithReadSize(1);

  auto [client_end, server_end] = fdf::Endpoints<fuchsia_hardware_i2cimpl::Device>::Create();

  fdf::ServerBinding binding(runtime().GetForegroundDispatcher()->get(), std::move(server_end),
                             &device, fidl::kIgnoreBindingClosure);

  fdf::WireClient client(std::move(client_end), runtime().GetForegroundDispatcher()->get());

  client.buffer(arena)
      ->Transact(fidl::VectorView<fhi2cimpl::I2cImplOp>::FromExternal(op_list, 2))
      .Then([this](fdf::WireUnownedResult<fuchsia_hardware_i2cimpl::Device::Transact>& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_error());
        EXPECT_EQ(result->error_value(), ZX_ERR_INTERNAL);
        runtime().Quit();
      });
  runtime().Run();
}

TEST_F(FtdiI2cTest, MetadataTest) {
  fdf::OutgoingDirectory outgoing =
      fdf::OutgoingDirectory::Create(runtime().GetForegroundDispatcher()->get());
  auto [dir_client, dir_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  ASSERT_OK(outgoing.Serve(std::move(dir_server)).status_value());

  serial().PushExpectedWrite({0xAB});
  serial().PushExpectedRead({0xFA, 0xAB});

  RunWithStartedI2c(outgoing, [&](const StartResult& result) {
    ASSERT_OK(result.enable_status);

    auto [svc_client, svc_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    ASSERT_OK(fdio_open3_at(
        dir_client.handle()->get(), "/svc",
        uint64_t{fuchsia_io::wire::kPermReadable | fuchsia_io::wire::Flags::kProtocolDirectory},
        svc_server.TakeChannel().release()));

    zx::result metadata = runtime().PerformBlockingWork([&] {
      return fdf_metadata::GetMetadata<fuchsia_hardware_i2c_businfo::I2CBusMetadata>(
          svc_client.borrow(), ftdi_serial::FtdiDevice::kI2cChildName);
    });
    ASSERT_OK(metadata.status_value());

    EXPECT_EQ(metadata->bus_id(), 0u);
    const auto& channels = metadata->channels();
    ASSERT_TRUE(channels.has_value());
    ASSERT_EQ(channels->size(), 1u);
    EXPECT_EQ(channels->at(0).address(), 0x3cu);
  });
}

TEST_F(FtdiI2cTest, StartRollsBackMetadataOnAddServiceFailure) {
  fdf::OutgoingDirectory outgoing =
      fdf::OutgoingDirectory::Create(runtime().GetForegroundDispatcher()->get());
  auto [dir_client, dir_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  ASSERT_OK(outgoing.Serve(std::move(dir_server)).status_value());

  // Pre-register the i2cimpl service instance so FtdiI2c::Start() fails in AddService().
  fuchsia_hardware_i2cimpl::Service::InstanceHandler existing_handler({
      .device = [](fdf::ServerEnd<fuchsia_hardware_i2cimpl::Device>) {},
  });
  ASSERT_OK(outgoing
                .AddService<fuchsia_hardware_i2cimpl::Service>(
                    std::move(existing_handler), ftdi_serial::FtdiDevice::kI2cChildName)
                .status_value());

  bool enable_called = false;
  bool shutdown_called = false;
  {
    FtdiI2c device = FtdiBasicInit();
    zx::result<> start_result = device.Start(
        outgoing, runtime().GetForegroundDispatcher()->async_dispatcher(),
        [&](zx_status_t, const std::vector<fuchsia_driver_framework::Offer>&) {
          enable_called = true;
        },
        [&] { shutdown_called = true; });
    EXPECT_EQ(start_result.status_value(), ZX_ERR_ALREADY_EXISTS);
  }
  runtime().RunUntilIdle();
  EXPECT_FALSE(enable_called);
  EXPECT_FALSE(shutdown_called);

  // Confirm the I2CBusMetadata service was rolled back from |outgoing|.
  auto [svc_client, svc_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  ASSERT_OK(fdio_open3_at(
      dir_client.handle()->get(), "/svc",
      uint64_t{fuchsia_io::wire::kPermReadable | fuchsia_io::wire::Flags::kProtocolDirectory},
      svc_server.TakeChannel().release()));

  zx::result<std::optional<fuchsia_hardware_i2c_businfo::I2CBusMetadata>> metadata =
      runtime().PerformBlockingWork([&] {
        return fdf_metadata::GetMetadataIfExists<fuchsia_hardware_i2c_businfo::I2CBusMetadata>(
            svc_client.borrow(), ftdi_serial::FtdiDevice::kI2cChildName);
      });
  ASSERT_OK(metadata.status_value());
  EXPECT_FALSE(metadata.value().has_value());

  // Removing the conflicting i2cimpl service allows a subsequent Start() to succeed cleanly.
  ASSERT_OK(
      outgoing
          .RemoveService<fuchsia_hardware_i2cimpl::Service>(ftdi_serial::FtdiDevice::kI2cChildName)
          .status_value());
  serial().PushExpectedWrite({0xAB});
  serial().PushExpectedRead({0xFA, 0xAB});

  RunWithStartedI2c(outgoing, [](const StartResult& result) { EXPECT_OK(result.enable_status); });
}

}  // namespace
}  // namespace ftdi_mpsse
