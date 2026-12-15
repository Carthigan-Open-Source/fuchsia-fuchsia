// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "ftdi.h"

#include <endian.h>
#include <fidl/fuchsia.hardware.ftdi/cpp/wire.h>
#include <fidl/fuchsia.hardware.i2c.businfo/cpp/fidl.h>
#include <fidl/fuchsia.hardware.i2cimpl/cpp/driver/wire.h>
#include <fidl/fuchsia.hardware.serial/cpp/wire.h>
#include <fidl/fuchsia.hardware.serialimpl/cpp/driver/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/metadata/cpp/metadata.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>
#include <string.h>
#include <zircon/compiler.h>

#include <algorithm>
#include <atomic>
#include <condition_variable>
#include <deque>
#include <memory>
#include <mutex>
#include <thread>
#include <unordered_map>
#include <utility>
#include <vector>

#include <gtest/gtest.h>
#include <usb/descriptors.h>
#include <usb/usb-request.h>
#include <usb/usb.h>

#include "src/lib/testing/predicates/status.h"

namespace ftdi_serial {
namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

// Spans several write requests but fits in the first batch, so every request is queued directly
// by Write() and none is refilled from WriteComplete().
constexpr size_t kWriteSize = 2 * kUsbBufSize + 904;
static_assert(kWriteSize > kUsbBufSize);
static_assert(kWriteSize <= kWriteReqCount * kUsbBufSize);
constexpr size_t kExpectedWriteRequests = (kWriteSize + kUsbBufSize - 1) / kUsbBufSize;

constexpr uint8_t kBulkInAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 1;
constexpr uint8_t kBulkOutAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut) | 2;

std::vector<uint8_t> MakeDescriptors(uint8_t interface_number, bool include_bulk_in,
                                     bool include_bulk_out) {
  std::vector<uint8_t> bytes;
  auto append = [&](const auto& desc) {
    const auto* ptr = reinterpret_cast<const uint8_t*>(&desc);
    bytes.insert(bytes.end(), ptr, ptr + sizeof(desc));
  };

  usb_interface_descriptor_t interface = {
      .b_length = sizeof(usb_interface_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_number,
      .b_alternate_setting = 0,
      .b_num_endpoints =
          static_cast<uint8_t>((include_bulk_in ? 1 : 0) + (include_bulk_out ? 1 : 0)),
      .b_interface_class = 0xFF,
      .b_interface_sub_class = 0xFF,
      .b_interface_protocol = 0xFF,
      .i_interface = 0,
  };
  append(interface);

  if (include_bulk_in) {
    usb_endpoint_descriptor_t bulk_in = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = kBulkInAddr,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = htole16(512),
        .b_interval = 0,
    };
    append(bulk_in);
  }

  if (include_bulk_out) {
    usb_endpoint_descriptor_t bulk_out = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = kBulkOutAddr,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = htole16(512),
        .b_interval = 0,
    };
    append(bulk_out);
  }

  return bytes;
}

// Thread-safe shared state between FakeUsb (accessed on driver/env dispatchers) and test threads.
class FakeUsbState {
 public:
  struct QueuedRequest {
    usb_request_t* request;
    usb_request_complete_callback_t complete_cb;
  };

  struct ControlOutCall {
    uint8_t request_type;
    uint8_t request;
    uint16_t value;
    uint16_t index;
  };

  FakeUsbState() : descriptors_(MakeDescriptors(0, true, true)) {}

  void SetDescriptors(std::vector<uint8_t> descriptors) {
    std::scoped_lock lock(mutex_);
    descriptors_ = std::move(descriptors);
  }

  void SetControlOutStatus(uint8_t request, zx_status_t status) {
    std::scoped_lock lock(mutex_);
    control_out_status_[request] = status;
  }

  void SetDeferCancelIn(bool defer) {
    std::scoped_lock lock(mutex_);
    bulk_in_.defer_cancel = defer;
  }

  void SetDeferCancelOut(bool defer) {
    std::scoped_lock lock(mutex_);
    bulk_out_.defer_cancel = defer;
  }

  void SetRequestQueueHook(fit::function<void(uint8_t)> hook) {
    std::scoped_lock lock(mutex_);
    request_queue_hook_ = std::move(hook);
  }

  size_t cancel_in_count() {
    std::scoped_lock lock(mutex_);
    return bulk_in_.cancel_count;
  }

  std::vector<ControlOutCall> TakeControlOutCalls() {
    std::scoped_lock lock(mutex_);
    return std::exchange(control_out_calls_, {});
  }

  size_t bulk_in_request_count() {
    std::scoped_lock lock(mutex_);
    return bulk_in_.requests.size();
  }

  size_t bulk_out_request_count() {
    std::scoped_lock lock(mutex_);
    return bulk_out_.requests.size();
  }

  size_t cancel_out_count() {
    std::scoped_lock lock(mutex_);
    return bulk_out_.cancel_count;
  }

  void WaitForBulkInCount(size_t min_count) {
    std::unique_lock lock(mutex_);
    cv_.wait(lock, [&] { return bulk_in_.requests.size() >= min_count; });
  }

  void WaitForBulkOutCount(size_t min_count) {
    std::unique_lock lock(mutex_);
    cv_.wait(lock, [&] { return bulk_out_.requests.size() >= min_count; });
  }

  void WaitForCancelAll(uint8_t ep_address, size_t min_count = 1) {
    std::unique_lock lock(mutex_);
    cv_.wait(lock, [&] { return ep_state(ep_address).cancel_count >= min_count; });
  }

  void WaitForControlOutCount(size_t min_count) {
    std::unique_lock lock(mutex_);
    cv_.wait(lock, [&] { return control_out_calls_.size() >= min_count; });
  }

  QueuedRequest TakeOneBulkInRequest() { return TakeOneRequest(bulk_in_); }

  QueuedRequest TakeOneBulkOutRequest() { return TakeOneRequest(bulk_out_); }

  std::vector<QueuedRequest> TakeBulkOutRequests() {
    std::scoped_lock lock(mutex_);
    std::vector<QueuedRequest> out(bulk_out_.requests.begin(), bulk_out_.requests.end());
    bulk_out_.requests.clear();
    return out;
  }

  std::vector<QueuedRequest> TakeDeferredInRequests() {
    std::scoped_lock lock(mutex_);
    return std::exchange(bulk_in_.deferred, {});
  }

  std::vector<QueuedRequest> TakeDeferredOutRequests() {
    std::scoped_lock lock(mutex_);
    return std::exchange(bulk_out_.deferred, {});
  }

  zx_status_t OnControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index) {
    zx_status_t status = ZX_OK;
    {
      std::scoped_lock lock(mutex_);
      control_out_calls_.push_back(
          {.request_type = request_type, .request = request, .value = value, .index = index});
      auto it = control_out_status_.find(request);
      if (it != control_out_status_.end()) {
        status = it->second;
      }
    }
    cv_.notify_all();
    return status;
  }

  void OnRequestQueue(usb_request_t* request, const usb_request_complete_callback_t* completion) {
    fit::function<void(uint8_t)> hook;
    {
      std::scoped_lock lock(mutex_);
      ep_state(request->header.ep_address)
          .requests.push_back({.request = request, .complete_cb = *completion});
      if (request_queue_hook_) {
        hook = std::exchange(request_queue_hook_, nullptr);
      }
    }
    cv_.notify_all();
    if (hook) {
      hook(request->header.ep_address);
    }
  }

  size_t GetDescriptorsLength() {
    std::scoped_lock lock(mutex_);
    return descriptors_.size();
  }

  void GetDescriptors(uint8_t* out_descs_buffer, size_t descs_size, size_t* out_descs_actual) {
    std::scoped_lock lock(mutex_);
    *out_descs_actual = std::min(descs_size, descriptors_.size());
    memcpy(out_descs_buffer, descriptors_.data(), *out_descs_actual);
  }

  zx_status_t OnCancelAll(uint8_t ep_address) {
    std::vector<QueuedRequest> to_complete;
    {
      std::scoped_lock lock(mutex_);
      EndpointState& state = ep_state(ep_address);
      state.cancel_count++;
      if (state.defer_cancel) {
        state.deferred.insert(state.deferred.end(), state.requests.begin(), state.requests.end());
      } else {
        to_complete.assign(state.requests.begin(), state.requests.end());
      }
      state.requests.clear();
    }
    cv_.notify_all();

    for (QueuedRequest& queued : to_complete) {
      usb_request_complete(queued.request, ZX_ERR_CANCELED, 0, &queued.complete_cb);
    }
    return ZX_OK;
  }

 private:
  struct EndpointState {
    std::deque<QueuedRequest> requests;
    std::vector<QueuedRequest> deferred;
    bool defer_cancel = false;
    size_t cancel_count = 0;
  };

  EndpointState& ep_state(uint8_t ep_address) {
    return ep_address == kBulkOutAddr ? bulk_out_ : bulk_in_;
  }

  QueuedRequest TakeOneRequest(EndpointState& state) {
    std::unique_lock lock(mutex_);
    cv_.wait(lock, [&] { return !state.requests.empty(); });
    QueuedRequest req = state.requests.front();
    state.requests.pop_front();
    return req;
  }

  std::mutex mutex_;
  std::condition_variable cv_;
  std::vector<uint8_t> descriptors_;
  std::unordered_map<uint8_t, zx_status_t> control_out_status_;
  std::vector<ControlOutCall> control_out_calls_;
  EndpointState bulk_in_;
  EndpointState bulk_out_;
  fit::function<void(uint8_t)> request_queue_hook_;
};

class FakeUsb : public ddk::UsbProtocol<FakeUsb> {
 public:
  std::shared_ptr<FakeUsbState> state() const { return state_; }

  compat::DeviceServer::BanjoConfig GetBanjoConfig() {
    compat::DeviceServer::BanjoConfig config{.default_proto_id = ZX_PROTOCOL_USB};
    config.callbacks[ZX_PROTOCOL_USB] = banjo_server_.callback();
    return config;
  }

  zx_status_t UsbControlIn(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                           int64_t timeout, uint8_t* out_read_buffer, size_t read_size,
                           size_t* out_read_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                            int64_t timeout, const uint8_t* write_buffer, size_t write_size) {
    return state_->OnControlOut(request_type, request, value, index);
  }

  void UsbRequestQueue(usb_request_t* request, const usb_request_complete_callback_t* completion) {
    state_->OnRequestQueue(request, completion);
  }

  usb_speed_t UsbGetSpeed() { return USB_SPEED_HIGH; }

  zx_status_t UsbSetInterface(uint8_t interface_number, uint8_t alt_setting) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  uint8_t UsbGetConfiguration() { return 0; }

  zx_status_t UsbSetConfiguration(uint8_t configuration) { return ZX_ERR_NOT_SUPPORTED; }

  zx_status_t UsbEnableEndpoint(const usb_endpoint_descriptor_t* ep_desc,
                                const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbResetEndpoint(uint8_t ep_address) { return ZX_ERR_NOT_SUPPORTED; }

  zx_status_t UsbResetDevice() { return ZX_ERR_NOT_SUPPORTED; }

  size_t UsbGetMaxTransferSize(uint8_t ep_address) { return 0; }

  uint32_t UsbGetDeviceId() { return 0; }

  void UsbGetDeviceDescriptor(usb_device_descriptor_t* out_desc) {}

  zx_status_t UsbGetConfigurationDescriptorLength(uint8_t configuration, size_t* out_length) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbGetConfigurationDescriptor(uint8_t configuration, uint8_t* out_desc_buffer,
                                            size_t desc_size, size_t* out_desc_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  size_t UsbGetDescriptorsLength() { return state_->GetDescriptorsLength(); }

  void UsbGetDescriptors(uint8_t* out_descs_buffer, size_t descs_size, size_t* out_descs_actual) {
    state_->GetDescriptors(out_descs_buffer, descs_size, out_descs_actual);
  }

  zx_status_t UsbGetStringDescriptor(uint8_t desc_id, uint16_t lang_id, uint16_t* out_lang_id,
                                     uint8_t* out_string_buffer, size_t string_size,
                                     size_t* out_string_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbCancelAll(uint8_t ep_address) { return state_->OnCancelAll(ep_address); }

  uint64_t UsbGetCurrentFrame() { return 0; }

  size_t UsbGetRequestSize() { return sizeof(usb_request_t); }

 private:
  compat::BanjoServer banjo_server_{ZX_PROTOCOL_USB, this, &usb_protocol_ops_};
  std::shared_ptr<FakeUsbState> state_ = std::make_shared<FakeUsbState>();
};

struct FtdiTestEnvironment : public fdf_testing::Environment {
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    if (serve_usb_protocol_) {
      device_server_.Initialize(component::kDefaultInstance, std::nullopt,
                                fake_usb_.GetBanjoConfig());
    } else {
      device_server_.Initialize(component::kDefaultInstance);
    }
    return zx::make_result(
        device_server_.Serve(fdf::Dispatcher::GetCurrent()->async_dispatcher(), &to_driver_vfs));
  }

  bool serve_usb_protocol_ = true;
  FakeUsb fake_usb_;
  compat::DeviceServer device_server_;
};

class FixtureConfig final {
 public:
  using DriverType = FtdiDevice;
  using EnvironmentType = FtdiTestEnvironment;
};

void CompleteBulkInWithPayload(FakeUsbState::QueuedRequest& queued,
                               cpp20::span<const uint8_t> payload, zx_status_t status = ZX_OK) {
  std::vector<uint8_t> packet;
  packet.reserve(kFtdiStatusSize + payload.size());
  packet.push_back(0x01);  // Modem status byte 0.
  packet.push_back(0x60);  // Line status byte 1.
  packet.insert(packet.end(), payload.begin(), payload.end());
  ASSERT_EQ(usb_request_copy_to(queued.request, packet.data(), packet.size(), 0),
            static_cast<ssize_t>(packet.size()));
  usb_request_complete(queued.request, status, packet.size(), &queued.complete_cb);
}

zx_status_t DoSyncWrite(fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device>& client,
                        cpp20::span<uint8_t> data) {
  fdf::Arena arena('TEST');
  auto result = client.buffer(arena)->Write(
      fidl::VectorView<uint8_t>::FromExternal(data.data(), data.size()));
  if (!result.ok()) {
    return result.status();
  }
  if (result->is_error()) {
    return result->error_value();
  }
  return ZX_OK;
}

zx::result<std::vector<uint8_t>> DoSyncRead(
    fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device>& client) {
  fdf::Arena arena('TEST');
  auto result = client.buffer(arena)->Read();
  if (!result.ok()) {
    return zx::error(result.status());
  }
  if (result->is_error()) {
    return zx::error(result->error_value());
  }
  const auto data = result->value()->data.get();
  return zx::ok(std::vector<uint8_t>(data.begin(), data.end()));
}

class AsyncSerialClient {
 public:
  struct PendingRead {
    libsync::Completion done;
    zx::result<std::vector<uint8_t>> result = zx::error(ZX_ERR_INTERNAL);
  };

  struct PendingCancel {
    libsync::Completion done;
    zx_status_t status = ZX_ERR_INTERNAL;
  };

  AsyncSerialClient(fdf_dispatcher_t* dispatcher,
                    fdf::ClientEnd<fuchsia_hardware_serialimpl::Device> client_end)
      : client_(fdf_dispatcher_get_async_dispatcher(dispatcher), std::in_place) {
    client_.SyncCall([&](fdf::WireClient<fuchsia_hardware_serialimpl::Device>* client) {
      client->Bind(std::move(client_end), dispatcher);
    });
  }

  ~AsyncSerialClient() {
    client_.SyncCall(
        [](fdf::WireClient<fuchsia_hardware_serialimpl::Device>* client) { *client = {}; });
  }

  // Sends Read() followed by a same-channel GetInfo() barrier and waits for GetInfo() to reply.
  // Because messages on an fdf::Channel are dispatched in FIFO order on FtdiDevice's synchronized
  // dispatcher, FtdiDevice::Read() has definitely registered read_completer_ before this returns.
  void StartReadAndSync(PendingRead& pending) {
    libsync::Completion barrier_done;
    client_.SyncCall([&](fdf::WireClient<fuchsia_hardware_serialimpl::Device>* client) {
      fdf::Arena read_arena('READ');
      client->buffer(read_arena)
          ->Read()
          .Then([&pending](fdf::WireUnownedResult<fuchsia_hardware_serialimpl::Device::Read>& res) {
            if (!res.ok()) {
              pending.result = zx::error(res.status());
            } else if (res->is_error()) {
              pending.result = zx::error(res->error_value());
            } else {
              const auto data = res->value()->data.get();
              pending.result = zx::ok(std::vector<uint8_t>(data.begin(), data.end()));
            }
            pending.done.Signal();
          });

      fdf::Arena barrier_arena('BARR');
      client->buffer(barrier_arena)
          ->GetInfo()
          .Then([&barrier_done](
                    fdf::WireUnownedResult<fuchsia_hardware_serialimpl::Device::GetInfo>& res) {
            EXPECT_OK(res.status());
            barrier_done.Signal();
          });
    });
    barrier_done.Wait();
  }

  // Sends CancelAll() followed by a same-channel GetInfo() barrier so FtdiDevice::CancelAll() has
  // definitely run (registering any deferred cancel completer) before this returns.
  void StartCancelAllAndSync(PendingCancel& pending) {
    libsync::Completion barrier_done;
    client_.SyncCall([&](fdf::WireClient<fuchsia_hardware_serialimpl::Device>* client) {
      fdf::Arena cancel_arena('CNCL');
      client->buffer(cancel_arena)
          ->CancelAll()
          .Then([&pending](
                    fdf::WireUnownedResult<fuchsia_hardware_serialimpl::Device::CancelAll>& res) {
            pending.status = res.status();
            pending.done.Signal();
          });

      fdf::Arena barrier_arena('BARR');
      client->buffer(barrier_arena)
          ->GetInfo()
          .Then([&barrier_done](
                    fdf::WireUnownedResult<fuchsia_hardware_serialimpl::Device::GetInfo>& res) {
            EXPECT_OK(res.status());
            barrier_done.Signal();
          });
    });
    barrier_done.Wait();
  }

 private:
  async_patterns::TestDispatcherBound<fdf::WireClient<fuchsia_hardware_serialimpl::Device>> client_;
};

class FtdiDeviceTest : public ::testing::Test {
 protected:
  void SetUp() override {
    client_dispatcher_ = driver_test_.runtime().StartBackgroundDispatcher();
    usb_state_ = driver_test_.RunInEnvironmentTypeContext<std::shared_ptr<FakeUsbState>>(
        [](FtdiTestEnvironment& env) { return env.fake_usb_.state(); });
    ASSERT_OK(driver_test_.StartDriver().status_value());
    driver_started_ = true;
    usb_state_->WaitForBulkInCount(kReadReqCount);

    client_ = ConnectSerialClient();
  }

  void TearDown() override {
    if (driver_started_) {
      ASSERT_OK(StopDriver().status_value());
    }
  }

  fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device> ConnectSerialClient() {
    zx::result client = driver_test_.Connect<fuchsia_hardware_serialimpl::Service::Device>(
        FtdiDevice::kSerialChildName);
    ZX_ASSERT_MSG(client.is_ok(), "Failed to connect to serialimpl: %s", client.status_string());
    return fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device>(*std::move(client));
  }

  AsyncSerialClient ConnectAsyncSerialClient() {
    zx::result client = driver_test_.Connect<fuchsia_hardware_serialimpl::Service::Device>(
        FtdiDevice::kSerialChildName);
    ZX_ASSERT_MSG(client.is_ok(), "Failed to connect to serialimpl: %s", client.status_string());
    return AsyncSerialClient(client_dispatcher_->get(), *std::move(client));
  }

  zx::result<> StopDriver() {
    driver_started_ = false;
    return driver_test_.StopDriver();
  }

  fdf_testing::BackgroundDriverTest<FixtureConfig>& driver_test() { return driver_test_; }
  FakeUsbState& usb_state() { return *usb_state_; }
  fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device>& client() { return client_; }

 private:
  fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test_;
  fdf::UnownedSynchronizedDispatcher client_dispatcher_;
  std::shared_ptr<FakeUsbState> usb_state_;
  fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device> client_;
  bool driver_started_ = false;
};

TEST_F(FtdiDeviceTest, Lifetime) {
  EXPECT_EQ(usb_state().bulk_in_request_count(), kReadReqCount);
  bool has_serial_child = driver_test().RunInNodeContext<bool>([](fdf_testing::TestNode& node) {
    return node.children().contains(FtdiDevice::kSerialChildName);
  });
  EXPECT_TRUE(has_serial_child);

  ASSERT_OK(StopDriver().status_value());
  EXPECT_EQ(usb_state().bulk_in_request_count(), 0u);
}

// Regression test for https://fxbug.dev/520618993: each bulk OUT request must describe only the
// bytes copied into its buffer, not the whole remaining write.
TEST_F(FtdiDeviceTest, RequestLengthIsBytesCopied) {
  std::vector<uint8_t> write_data(kWriteSize);
  for (size_t i = 0; i < write_data.size(); i++) {
    write_data[i] = static_cast<uint8_t>(i);
  }

  zx_status_t write_status = ZX_ERR_INTERNAL;
  std::thread writer([&] { write_status = DoSyncWrite(client(), write_data); });

  usb_state().WaitForBulkOutCount(kExpectedWriteRequests);

  std::vector<FakeUsbState::QueuedRequest> requests = usb_state().TakeBulkOutRequests();
  EXPECT_EQ(requests.size(), kExpectedWriteRequests);

  std::vector<uint8_t> sent_data;
  for (const FakeUsbState::QueuedRequest& queued : requests) {
    usb_request_t* request = queued.request;
    const size_t expected_length =
        std::min<size_t>(write_data.size() - sent_data.size(), request->size);
    EXPECT_LE(request->header.length, request->size);
    EXPECT_EQ(request->header.length, expected_length);

    const size_t offset = sent_data.size();
    sent_data.resize(offset + expected_length);
    EXPECT_EQ(usb_request_copy_from(request, sent_data.data() + offset, expected_length, 0),
              static_cast<ssize_t>(expected_length));
  }
  EXPECT_EQ(sent_data, write_data);

  for (FakeUsbState::QueuedRequest& queued : requests) {
    usb_request_complete(queued.request, ZX_OK, queued.request->header.length, &queued.complete_cb);
  }
  writer.join();
  EXPECT_OK(write_status);
}

TEST_F(FtdiDeviceTest, WriteCompleteRefillsRemainingData) {
  constexpr size_t kLargeWriteSize = (kWriteReqCount + 1) * kUsbBufSize + 808;
  constexpr size_t kExpectedTotalRequests = kWriteReqCount + 2;
  std::vector<uint8_t> write_data(kLargeWriteSize);
  for (size_t i = 0; i < write_data.size(); i++) {
    write_data[i] = static_cast<uint8_t>((i * 31) + 7);
  }

  zx_status_t write_status = ZX_ERR_INTERNAL;
  std::thread writer([&] { write_status = DoSyncWrite(client(), write_data); });

  usb_state().WaitForBulkOutCount(kWriteReqCount);

  std::vector<uint8_t> sent_data;
  size_t total_requests = 0;
  while (total_requests < kExpectedTotalRequests) {
    FakeUsbState::QueuedRequest queued = usb_state().TakeOneBulkOutRequest();
    total_requests++;

    usb_request_t* request = queued.request;
    const size_t expected_length =
        std::min<size_t>(write_data.size() - sent_data.size(), request->size);
    EXPECT_LE(request->header.length, request->size);
    EXPECT_EQ(request->header.length, expected_length);

    const size_t offset = sent_data.size();
    sent_data.resize(offset + expected_length);
    EXPECT_EQ(usb_request_copy_from(request, sent_data.data() + offset, expected_length, 0),
              static_cast<ssize_t>(expected_length));

    usb_request_complete(request, ZX_OK, request->header.length, &queued.complete_cb);
  }

  writer.join();
  EXPECT_OK(write_status);
  EXPECT_EQ(sent_data, write_data);
  EXPECT_EQ(total_requests, kExpectedTotalRequests);
}

TEST_F(FtdiDeviceTest, StopWaitsForDeferredInFlightRequests) {
  // Start a write so both bulk-IN and bulk-OUT requests are in flight during Stop().
  std::vector<uint8_t> write_data = {'t', 'e', 's', 't'};
  zx_status_t write_status = ZX_OK;
  std::thread writer([&] { write_status = DoSyncWrite(client(), write_data); });
  auto join_writer = fit::defer([&] {
    if (writer.joinable()) {
      writer.join();
    }
  });
  usb_state().WaitForBulkOutCount(1);

  usb_state().SetDeferCancelIn(true);
  usb_state().SetDeferCancelOut(true);

  std::atomic<bool> stop_returned{false};
  std::thread completer([&] {
    usb_state().WaitForCancelAll(kBulkInAddr, 1);
    usb_state().WaitForCancelAll(kBulkOutAddr, 1);

    // Barrier on the driver dispatcher to confirm Stop() has exited its body and stored
    // stop_completer_ while waiting for deferred USB requests.
    driver_test().RunInDriverContext([](FtdiDevice&) {});
    EXPECT_FALSE(stop_returned.load());

    std::vector<FakeUsbState::QueuedRequest> deferred_in = usb_state().TakeDeferredInRequests();
    std::vector<FakeUsbState::QueuedRequest> deferred_out = usb_state().TakeDeferredOutRequests();
    EXPECT_EQ(deferred_in.size(), kReadReqCount);
    EXPECT_EQ(deferred_out.size(), 1u);

    // Even a successful ReadComplete during Stop() must NOT re-queue the read request.
    if (!deferred_in.empty()) {
      std::array<uint8_t, 2> payload = {'O', 'K'};
      CompleteBulkInWithPayload(deferred_in[0], payload, ZX_OK);
      for (size_t i = 1; i < deferred_in.size(); i++) {
        usb_request_complete(deferred_in[i].request, ZX_ERR_CANCELED, 0,
                             &deferred_in[i].complete_cb);
      }
    }

    EXPECT_EQ(usb_state().bulk_in_request_count(), 0u);
    EXPECT_FALSE(stop_returned.load());

    // Completing the final deferred bulk-OUT request unblocks Stop().
    for (FakeUsbState::QueuedRequest& req : deferred_out) {
      usb_request_complete(req.request, ZX_ERR_CANCELED, 0, &req.complete_cb);
    }
  });
  auto join_completer = fit::defer([&] {
    if (completer.joinable()) {
      completer.join();
    }
  });

  EXPECT_OK(StopDriver().status_value());
  stop_returned.store(true);

  completer.join();
  writer.join();

  EXPECT_EQ(write_status, ZX_ERR_CANCELED);
  EXPECT_EQ(usb_state().bulk_in_request_count(), 0u);
  EXPECT_EQ(usb_state().bulk_out_request_count(), 0u);
}

TEST_F(FtdiDeviceTest, QueueRequestsUnlockedRecancelsOnStopRace) {
  AsyncSerialClient::PendingRead pending_read;
  auto async_read_client = ConnectAsyncSerialClient();
  async_read_client.StartReadAndSync(pending_read);

  // Hold one bulk-IN request before triggering ReadComplete() -> QueueRequestsUnlocked().
  FakeUsbState::QueuedRequest in_req = usb_state().TakeOneBulkInRequest();

  usb_state().SetDeferCancelIn(true);
  libsync::Completion hook_entered;

  // Race Stop() (on the main test thread) inside RequestQueue() before QueueRequestsUnlocked()
  // checks |stopping_|.
  usb_state().SetRequestQueueHook([&](uint8_t ep_address) {
    EXPECT_EQ(ep_address, kBulkInAddr);
    hook_entered.Signal();
    usb_state().WaitForCancelAll(kBulkInAddr, 1);
  });

  std::thread completer_thread([&] {
    const std::array<uint8_t, 1> payload = {'x'};
    CompleteBulkInWithPayload(in_req, payload);

    // QueueRequestsUnlocked() must have observed stopping_ && in_flight_requests_ > 0, re-canceled
    // bulk_in_addr_, and released pending_usb_ops_ while Stop() still waits on deferred requests.
    EXPECT_GE(usb_state().cancel_in_count(), 2u);

    std::vector<FakeUsbState::QueuedRequest> deferred_in = usb_state().TakeDeferredInRequests();
    EXPECT_EQ(deferred_in.size(), kReadReqCount);
    for (FakeUsbState::QueuedRequest& req : deferred_in) {
      usb_request_complete(req.request, ZX_ERR_CANCELED, 0, &req.complete_cb);
    }
  });
  auto join_completer = fit::defer([&] {
    if (completer_thread.joinable()) {
      completer_thread.join();
    }
  });

  hook_entered.Wait();
  EXPECT_OK(StopDriver().status_value());

  completer_thread.join();
  pending_read.done.Wait();
  EXPECT_OK(pending_read.result.status_value());
  EXPECT_EQ(usb_state().bulk_in_request_count(), 0u);
}

TEST_F(FtdiDeviceTest, WriteErrorCancelsPendingWritesWithoutDeadlock) {
  std::vector<uint8_t> write_data(kWriteSize, 0x5A);
  zx_status_t write_status = ZX_OK;
  std::thread writer([&] { write_status = DoSyncWrite(client(), write_data); });

  usb_state().WaitForBulkOutCount(kExpectedWriteRequests);

  // Take only the first request so remaining requests stay queued in FakeUsb and get synchronously
  // completed inside UsbCancelAll() called from WriteComplete().
  FakeUsbState::QueuedRequest first = usb_state().TakeOneBulkOutRequest();
  EXPECT_EQ(usb_state().bulk_out_request_count(), kExpectedWriteRequests - 1);

  usb_request_complete(first.request, ZX_ERR_IO_REFUSED, 0, &first.complete_cb);

  writer.join();
  EXPECT_EQ(write_status, ZX_ERR_IO_REFUSED);
  EXPECT_GE(usb_state().cancel_out_count(), 1u);
  EXPECT_EQ(usb_state().bulk_out_request_count(), 0u);

  // Confirm all write requests were returned to free_write_queue_ by issuing another write.
  std::vector<uint8_t> followup = {1, 2, 3, 4};
  zx_status_t followup_status = ZX_ERR_INTERNAL;
  std::thread writer2([&] { followup_status = DoSyncWrite(client(), followup); });
  FakeUsbState::QueuedRequest req = usb_state().TakeOneBulkOutRequest();
  usb_request_complete(req.request, ZX_OK, req.request->header.length, &req.complete_cb);
  writer2.join();
  EXPECT_OK(followup_status);
}

TEST_F(FtdiDeviceTest, ReadAndWriteRoundTrip) {
  // Declare pending states before |async_client| so ~AsyncSerialClient unbinds before they are
  // destroyed if an assertion fails mid-test.
  AsyncSerialClient::PendingRead pending;
  AsyncSerialClient::PendingRead short_pending;
  auto async_client = ConnectAsyncSerialClient();

  // Deferred Read() completed with a valid packet containing 2 FTDI status bytes + payload.
  async_client.StartReadAndSync(pending);

  FakeUsbState::QueuedRequest in_req = usb_state().TakeOneBulkInRequest();
  const std::vector<uint8_t> expected_read = {'h', 'e', 'l', 'l', 'o'};
  CompleteBulkInWithPayload(in_req, expected_read);

  pending.done.Wait();
  ASSERT_OK(pending.result.status_value());
  EXPECT_EQ(*pending.result, expected_read);
  usb_state().WaitForBulkInCount(kReadReqCount);

  // Short bulk-IN packet (< 2 FTDI status bytes) returns ZX_ERR_IO_INVALID and re-queues.
  async_client.StartReadAndSync(short_pending);

  FakeUsbState::QueuedRequest short_req = usb_state().TakeOneBulkInRequest();
  usb_request_complete(short_req.request, ZX_OK, 1, &short_req.complete_cb);

  short_pending.done.Wait();
  EXPECT_EQ(short_pending.result.status_value(), ZX_ERR_IO_INVALID);
  usb_state().WaitForBulkInCount(kReadReqCount);

  // Write() round trip.
  std::vector<uint8_t> write_data = {'p', 'i', 'n', 'g'};
  zx_status_t write_status = ZX_ERR_INTERNAL;
  std::thread writer([&] { write_status = DoSyncWrite(client(), write_data); });

  FakeUsbState::QueuedRequest out_req = usb_state().TakeOneBulkOutRequest();
  EXPECT_EQ(out_req.request->header.length, write_data.size());
  if (out_req.request->header.length == write_data.size()) {
    std::vector<uint8_t> observed_write(write_data.size());
    ssize_t copied =
        usb_request_copy_from(out_req.request, observed_write.data(), observed_write.size(), 0);
    EXPECT_EQ(copied, static_cast<ssize_t>(observed_write.size()));
    if (copied == static_cast<ssize_t>(observed_write.size())) {
      EXPECT_EQ(observed_write, write_data);
    }
  }

  usb_request_complete(out_req.request, ZX_OK, out_req.request->header.length,
                       &out_req.complete_cb);
  writer.join();
  EXPECT_OK(write_status);
}

TEST_F(FtdiDeviceTest, BufferedReadPartialAndRequeue) {
  constexpr size_t kMaxPayloadPerPacket = kUsbBufSize - kFtdiStatusSize;
  constexpr size_t kPacketCount = 5;
  constexpr size_t kTotalPayload = kPacketCount * kMaxPayloadPerPacket;
  static_assert(kTotalPayload > fuchsia_io::wire::kMaxBuf);

  // Complete 5 full bulk-IN packets while no Read() is pending so they buffer in
  // completed_reads_queue_.
  std::vector<uint8_t> expected_payload;
  expected_payload.reserve(kTotalPayload);
  for (size_t pkt = 0; pkt < kPacketCount; pkt++) {
    std::vector<uint8_t> chunk(kMaxPayloadPerPacket);
    for (size_t i = 0; i < chunk.size(); i++) {
      chunk[i] = static_cast<uint8_t>(((pkt * 53u) + i) & 0xFFu);
    }
    expected_payload.insert(expected_payload.end(), chunk.begin(), chunk.end());

    FakeUsbState::QueuedRequest req = usb_state().TakeOneBulkInRequest();
    CompleteBulkInWithPayload(req, chunk);
  }
  EXPECT_EQ(usb_state().bulk_in_request_count(), kReadReqCount - kPacketCount);

  // First Read() consumes fuchsia_io::wire::kMaxBuf bytes (4 full packets + partial 5th packet).
  // Only the 4 fully consumed packets must be re-queued.
  zx::result<std::vector<uint8_t>> first_read = DoSyncRead(client());
  ASSERT_OK(first_read.status_value());
  ASSERT_EQ(first_read->size(), fuchsia_io::wire::kMaxBuf);
  EXPECT_TRUE(std::equal(first_read->begin(), first_read->end(), expected_payload.begin()));
  EXPECT_EQ(usb_state().bulk_in_request_count(), kReadReqCount - 1);

  // Second Read() consumes the remaining bytes of the 5th packet and re-queues it.
  zx::result<std::vector<uint8_t>> second_read = DoSyncRead(client());
  ASSERT_OK(second_read.status_value());
  ASSERT_EQ(second_read->size(), kTotalPayload - fuchsia_io::wire::kMaxBuf);
  EXPECT_TRUE(std::equal(second_read->begin(), second_read->end(),
                         expected_payload.begin() + fuchsia_io::wire::kMaxBuf));
  EXPECT_EQ(usb_state().bulk_in_request_count(), kReadReqCount);
}

TEST_F(FtdiDeviceTest, AlreadyBoundConcurrentReadAndWrite) {
  AsyncSerialClient::PendingRead first_read;
  auto async_read_client = ConnectAsyncSerialClient();
  auto client2 = ConnectSerialClient();

  // Concurrent Read().
  async_read_client.StartReadAndSync(first_read);

  zx::result<std::vector<uint8_t>> second_read = DoSyncRead(client2);
  EXPECT_EQ(second_read.status_value(), ZX_ERR_ALREADY_BOUND);

  FakeUsbState::QueuedRequest in_req = usb_state().TakeOneBulkInRequest();
  const std::vector<uint8_t> payload = {0x42};
  CompleteBulkInWithPayload(in_req, payload);
  first_read.done.Wait();
  ASSERT_OK(first_read.result.status_value());
  EXPECT_EQ(*first_read.result, payload);

  // Concurrent Write().
  std::vector<uint8_t> write_data = {0x11, 0x22, 0x33};
  zx_status_t first_write = ZX_ERR_INTERNAL;
  std::thread writer([&] { first_write = DoSyncWrite(client(), write_data); });
  FakeUsbState::QueuedRequest out_req = usb_state().TakeOneBulkOutRequest();

  EXPECT_EQ(DoSyncWrite(client2, write_data), ZX_ERR_ALREADY_BOUND);

  usb_request_complete(out_req.request, ZX_OK, out_req.request->header.length,
                       &out_req.complete_cb);
  writer.join();
  EXPECT_OK(first_write);
}

TEST_F(FtdiDeviceTest, GetInfoAndConfigBaudrate) {
  {
    fdf::Arena arena('TEST');
    auto info = client().buffer(arena)->GetInfo();
    ASSERT_OK(info.status());
    ASSERT_TRUE(info->is_ok());
    EXPECT_EQ(info->value()->info.serial_class, fuchsia_hardware_serial::Class::kGeneric);
  }

  // Verify Start() sent Reset and SetBaudrate(115200).
  std::vector<FakeUsbState::ControlOutCall> init_calls = usb_state().TakeControlOutCalls();
  ASSERT_EQ(init_calls.size(), 2u);
  EXPECT_EQ(init_calls[0].request, kFtdiSioResetRequest);
  EXPECT_EQ(init_calls[1].request, kFtdiSioSetBaudrate);

  // Configure to an exact achievable baud rate (9600: 48000000 / 5000 == 9600).
  {
    fdf::Arena arena('TEST');
    auto cfg = client().buffer(arena)->Config(9600, 0);
    ASSERT_OK(cfg.status());
    EXPECT_TRUE(cfg->is_ok());
  }
  std::vector<FakeUsbState::ControlOutCall> calls = usb_state().TakeControlOutCalls();
  ASSERT_EQ(calls.size(), 1u);
  EXPECT_EQ(calls[0].request, kFtdiSioSetBaudrate);

  // Repeating the same baud rate must skip redundant ControlOut calls.
  {
    fdf::Arena arena('TEST');
    auto cfg = client().buffer(arena)->Config(9600, 0);
    ASSERT_OK(cfg.status());
    EXPECT_TRUE(cfg->is_ok());
  }
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());

  // Failed ControlOut propagates error and leaves cached baudrate unchanged.
  usb_state().SetControlOutStatus(kFtdiSioSetBaudrate, ZX_ERR_IO);
  {
    fdf::Arena arena('TEST');
    auto cfg = client().buffer(arena)->Config(19200, 0);
    ASSERT_OK(cfg.status());
    ASSERT_TRUE(cfg->is_error());
    EXPECT_EQ(cfg->error_value(), ZX_ERR_IO);
  }
  EXPECT_EQ(usb_state().TakeControlOutCalls().size(), 1u);

  usb_state().SetControlOutStatus(kFtdiSioSetBaudrate, ZX_OK);
  {
    fdf::Arena arena('TEST');
    auto cfg = client().buffer(arena)->Config(9600, 0);
    ASSERT_OK(cfg.status());
    EXPECT_TRUE(cfg->is_ok());
  }
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());

  // Zero baud rate must be rejected without dividing by zero or issuing ControlOut.
  {
    fdf::Arena arena('TEST');
    auto cfg = client().buffer(arena)->Config(0, 0);
    ASSERT_OK(cfg.status());
    ASSERT_TRUE(cfg->is_error());
    EXPECT_EQ(cfg->error_value(), ZX_ERR_INVALID_ARGS);
  }
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());
}

TEST_F(FtdiDeviceTest, CancelAllAbortsPendingReadAndWrite) {
  AsyncSerialClient::PendingRead pending_read;
  AsyncSerialClient::PendingRead pending_read2;
  AsyncSerialClient::PendingCancel cancel1;
  AsyncSerialClient::PendingCancel cancel2;
  auto async_read_client = ConnectAsyncSerialClient();
  auto async_cancel_client1 = ConnectAsyncSerialClient();
  auto async_cancel_client2 = ConnectAsyncSerialClient();

  // Defer bulk-OUT cancel completions so both concurrent CancelAll calls stay pending until the
  // in-flight write finishes.
  usb_state().SetDeferCancelOut(true);

  async_read_client.StartReadAndSync(pending_read);

  std::vector<uint8_t> write_data(64, 0x33);
  zx_status_t write_status = ZX_OK;
  std::thread writer([&] { write_status = DoSyncWrite(client(), write_data); });
  usb_state().WaitForBulkOutCount(1);

  async_cancel_client1.StartCancelAllAndSync(cancel1);
  usb_state().WaitForCancelAll(kBulkOutAddr, 1);

  // Pending Read() is aborted immediately during the first CancelAll().
  pending_read.done.Wait();
  EXPECT_EQ(pending_read.result.status_value(), ZX_ERR_CANCELED);
  EXPECT_FALSE(cancel1.done.signaled());

  // A second concurrent CancelAll() is also deferred until the pending write drains.
  async_cancel_client2.StartCancelAllAndSync(cancel2);
  EXPECT_FALSE(cancel1.done.signaled());
  EXPECT_FALSE(cancel2.done.signaled());

  // Completing the deferred bulk-OUT request finishes Write() and both CancelAll() calls.
  std::vector<FakeUsbState::QueuedRequest> deferred_out = usb_state().TakeDeferredOutRequests();
  EXPECT_EQ(deferred_out.size(), 1u);
  for (FakeUsbState::QueuedRequest& req : deferred_out) {
    usb_request_complete(req.request, ZX_ERR_CANCELED, 0, &req.complete_cb);
  }

  writer.join();
  cancel1.done.Wait();
  cancel2.done.Wait();
  EXPECT_EQ(write_status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel1.status);
  EXPECT_OK(cancel2.status);

  // Restore synchronous cancel and verify CancelAll() with only a pending Read() replies cleanly.
  usb_state().SetDeferCancelOut(false);
  async_read_client.StartReadAndSync(pending_read2);

  {
    fdf::Arena arena('TEST');
    EXPECT_OK(client().buffer(arena)->CancelAll().status());
  }
  pending_read2.done.Wait();
  EXPECT_EQ(pending_read2.result.status_value(), ZX_ERR_CANCELED);
  EXPECT_EQ(usb_state().bulk_in_request_count(), kReadReqCount);
  EXPECT_EQ(usb_state().bulk_out_request_count(), 0u);
}

TEST_F(FtdiDeviceTest, RemoteClosedCompletesPendingRead) {
  AsyncSerialClient::PendingRead pending_read;
  auto async_read_client = ConnectAsyncSerialClient();
  async_read_client.StartReadAndSync(pending_read);

  FakeUsbState::QueuedRequest req = usb_state().TakeOneBulkInRequest();
  usb_request_complete(req.request, ZX_ERR_IO_NOT_PRESENT, 0, &req.complete_cb);

  pending_read.done.Wait();
  EXPECT_EQ(pending_read.result.status_value(), ZX_ERR_IO_NOT_PRESENT);
  // Request must not be re-queued after remote closed.
  EXPECT_EQ(usb_state().bulk_in_request_count(), kReadReqCount - 1);
}

TEST_F(FtdiDeviceTest, CreateI2CAddsChildAndStopsCleanly) {
  usb_state().TakeControlOutCalls();

  zx::result ftdi_client_end = driver_test().ConnectThroughDevfs<fuchsia_hardware_ftdi::Device>(
      FtdiDevice::kSerialChildName);
  ASSERT_OK(ftdi_client_end.status_value());
  fidl::WireSyncClient<fuchsia_hardware_ftdi::Device> ftdi_client(std::move(*ftdi_client_end));

  fuchsia_hardware_ftdi::wire::I2cBusLayout layout{.scl = 0, .sda_out = 1, .sda_in = 2};
  fuchsia_hardware_ftdi::wire::I2cDevice i2c_dev{.address = 0x3c};
  ASSERT_OK(ftdi_client->CreateI2C(layout, i2c_dev).status());

  // 1) Mpsse::Sync() writes 0xAB.
  FakeUsbState::QueuedRequest sync_write = usb_state().TakeOneBulkOutRequest();
  ASSERT_EQ(sync_write.request->header.length, 1u);
  uint8_t sync_byte = 0;
  ASSERT_EQ(usb_request_copy_from(sync_write.request, &sync_byte, 1, 0), 1);
  EXPECT_EQ(sync_byte, 0xAB);

  // Verify SetBitMode(0, 0) and SetBitMode(0, 2) were sent before MPSSE sync started.
  std::vector<FakeUsbState::ControlOutCall> bitmode_calls = usb_state().TakeControlOutCalls();
  ASSERT_EQ(bitmode_calls.size(), 2u);
  EXPECT_EQ(bitmode_calls[0].request, kFtdiSioSetBitmode);
  EXPECT_EQ(bitmode_calls[0].value, 0x0000);
  EXPECT_EQ(bitmode_calls[1].request, kFtdiSioSetBitmode);
  EXPECT_EQ(bitmode_calls[1].value, 0x0200);

  usb_request_complete(sync_write.request, ZX_OK, sync_write.request->header.length,
                       &sync_write.complete_cb);

  // 2) Mpsse::Sync() reads back {0xFA, 0xAB}.
  FakeUsbState::QueuedRequest sync_read = usb_state().TakeOneBulkInRequest();
  const std::array<uint8_t, 2> sync_reply = {0xFA, 0xAB};
  CompleteBulkInWithPayload(sync_read, sync_reply);

  // 3) FtdiI2c::Enable() performs 4 subsequent writes: FlushGpio (6), SetClock (6),
  //    DriveZeroMode (3: {0x9E, 0x07, 0x00}), and WriteIdleToBuf (6).
  constexpr std::array<size_t, 4> kExpectedWriteSizes = {6, 6, 3, 6};
  for (size_t i = 0; i < kExpectedWriteSizes.size(); i++) {
    FakeUsbState::QueuedRequest req = usb_state().TakeOneBulkOutRequest();
    EXPECT_EQ(req.request->header.length, kExpectedWriteSizes[i]);
    if (i == 2) {
      std::array<uint8_t, 3> drive_zero{};
      ASSERT_EQ(usb_request_copy_from(req.request, drive_zero.data(), drive_zero.size(), 0), 3);
      EXPECT_EQ(drive_zero[0], 0x9E);
      EXPECT_EQ(drive_zero[1], 0x07);
      EXPECT_EQ(drive_zero[2], 0x00);
    }
    usb_request_complete(req.request, ZX_OK, req.request->header.length, &req.complete_cb);
  }

  // Synchronize with i2c_dispatcher_ (guaranteed FIFO after Enable() posts on_enable_complete),
  // then run a FIFO barrier on the driver dispatcher via RunInDriverContext() behind
  // async::PostTask(driver_dispatcher, on_enable_complete) so AddChild(kI2cChildName) has
  // completed.
  zx::result i2c_client_end =
      driver_test().Connect<fuchsia_hardware_i2cimpl::Service::Device>(FtdiDevice::kI2cChildName);
  ASSERT_OK(i2c_client_end.status_value());
  fdf::WireSyncClient<fuchsia_hardware_i2cimpl::Device> i2c_client(*std::move(i2c_client_end));
  {
    fdf::Arena arena('TEST');
    auto max_size = i2c_client.buffer(arena)->GetMaxTransferSize();
    ASSERT_OK(max_size.status());
    ASSERT_TRUE(max_size->is_ok());
    EXPECT_EQ(max_size->value()->size, 0x1000u);
  }
  driver_test().RunInDriverContext([](FtdiDevice&) {});

  bool has_i2c_child = driver_test().RunInNodeContext<bool>([](fdf_testing::TestNode& node) {
    return node.children().contains(FtdiDevice::kI2cChildName);
  });
  EXPECT_TRUE(has_i2c_child);

  zx::result metadata = fdf_metadata::GetMetadata<fuchsia_hardware_i2c_businfo::I2CBusMetadata>(
      driver_test().ConnectToDriverSvcDir(), FtdiDevice::kI2cChildName);
  ASSERT_OK(metadata.status_value());
  EXPECT_EQ(metadata->bus_id(), 0u);
  const auto& channels = metadata->channels();
  ASSERT_TRUE(channels.has_value());
  ASSERT_EQ(channels->size(), 1u);
  EXPECT_EQ(channels->at(0).address(), 0x3cu);

  // Duplicate CreateI2C call must be ignored without re-issuing SetBitMode.
  ASSERT_OK(ftdi_client->CreateI2C(layout, i2c_dev).status());
  driver_test().RunInDriverContext([](FtdiDevice&) {});
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());

  ASSERT_OK(StopDriver().status_value());
}

TEST_F(FtdiDeviceTest, CreateI2CRejectsInvalidLayoutsAndHandlesFailures) {
  usb_state().TakeControlOutCalls();

  zx::result ftdi_client_end = driver_test().ConnectThroughDevfs<fuchsia_hardware_ftdi::Device>(
      FtdiDevice::kSerialChildName);
  ASSERT_OK(ftdi_client_end.status_value());
  fidl::WireSyncClient<fuchsia_hardware_ftdi::Device> ftdi_client(std::move(*ftdi_client_end));

  fuchsia_hardware_ftdi::wire::I2cDevice i2c_dev{.address = 0x3c};

  // Partially invalid pin layouts (only one pin wrong) must be rejected without calling SetBitMode.
  // Queue all three before the SetBitMode-failure CreateI2C on the same FIDL channel so waiting on
  // the SetBitMode ControlOut call guarantees FIFO dispatch of all four messages.
  for (const fuchsia_hardware_ftdi::wire::I2cBusLayout bad_layout : {
           fuchsia_hardware_ftdi::wire::I2cBusLayout{.scl = 3, .sda_out = 1, .sda_in = 2},
           fuchsia_hardware_ftdi::wire::I2cBusLayout{.scl = 0, .sda_out = 3, .sda_in = 2},
           fuchsia_hardware_ftdi::wire::I2cBusLayout{.scl = 0, .sda_out = 1, .sda_in = 3},
       }) {
    ASSERT_OK(ftdi_client->CreateI2C(bad_layout, i2c_dev).status());
  }

  // SetBitMode failure aborts CreateI2C before starting FtdiI2c and leaves ftdi_i2c_ unset.
  fuchsia_hardware_ftdi::wire::I2cBusLayout valid_layout{.scl = 0, .sda_out = 1, .sda_in = 2};
  usb_state().SetControlOutStatus(kFtdiSioSetBitmode, ZX_ERR_IO);
  ASSERT_OK(ftdi_client->CreateI2C(valid_layout, i2c_dev).status());
  usb_state().WaitForControlOutCount(1);
  std::vector<FakeUsbState::ControlOutCall> calls = usb_state().TakeControlOutCalls();
  ASSERT_EQ(calls.size(), 1u);
  EXPECT_EQ(calls[0].request, kFtdiSioSetBitmode);
  EXPECT_EQ(usb_state().bulk_out_request_count(), 0u);

  // Subsequent CreateI2C with healthy SetBitMode starts FtdiI2c, then fails MPSSE sync cleanly.
  usb_state().SetControlOutStatus(kFtdiSioSetBitmode, ZX_OK);
  libsync::Completion read_exited;
  zx_status_t read_status = ZX_ERR_INTERNAL;
  driver_test().RunInDriverContext([&](FtdiDevice& device) {
    device.SetSerialReadHooksForTesting(nullptr, [&](zx_status_t status) {
      read_status = status;
      read_exited.Signal();
    });
  });

  ASSERT_OK(ftdi_client->CreateI2C(valid_layout, i2c_dev).status());
  FakeUsbState::QueuedRequest sync_write = usb_state().TakeOneBulkOutRequest();
  usb_request_complete(sync_write.request, ZX_OK, sync_write.request->header.length,
                       &sync_write.complete_cb);

  FakeUsbState::QueuedRequest sync_read = usb_state().TakeOneBulkInRequest();
  const std::array<uint8_t, 2> bad_sync_reply = {0x00, 0x00};
  CompleteBulkInWithPayload(sync_read, bad_sync_reply);
  read_exited.Wait();
  EXPECT_OK(read_status);

  // StopDriver() drains i2c_dispatcher_ and confirms no ftdi-i2c child node was published.
  ASSERT_OK(StopDriver().status_value());
  bool has_i2c_child = driver_test().RunInNodeContext<bool>([](fdf_testing::TestNode& node) {
    return node.children().contains(FtdiDevice::kI2cChildName);
  });
  EXPECT_FALSE(has_i2c_child);
  EXPECT_EQ(usb_state().bulk_out_request_count(), 0u);
}

TEST_F(FtdiDeviceTest, StopWhileCreateI2CBlockedInMpsseSync) {
  zx::result ftdi_client_end = driver_test().ConnectThroughDevfs<fuchsia_hardware_ftdi::Device>(
      FtdiDevice::kSerialChildName);
  ASSERT_OK(ftdi_client_end.status_value());
  fidl::WireSyncClient<fuchsia_hardware_ftdi::Device> ftdi_client(std::move(*ftdi_client_end));

  libsync::Completion read_waiting;
  libsync::Completion read_exited;
  zx_status_t read_status = ZX_ERR_INTERNAL;
  driver_test().RunInDriverContext([&](FtdiDevice& device) {
    device.SetSerialReadHooksForTesting([&] { read_waiting.Signal(); },
                                        [&](zx_status_t status) {
                                          read_status = status;
                                          read_exited.Signal();
                                        });
  });

  fuchsia_hardware_ftdi::wire::I2cBusLayout layout{.scl = 0, .sda_out = 1, .sda_in = 2};
  fuchsia_hardware_ftdi::wire::I2cDevice i2c_dev{.address = 0x3c};
  ASSERT_OK(ftdi_client->CreateI2C(layout, i2c_dev).status());

  // Complete Mpsse::Sync()'s 0xAB bulk-OUT write so Enable() proceeds into FtdiSerial::Read() and
  // blocks waiting on serial_readable_ (without completing any bulk-IN request).
  FakeUsbState::QueuedRequest sync_write = usb_state().TakeOneBulkOutRequest();
  ASSERT_EQ(sync_write.request->header.length, 1u);
  uint8_t sync_byte = 0;
  ASSERT_EQ(usb_request_copy_from(sync_write.request, &sync_byte, 1, 0), 1);
  EXPECT_EQ(sync_byte, 0xAB);
  usb_request_complete(sync_write.request, ZX_OK, sync_write.request->header.length,
                       &sync_write.complete_cb);

  // Synchronize until FtdiDevice::Read() has reset serial_readable_ and entered its wait.
  read_waiting.Wait();

  // StopDriver() must signal serial_readable_ to wake FtdiSerial::Read() with ZX_ERR_CANCELED
  // (rather than timing out) and shut down without publishing the "ftdi-i2c" child node.
  ASSERT_OK(StopDriver().status_value());
  read_exited.Wait();
  EXPECT_EQ(read_status, ZX_ERR_CANCELED);

  bool has_i2c_child = driver_test().RunInNodeContext<bool>([](fdf_testing::TestNode& node) {
    return node.children().contains(FtdiDevice::kI2cChildName);
  });
  EXPECT_FALSE(has_i2c_child);
  EXPECT_EQ(usb_state().bulk_in_request_count(), 0u);
  EXPECT_EQ(usb_state().bulk_out_request_count(), 0u);
}

class FtdiDeviceStartFailureTest : public ::testing::Test {
 protected:
  void SetUp() override {
    usb_state_ = driver_test_.RunInEnvironmentTypeContext<std::shared_ptr<FakeUsbState>>(
        [](FtdiTestEnvironment& env) { return env.fake_usb_.state(); });
  }

  fdf_testing::BackgroundDriverTest<FixtureConfig>& driver_test() { return driver_test_; }
  FakeUsbState& usb_state() { return *usb_state_; }

 private:
  fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test_;
  std::shared_ptr<FakeUsbState> usb_state_;
};

TEST_F(FtdiDeviceStartFailureTest, StartFailureMissingUsbProtocol) {
  driver_test().RunInEnvironmentTypeContext(
      [](FtdiTestEnvironment& env) { env.serve_usb_protocol_ = false; });
  zx::result<> start = driver_test().StartDriver();
  EXPECT_EQ(start.status_value(), ZX_ERR_NOT_FOUND);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureMissingEndpoints) {
  usb_state().SetDescriptors(MakeDescriptors(0, true, false));
  zx::result<> start = driver_test().StartDriver();
  EXPECT_EQ(start.status_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureInterfaceNumberOutOfRange) {
  usb_state().SetDescriptors(MakeDescriptors(4, true, true));
  zx::result<> start = driver_test().StartDriver();
  EXPECT_EQ(start.status_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureResetFails) {
  usb_state().SetControlOutStatus(kFtdiSioResetRequest, ZX_ERR_IO);
  zx::result<> start = driver_test().StartDriver();
  EXPECT_EQ(start.status_value(), ZX_ERR_IO);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureSetBaudrateFails) {
  usb_state().SetControlOutStatus(kFtdiSioSetBaudrate, ZX_ERR_IO_REFUSED);
  zx::result<> start = driver_test().StartDriver();
  EXPECT_EQ(start.status_value(), ZX_ERR_IO_REFUSED);
}

}  // namespace
}  // namespace ftdi_serial
