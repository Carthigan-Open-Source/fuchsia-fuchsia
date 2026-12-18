// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-bus/usb-device.h"

#include <endian.h>
#include <fidl/fuchsia.hardware.usb.device/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.hci/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/completion.h>
#include <lib/utf_conversion/utf_conversion.h>
#include <lib/zx/clock.h>
#include <lib/zx/thread.h>
#include <lib/zx/time.h>
#include <zircon/compiler.h>

#include <algorithm>
#include <array>
#include <cstring>
#include <string>
#include <string_view>
#include <thread>
#include <tuple>
#include <vector>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <fbl/ref_counted.h>
#include <usb/descriptors.h>
#include <usb/request-cpp.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/drivers/usb-bus/tests/common.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_bus {

// Runs a dedicated async::Loop serving a FakeHci FIDL UsbHci binding so synchronous UsbDevice
// Init()/Control() calls on another dispatcher never deadlock waiting for FakeHci::Control.
struct ScopedHciServer {
  ScopedHciServer(FakeHci* hci, fidl::ServerEnd<fuchsia_hardware_usb_hci::UsbHci> server_end)
      : loop(&kAsyncLoopConfigNeverAttachToThread) {
    fidl::BindServer(loop.dispatcher(), std::move(server_end), hci);
    ZX_ASSERT(loop.StartThread("fake-hci") == ZX_OK);
  }
  ~ScopedHciServer() { loop.Shutdown(); }

  async::Loop loop;
};

class DeviceTest : public zxtest::Test {
 private:
  // Declared first so that it outlives everything that uses its dispatchers.
  fdf_testing::DriverRuntime runtime_;

 public:
  auto& get_fidl() { return fidl_; }
  auto& get_usb_fidl() { return usb_fidl_; }

  auto& get_device() { return *device_; }

  void SetUp() override {
    dispatcher_ =
        std::make_unique<fdf::UnownedSynchronizedDispatcher>(runtime_.StartBackgroundDispatcher());
    hci_ = std::make_unique<FakeHci>((*dispatcher_)->async_dispatcher());

    timer_ = fbl::MakeRefCounted<FakeTimer>();

    auto hci_endpoints = fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci>::Create();
    hci_server_.emplace(hci_.get(), std::move(hci_endpoints.server));
    auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_device::Device>::Create();
    auto usb_endpoints = fidl::Endpoints<fuchsia_hardware_usb::Usb>::Create();
    auto result = fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(), [&]() {
      device_ = fbl::MakeRefCounted<UsbDevice>(
          ddk::UsbHciProtocolClient(hci_->proto()), std::move(hci_endpoints.client), kDeviceId,
          kHubId, kDeviceSpeed, timer_, (*dispatcher_)->async_dispatcher());
      ASSERT_OK(device_->Init());
      // Connect the same way a devfs client would.
      device_->ServeDevfs(std::move(endpoints.server));
      device_->BindUsbServer((*dispatcher_)->async_dispatcher(), std::move(usb_endpoints.server));
    });
    EXPECT_TRUE(result.is_ok());
    fidl_.Bind(std::move(endpoints.client));
    usb_fidl_.Bind(std::move(usb_endpoints.client));
  }

  void TearDown() override {
    hci_->ClearHooks();
    timer_->set_timeout_handler(nullptr);
    // The device must be destroyed on its dispatcher.
    ResetDevice();
    hci_server_.reset();
    hci_.reset();
    dispatcher_.reset();
  }

  void ResetDevice() {
    auto result =
        fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(), [&]() { device_.reset(); });
    EXPECT_TRUE(result.is_ok());
  }

  void StopCallbackDispatcher() {
    auto result = fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(),
                                           [&]() { device_->StopCallbackDispatcher(); });
    EXPECT_TRUE(result.is_ok());
  }

  size_t GetEndpointPendingCount(uint8_t ep_address) {
    auto* ep = device_->GetEndpoint(ep_address);
    ZX_ASSERT(ep != nullptr);
    fbl::AutoLock lock(&ep->lock);
    return ep->pending_reqs.size();
  }

  void CancelAll() { ASSERT_OK(device_->UsbCancelAll(1)); }

  size_t get_parent_request_size() { return device_->UsbGetRequestSize(); }

  // Fetch the Banjo protocols the same way a child driver would, through the compat callbacks.
  static ddk::UsbProtocolClient GetUsbProtocol(UsbDevice& device) {
    compat::DeviceServer::GenericProtocol generic = device.usb_banjo_server_.callback()();
    usb_protocol_t usb = {
        .ops = static_cast<const usb_protocol_ops_t*>(generic.ops),
        .ctx = generic.ctx,
    };
    return ddk::UsbProtocolClient(&usb);
  }

  ddk::UsbProtocolClient get_usb_protocol() { return GetUsbProtocol(*device_); }

  ddk::UsbBusProtocolClient get_usb_bus_protocol() {
    compat::DeviceServer::GenericProtocol generic = device_->usb_bus_banjo_server_.callback()();
    usb_bus_protocol_t usb_bus = {
        .ops = static_cast<const usb_bus_protocol_ops_t*>(generic.ops),
        .ctx = generic.ctx,
    };
    return ddk::UsbBusProtocolClient(&usb_bus);
  }

  void set_custom_control_handling(bool enabled) { hci_->set_custom_control_handling(enabled); }
  usb::BorrowedRequestQueue<void> get_pending_requests() { return hci_->pending_requests(); }
  uint8_t get_configuration() { return hci_->configuration(); }

  void set_enable_endpoint_hook(
      fit::function<zx_status_t(uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
                                const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable)>
          hook) {
    hci_->set_enable_endpoint_hook(std::move(hook));
  }

  void set_timeout_handler(fit::function<zx_status_t(sync_completion_t*, zx_duration_t)> handler) {
    timer_->set_timeout_handler(std::move(handler));
  }

  bool get_device_reset() { return hci_->device_reset(); }
  uint8_t get_reset_endpoint() { return hci_->reset_endpoint(); }
  void SetEmptyState(bool should_return_empty) { hci_->SetEmptyState(should_return_empty); }
  void SetErrorState(zx_status_t error) { hci_->SetErrorState(error); }
  FakeHci& hci() { return *hci_; }
  FakeTimer& timer() { return *timer_; }

 protected:
  std::unique_ptr<fdf::UnownedSynchronizedDispatcher> dispatcher_;

 private:
  fdf_testing::ScopedGlobalLogger logger_;
  fbl::RefPtr<FakeTimer> timer_;
  fidl::WireSyncClient<fuchsia_hardware_usb_device::Device> fidl_;
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb> usb_fidl_;
  std::unique_ptr<FakeHci> hci_;
  std::optional<ScopedHciServer> hci_server_;
  fbl::RefPtr<UsbDevice> device_;
};

// CancelAll-specific test

TEST_F(DeviceTest, CancelAllCancelsAllRequestsThenReturns) {
  using Request = usb::CallbackRequest<sizeof(max_align_t)>;
  std::atomic<size_t> completed = 0;
  for (size_t i = 0; i < 500; i++) {
    std::optional<Request> request;
    Request::Alloc(&request, 0, 1, get_parent_request_size(),
                   [&](Request request) { completed++; });
    request->Queue(get_usb_protocol());
  }
  CancelAll();
  ASSERT_EQ(completed.load(), 500);
}

// USB protocol tests
TEST_F(DeviceTest, ControlOut) {
  auto usb = get_usb_protocol();
  uint8_t const_data[5];
  for (size_t i = 0; i < 5; i++) {
    const_data[i] = static_cast<uint8_t>(i);
  }
  set_custom_control_handling(true);
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    EXPECT_EQ(duration, 9001);
    auto request = hci().WaitForPendingRequest();
    EXPECT_TRUE(request.has_value());
    EXPECT_EQ(request->request()->header.ep_address, 0);
    EXPECT_EQ(request->request()->header.length, sizeof(const_data));
    void* mapped_data;
    request->Mmap(&mapped_data);
    EXPECT_EQ(0, memcmp(mapped_data, const_data, sizeof(const_data)));
    EXPECT_EQ(request->request()->setup.bm_request_type, 5);
    EXPECT_EQ(request->request()->setup.b_request, 97);
    EXPECT_EQ(request->request()->setup.w_value, 8);
    EXPECT_EQ(request->request()->setup.w_index, 12);

    request->Complete(ZX_OK, sizeof(const_data));
    return sync_completion_wait(completion, ZX_TIME_INFINITE);
  });
  ASSERT_OK(usb.ControlOut(5, 97, 8, 12, 9001, const_data, sizeof(const_data)));
}

TEST_F(DeviceTest, ControlIn) {
  auto usb = get_usb_protocol();
  uint8_t const_data[5];
  for (size_t i = 0; i < 5; i++) {
    const_data[i] = static_cast<uint8_t>(i);
  }
  set_custom_control_handling(true);
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    EXPECT_EQ(duration, 9001);
    auto request = hci().WaitForPendingRequest();
    EXPECT_TRUE(request.has_value());
    EXPECT_EQ(request->request()->header.ep_address, 0);
    EXPECT_EQ(request->request()->header.length, sizeof(const_data));
    void* mapped_data;
    request->Mmap(&mapped_data);
    memcpy(mapped_data, const_data, sizeof(const_data));
    EXPECT_EQ(request->request()->setup.bm_request_type, 5 | fdescriptor::EndpointDirection::kIn);
    EXPECT_EQ(request->request()->setup.b_request, 97);
    EXPECT_EQ(request->request()->setup.w_value, 8);
    EXPECT_EQ(request->request()->setup.w_index, 12);

    request->Complete(ZX_OK, sizeof(const_data));
    return sync_completion_wait(completion, ZX_TIME_INFINITE);
  });
  uint8_t buffer[5];
  size_t actual;
  ASSERT_OK(usb.ControlIn(5 | fdescriptor::EndpointDirection::kIn, 97, 8, 12, 9001, buffer,
                          sizeof(buffer), &actual));
  ASSERT_EQ(0, memcmp(buffer, const_data, sizeof(buffer)));
}

TEST_F(DeviceTest, RequestQueue) {
  auto usb = get_usb_protocol();
  using Request = usb::CallbackRequest<sizeof(max_align_t)>;
  std::optional<Request> request;
  sync_completion_t completion;
  usb_request_t* request_ptr;
  Request::Alloc(&request, 0, 1, get_parent_request_size(), [&](Request owned_request) {
    ASSERT_EQ(owned_request.request(), request_ptr);
    sync_completion_signal(&completion);
  });
  request_ptr = request->request();
  request->Queue(usb);
  auto requests = get_pending_requests();
  auto usb_request = requests.pop();
  usb_request->Complete(ZX_OK, 0);
  sync_completion_wait(&completion, ZX_TIME_INFINITE);
}

TEST_F(DeviceTest, DestructionCancelsPendingHciRequestsWithoutClientCallback) {
  auto usb = get_usb_protocol();

  std::optional<usb::Request<>> out_req;
  std::optional<usb::Request<>> in_req;
  ASSERT_OK(usb::Request<>::Alloc(&out_req, 0, 0x01, get_parent_request_size()));
  ASSERT_OK(usb::Request<>::Alloc(&in_req, 0, 0x82, get_parent_request_size()));

  bool callback_called = false;
  usb_request_complete_callback_t complete_cb = {
      .callback = [](void* ctx, usb_request_t*) { *static_cast<bool*>(ctx) = true; },
      .ctx = &callback_called,
  };
  usb.RequestQueue(out_req->request(), &complete_cb);
  usb.RequestQueue(in_req->request(), &complete_cb);

  // Destroying the device must cancel both endpoints in the HCI without invoking client callbacks.
  ResetDevice();

  EXPECT_TRUE(get_pending_requests().is_empty());
  EXPECT_FALSE(callback_called);
}

TEST_F(DeviceTest, StopCallbackDispatcherDrainsPendingRequestsWhenCancelAllFails) {
  auto usb = get_usb_protocol();

  std::optional<usb::Request<>> out_req;
  std::optional<usb::Request<>> in_req;
  ASSERT_OK(usb::Request<>::Alloc(&out_req, 0, 0x01, get_parent_request_size()));
  ASSERT_OK(usb::Request<>::Alloc(&in_req, 0, 0x82, get_parent_request_size()));

  bool callback_called = false;
  usb_request_complete_callback_t complete_cb = {
      .callback = [](void* ctx, usb_request_t*) { *static_cast<bool*>(ctx) = true; },
      .ctx = &callback_called,
  };
  usb.RequestQueue(out_req->request(), &complete_cb);
  usb.RequestQueue(in_req->request(), &complete_cb);
  EXPECT_EQ(GetEndpointPendingCount(0x01), 1u);
  EXPECT_EQ(GetEndpointPendingCount(0x82), 1u);

  hci().set_cancel_all_status(ZX_ERR_IO_NOT_PRESENT);
  StopCallbackDispatcher();

  EXPECT_EQ(GetEndpointPendingCount(0x01), 0u);
  EXPECT_EQ(GetEndpointPendingCount(0x82), 0u);
  EXPECT_FALSE(callback_called);

  // Drop the uncompleted requests from FakeHci and free the client requests before ~UsbDevice()
  // runs to verify no dangling intrusive nodes remain in Endpoint::pending_reqs.
  auto hci_reqs = get_pending_requests();
  for (auto req = hci_reqs.pop(); req; req = hci_reqs.pop()) {
    std::ignore = req->take();
  }
  out_req.reset();
  in_req.reset();
  ResetDevice();
}

TEST_F(DeviceTest, GetSpeed) {
  auto usb = get_usb_protocol();
  ASSERT_EQ(usb.GetSpeed(), kDeviceSpeed);
}

TEST_F(DeviceTest, SetInterface) {
  auto usb = get_usb_protocol();
  set_custom_control_handling(true);
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    EXPECT_EQ(duration, ZX_TIME_INFINITE);
    auto request = hci().WaitForPendingRequest();
    EXPECT_TRUE(request.has_value());
    EXPECT_EQ(request->request()->header.ep_address, 0);
    EXPECT_EQ(request->request()->setup.bm_request_type, kStandardInterfaceOut);
    EXPECT_EQ(request->request()->setup.b_request, fdescriptor::StandardRequest::kSetInterface);
    EXPECT_EQ(request->request()->setup.w_value, 5);
    EXPECT_EQ(request->request()->setup.w_index, 98);
    request->Complete(ZX_OK, 0);
    return sync_completion_wait(completion, ZX_TIME_INFINITE);
  });
  usb.SetInterface(98, 5);
}

TEST_F(DeviceTest, GetConfiguration) {
  auto usb = get_usb_protocol();
  ASSERT_EQ(usb.GetConfiguration(), 1);
}

TEST_F(DeviceTest, SetConfiguration) {
  auto usb = get_usb_protocol();
  ASSERT_OK(usb.SetConfiguration(2));
  ASSERT_EQ(get_configuration(), 2);
}

TEST_F(DeviceTest, EnableEndpoint) {
  auto usb = get_usb_protocol();
  usb_endpoint_descriptor_t epdesc;
  usb_ss_ep_comp_descriptor_t ss;
  set_enable_endpoint_hook([&](uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
                               const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable) {
    EXPECT_EQ(device_id, kDeviceId);
    EXPECT_EQ(ep_desc, &epdesc);
    EXPECT_EQ(ss_com_desc, &ss);
    EXPECT_TRUE(enable);
    return ZX_OK;
  });
  ASSERT_OK(usb.EnableEndpoint(&epdesc, &ss, true));
}

TEST_F(DeviceTest, ResetEndpoint) {
  auto usb = get_usb_protocol();
  ASSERT_OK(usb.ResetEndpoint(97));
  ASSERT_EQ(get_reset_endpoint(), 97);
}

TEST_F(DeviceTest, ResetDevice) {
  auto usb = get_usb_protocol();
  ASSERT_OK(usb.ResetDevice());
  ASSERT_TRUE(get_device_reset());
}

TEST_F(DeviceTest, GetMaxTransferSize) {
  auto usb = get_usb_protocol();
  ASSERT_EQ(usb.GetMaxTransferSize(kTransferSizeEndpoint), kMaxTransferSize);
}

TEST_F(DeviceTest, GetDeviceId) {
  auto usb = get_usb_protocol();
  ASSERT_EQ(usb.GetDeviceId(), kDeviceId);
}

TEST_F(DeviceTest, GetDeviceDescriptor) {
  auto usb = get_usb_protocol();
  usb_device_descriptor_t descriptor;
  usb.GetDeviceDescriptor(&descriptor);
  ASSERT_EQ(descriptor.id_vendor, kVendorId);
  ASSERT_EQ(descriptor.id_product, kProductId);
  ASSERT_EQ(descriptor.b_device_class, kDeviceClass);
  ASSERT_EQ(descriptor.b_device_sub_class, kDeviceSubclass);
  ASSERT_EQ(descriptor.b_device_protocol, kDeviceProtocol);
}

TEST_F(DeviceTest, GetConfigurationDescriptorLength) {
  auto usb = get_usb_protocol();
  size_t length;
  ASSERT_OK(usb.GetConfigurationDescriptorLength(1, &length));
  ASSERT_EQ(length, sizeof(usb_configuration_descriptor_t));
}

TEST_F(DeviceTest, GetConfigurationDescriptor) {
  auto usb = get_usb_protocol();
  usb_configuration_descriptor_t descriptor;
  size_t actual;
  ASSERT_OK(usb.GetConfigurationDescriptor(1, reinterpret_cast<uint8_t*>(&descriptor),
                                           sizeof(descriptor), &actual));
  ASSERT_EQ(actual, sizeof(descriptor));
  ASSERT_EQ(descriptor.b_configuration_value, 1);
  ASSERT_EQ(descriptor.w_total_length, sizeof(descriptor));
}

TEST_F(DeviceTest, GetDescriptorsLength) {
  auto usb = get_usb_protocol();
  ASSERT_EQ(usb.GetDescriptorsLength(), sizeof(usb_configuration_descriptor_t));
}

TEST_F(DeviceTest, GetDescriptors) {
  auto usb = get_usb_protocol();
  usb_configuration_descriptor_t descriptor;
  size_t actual;
  usb.GetDescriptors(reinterpret_cast<uint8_t*>(&descriptor), sizeof(descriptor), &actual);
  ASSERT_EQ(actual, sizeof(descriptor));
  ASSERT_EQ(descriptor.b_configuration_value, 1);
  ASSERT_EQ(descriptor.w_total_length, sizeof(descriptor));
}

TEST_F(DeviceTest, GetCurrentFrame) {
  auto usb = get_usb_protocol();
  ASSERT_EQ(usb.GetCurrentFrame(), kCurrentFrame);
}

TEST_F(DeviceTest, GetRequestSize) {
  auto usb = get_usb_protocol();
  ASSERT_EQ(usb.GetRequestSize(), kRequestSize);
}

TEST_F(DeviceTest, FidlGetSpeed) {
  auto& fidl = get_fidl();
  auto result = fidl->GetDeviceSpeed();
  ASSERT_TRUE(result.ok());
  ASSERT_EQ(result.value().speed, kDeviceSpeed);
}

TEST_F(DeviceTest, FidlGetDescriptor) {
  auto& fidl = get_fidl();
  auto result = fidl->GetDeviceDescriptor();
  usb_device_descriptor_t* descriptor =
      reinterpret_cast<usb_device_descriptor_t*>(result.value().desc.data());
  ASSERT_EQ(descriptor->id_vendor, kVendorId);
  ASSERT_EQ(descriptor->id_product, kProductId);
  ASSERT_EQ(descriptor->b_device_class, kDeviceClass);
  ASSERT_EQ(descriptor->b_device_sub_class, kDeviceSubclass);
  ASSERT_EQ(descriptor->b_device_protocol, kDeviceProtocol);
}

TEST_F(DeviceTest, FidlGetConfigurationDescriptorSize) {
  auto& fidl = get_fidl();
  auto result = fidl->GetConfigurationDescriptorSize(1);
  ASSERT_TRUE(result.ok());
  ASSERT_OK(result.value().s);
  ASSERT_EQ(result.value().size, sizeof(usb_configuration_descriptor_t));
}

TEST_F(DeviceTest, FidlGetConfigurationDescriptorSize_Nullptr) {
  auto& fidl = get_fidl();
  auto result = fidl->GetConfigurationDescriptorSize(99);  // <-- intentionally bad index.
  ASSERT_TRUE(result.ok());
  ASSERT_EQ(result.value().s, ZX_ERR_INVALID_ARGS);
  ASSERT_EQ(result.value().size, 0);
}

TEST_F(DeviceTest, FidlGetConfigurationDescriptor) {
  auto& fidl = get_fidl();
  const usb_configuration_descriptor_t* descriptor;
  auto result = fidl->GetConfigurationDescriptor(1);
  ASSERT_TRUE(result.ok());
  ASSERT_OK(result.value().s);
  ASSERT_EQ(result.value().desc.size(), sizeof(*descriptor));
  descriptor = reinterpret_cast<const usb_configuration_descriptor_t*>(result.value().desc.data());
  ASSERT_EQ(descriptor->b_configuration_value, 1);
  ASSERT_EQ(descriptor->w_total_length, sizeof(*descriptor));
}

TEST_F(DeviceTest, FidlGetStringDescriptor_Empty) {
  auto& fidl = get_fidl();
  char golden[128];
  size_t dest_len = 128;
  utf16_to_utf8(reinterpret_cast<const uint16_t*>(kStringDescriptors[0][0]), 7,
                reinterpret_cast<uint8_t*>(golden), &dest_len);
  SetEmptyState(true);
  auto result = fidl->GetStringDescriptor(1, MakeConstant<uint16_t, 2>("EN"));
  ASSERT_TRUE(result.value().desc.empty());
  ASSERT_EQ(result.value().s, ZX_ERR_INTERNAL);
}

TEST_F(DeviceTest, FidlGetStringDescriptor) {
  auto& fidl = get_fidl();
  char golden[128];
  {
    size_t dest_len = 128;
    utf16_to_utf8(reinterpret_cast<const uint16_t*>(kStringDescriptors[0][0]), 7,
                  reinterpret_cast<uint8_t*>(golden), &dest_len);
    auto expected = MakeConstant<uint16_t, 2>("EN");
    auto result = fidl->GetStringDescriptor(1, MakeConstant<uint16_t, 2>("EN"));
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value().s);
    ASSERT_EQ(result.value().actual_lang_id, expected);
    ASSERT_EQ(result.value().desc.size(), dest_len);  // this is way off for some reason
    ASSERT_EQ(memcmp(result.value().desc.data(), golden, dest_len), 0);
  }

  {
    size_t dest_len = 128;
    utf16_to_utf8(reinterpret_cast<const uint16_t*>(kStringDescriptors[0][1]), 6,
                  reinterpret_cast<uint8_t*>(golden), &dest_len);
    auto expected = MakeConstant<uint16_t, 2>("ES");
    auto result = fidl->GetStringDescriptor(1, MakeConstant<uint16_t, 2>("ES"));
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value().s);
    ASSERT_EQ(result.value().actual_lang_id, expected);
    ASSERT_EQ(result.value().desc.size(), dest_len);
    ASSERT_EQ(memcmp(result.value().desc.data(), golden, dest_len), 0);
  }

  {
    size_t dest_len = 128;
    utf16_to_utf8(reinterpret_cast<const uint16_t*>(kStringDescriptors[1][0]), 6,
                  reinterpret_cast<uint8_t*>(golden), &dest_len);
    auto expected = MakeConstant<uint16_t, 2>("EN");
    auto result = fidl->GetStringDescriptor(2, MakeConstant<uint16_t, 2>("EN"));
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value().s);
    ASSERT_EQ(result.value().actual_lang_id, expected);
    ASSERT_EQ(result.value().desc.size(), dest_len);
    ASSERT_EQ(memcmp(result.value().desc.data(), golden, dest_len), 0);
  }

  {
    size_t dest_len = 128;
    utf16_to_utf8(reinterpret_cast<const uint16_t*>(kStringDescriptors[1][1]), 11,
                  reinterpret_cast<uint8_t*>(golden), &dest_len);
    auto expected = MakeConstant<uint16_t, 2>("ES");
    auto result = fidl->GetStringDescriptor(2, MakeConstant<uint16_t, 2>("ES"));
    ASSERT_TRUE(result.ok());
    ASSERT_OK(result.value().s);
    ASSERT_EQ(result.value().actual_lang_id, expected);
    ASSERT_EQ(result.value().desc.size(), dest_len);
    ASSERT_EQ(memcmp(result.value().desc.data(), golden, dest_len), 0);
  }
}

TEST_F(DeviceTest, UsbGetStringDescriptor_BufferTooSmall) {
  auto& device = get_device();
  uint16_t lang_id[2];
  uint8_t desc[128];
  size_t actual;

  // The value here is intentionally chosen to be undersized.
  size_t small = 3;

  zx_status_t status = device.UsbGetStringDescriptor(
      1, 1, lang_id, reinterpret_cast<uint8_t*>(&desc), small, &actual);

  EXPECT_EQ(status, ZX_ERR_BUFFER_TOO_SMALL);
  EXPECT_GT(actual, small);
}

TEST_F(DeviceTest, UsbGetStringDescriptor_ErrorHandling) {
  auto& device = get_device();
  uint16_t lang_id[2] = {};
  uint8_t desc[512] = {};
  size_t actual = 0;

  SetErrorState(ZX_ERR_TIMED_OUT);
  zx_status_t status = device.UsbGetStringDescriptor(0, 0, lang_id, desc, sizeof(desc), &actual);
  EXPECT_EQ(status, ZX_ERR_TIMED_OUT);
  EXPECT_EQ(actual, 0u);

  SetErrorState(ZX_OK);
  status = device.UsbGetStringDescriptor(0, 0, lang_id, desc, sizeof(desc), &actual);
  EXPECT_OK(status);
  EXPECT_EQ(actual, 4u);
}

TEST_F(DeviceTest, FidlSetInterface) {
  auto& fidl = get_fidl();
  set_custom_control_handling(true);
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    EXPECT_EQ(duration, ZX_TIME_INFINITE);
    auto request = hci().WaitForPendingRequest();
    EXPECT_TRUE(request.has_value());
    EXPECT_EQ(request->request()->header.ep_address, 0);
    EXPECT_EQ(request->request()->setup.bm_request_type, kStandardInterfaceOut);
    EXPECT_EQ(request->request()->setup.b_request, fdescriptor::StandardRequest::kSetInterface);
    EXPECT_EQ(request->request()->setup.w_value, 5);
    EXPECT_EQ(request->request()->setup.w_index, 98);
    request->Complete(ZX_OK, 0);
    return sync_completion_wait(completion, ZX_TIME_INFINITE);
  });
  auto result = fidl->SetInterface(98, 5);
  ASSERT_TRUE(result.ok());
  ASSERT_OK(result.value().s);
}

TEST_F(DeviceTest, FidlGetDeviceId) {
  auto& fidl = get_fidl();
  auto result = fidl->GetDeviceId();
  ASSERT_TRUE(result.ok());
  ASSERT_EQ(result.value().device_id, kDeviceId);
}

TEST_F(DeviceTest, FidlGetHubDeviceId) {
  auto& fidl = get_fidl();
  auto result = fidl->GetHubDeviceId();
  ASSERT_TRUE(result.ok());
  ASSERT_EQ(result.value().hub_device_id, kHubId);
}

// USB Bus protocol tests. The protocol is served per device, so hub operations must target
// this device's ID.
TEST_F(DeviceTest, UsbBusConfigureHubUsesDeviceId) {
  auto bus = get_usb_bus_protocol();
  usb_hub_descriptor_t desc = {};
  ASSERT_OK(bus.ConfigureHub(USB_SPEED_HIGH, &desc, false));
  ASSERT_EQ(hci().configured_hub_id(), kDeviceId);
}

TEST_F(DeviceTest, UsbBusDeviceAddedUsesDeviceId) {
  auto bus = get_usb_bus_protocol();
  ASSERT_OK(bus.DeviceAdded(3, USB_SPEED_HIGH));
  ASSERT_EQ(hci().hub_device_added(), std::make_pair(kDeviceId, uint32_t{3}));
}

TEST_F(DeviceTest, UsbBusDeviceRemovedUsesDeviceId) {
  auto bus = get_usb_bus_protocol();
  ASSERT_OK(bus.DeviceRemoved(4));
  ASSERT_EQ(hci().hub_device_removed(), std::make_pair(kDeviceId, uint32_t{4}));
}

class FakeHubInterface : public ddk::UsbHubInterfaceProtocol<FakeHubInterface> {
 public:
  zx_status_t UsbHubInterfaceResetPort(uint32_t port) {
    reset_port_ = port;
    return ZX_OK;
  }
  const usb_hub_interface_protocol_ops_t* ops() const { return &usb_hub_interface_protocol_ops_; }
  std::optional<uint32_t> reset_port() const { return reset_port_; }

 private:
  std::optional<uint32_t> reset_port_;
};

TEST_F(DeviceTest, UsbBusSetHubInterface) {
  auto& device = get_device();
  // No hub interface registered yet.
  ASSERT_EQ(device.HubResetPort(1), ZX_ERR_BAD_STATE);

  FakeHubInterface hub;
  auto bus = get_usb_bus_protocol();
  ASSERT_OK(bus.SetHubInterface(&hub, hub.ops()));
  ASSERT_OK(device.HubResetPort(7));
  ASSERT_EQ(hub.reset_port(), 7u);

  // Clear the interface so the device does not retain a pointer to |hub|.
  ASSERT_OK(bus.SetHubInterface(nullptr, nullptr));
  ASSERT_EQ(device.HubResetPort(1), ZX_ERR_BAD_STATE);
}

TEST_F(DeviceTest, FidlGetConfiguration) {
  auto& fidl = get_fidl();
  auto result = fidl->GetConfiguration();
  ASSERT_TRUE(result.ok());
  ASSERT_EQ(result.value().configuration, 1);
}

TEST_F(DeviceTest, FidlSetConfiguration) {
  auto& fidl = get_fidl();
  auto result = fidl->SetConfiguration(2);
  ASSERT_TRUE(result.ok());
  ASSERT_OK(result.value().s);
  ASSERT_EQ(get_configuration(), 2);
}

TEST_F(DeviceTest, ReinitializeWithoutResettingFails) {
  auto& device = get_device();
  EXPECT_EQ(device.Reinitialize(), ZX_ERR_BAD_STATE);
}

namespace {

// NOLINTBEGIN(readability-suspicious-call-argument): zxtest macro expands with swapped argument
// names in comparison lambda.

TEST_F(DeviceTest, UsbServiceGetDeviceSpeed) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetDeviceSpeed> speed_res =
      usb_fidl->GetDeviceSpeed();
  ASSERT_TRUE(speed_res.ok());
  EXPECT_EQ(speed_res.value().speed, static_cast<fdescriptor::wire::UsbSpeed>(kDeviceSpeed));
}

TEST_F(DeviceTest, UsbServiceGetDeviceId) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetDeviceId> id_res = usb_fidl->GetDeviceId();
  ASSERT_TRUE(id_res.ok());
  EXPECT_EQ(id_res.value().device_id, kDeviceId);
}

TEST_F(DeviceTest, UsbServiceGetDeviceDescriptor) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetDeviceDescriptor> desc_res =
      usb_fidl->GetDeviceDescriptor();
  ASSERT_TRUE(desc_res.ok());
  const fdescriptor::wire::UsbDeviceDescriptor& dev_desc = desc_res.value().descriptor;
  EXPECT_EQ(dev_desc.b_length, sizeof(usb_device_descriptor_t));
  EXPECT_EQ(dev_desc.b_descriptor_type, static_cast<uint8_t>(fdescriptor::DescriptorType::kDevice));
  EXPECT_EQ(dev_desc.id_vendor, kVendorId);
  EXPECT_EQ(dev_desc.id_product, kProductId);
  EXPECT_EQ(dev_desc.b_device_class, kDeviceClass);
  EXPECT_EQ(dev_desc.b_device_sub_class, kDeviceSubclass);
  EXPECT_EQ(dev_desc.b_device_protocol, kDeviceProtocol);
}

TEST_F(DeviceTest, UsbServiceGetConfigurationDescriptor) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetConfigurationDescriptor> cfg_res =
      usb_fidl->GetConfigurationDescriptor(1);
  ASSERT_TRUE(cfg_res.ok());
  ASSERT_TRUE(cfg_res->is_ok());
  ASSERT_EQ(cfg_res->value()->descriptor.size(), sizeof(usb_configuration_descriptor_t));
  const auto* cfg_desc =
      reinterpret_cast<const usb_configuration_descriptor_t*>(cfg_res->value()->descriptor.data());
  EXPECT_EQ(cfg_desc->b_length, sizeof(usb_configuration_descriptor_t));
  EXPECT_EQ(cfg_desc->b_descriptor_type,
            static_cast<uint8_t>(fdescriptor::DescriptorType::kConfiguration));
  EXPECT_EQ(cfg_desc->w_total_length, sizeof(usb_configuration_descriptor_t));
  EXPECT_EQ(cfg_desc->b_configuration_value, 1);
}

TEST_F(DeviceTest, UsbServiceGetConfigurationDescriptorInvalid) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetConfigurationDescriptor> bad_cfg_res =
      usb_fidl->GetConfigurationDescriptor(99);
  ASSERT_TRUE(bad_cfg_res.ok());
  ASSERT_TRUE(bad_cfg_res->is_error());
  EXPECT_EQ(bad_cfg_res->error_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(DeviceTest, UsbServiceGetDescriptors) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  const size_t queued_before = hci().request_queue_count();
  fidl::WireResult<fuchsia_hardware_usb::Usb::GetDescriptors> desc_res = usb_fidl->GetDescriptors();
  ASSERT_TRUE(desc_res.ok());
  ASSERT_TRUE(desc_res->is_ok());
  EXPECT_EQ(hci().request_queue_count(), queued_before);

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetConfigurationDescriptor> cfg1_res =
      usb_fidl->GetConfigurationDescriptor(1);
  ASSERT_TRUE(cfg1_res.ok());
  ASSERT_TRUE(cfg1_res->is_ok());
  ASSERT_EQ(desc_res->value()->descriptors.size(), cfg1_res->value()->descriptor.size());
  EXPECT_BYTES_EQ(desc_res->value()->descriptors.data(), cfg1_res->value()->descriptor.data(),
                  cfg1_res->value()->descriptor.size());

  // Switching the active configuration updates the bytes returned by GetDescriptors.
  fidl::WireResult<fuchsia_hardware_usb::Usb::SetConfiguration> set_cfg_res =
      usb_fidl->SetConfiguration(2);
  ASSERT_TRUE(set_cfg_res.ok());
  ASSERT_TRUE(set_cfg_res->is_ok());

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetDescriptors> desc2_res =
      usb_fidl->GetDescriptors();
  ASSERT_TRUE(desc2_res.ok());
  ASSERT_TRUE(desc2_res->is_ok());

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetConfigurationDescriptor> cfg2_res =
      usb_fidl->GetConfigurationDescriptor(2);
  ASSERT_TRUE(cfg2_res.ok());
  ASSERT_TRUE(cfg2_res->is_ok());
  ASSERT_EQ(desc2_res->value()->descriptors.size(), cfg2_res->value()->descriptor.size());
  EXPECT_BYTES_EQ(desc2_res->value()->descriptors.data(), cfg2_res->value()->descriptor.data(),
                  cfg2_res->value()->descriptor.size());
}

TEST_F(DeviceTest, UsbServiceGetStringDescriptorZeroRejectedWithoutTransfer) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  const size_t queued_before = hci().request_queue_count();
  for (uint16_t lang_id : {uint16_t{0}, MakeConstant<uint16_t, 2>("EN")}) {
    fidl::WireResult<fuchsia_hardware_usb::Usb::GetStringDescriptor> res =
        usb_fidl->GetStringDescriptor(0, lang_id);
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_INVALID_ARGS);
  }
  EXPECT_EQ(hci().request_queue_count(), queued_before);
}

TEST_F(DeviceTest, UsbServiceGetStringDescriptor) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();
  constexpr uint16_t kLangEn = MakeConstant<uint16_t, 2>("EN");
  constexpr uint16_t kLangEs = MakeConstant<uint16_t, 2>("ES");
  constexpr uint16_t kLangFr = MakeConstant<uint16_t, 2>("FR");

  struct Case {
    uint8_t desc_id;
    uint16_t requested_lang_id;
    uint16_t expected_lang_id;
    std::string_view expected_text;
  };
  constexpr Case kCases[] = {
      {.desc_id = 1,
       .requested_lang_id = kLangEn,
       .expected_lang_id = kLangEn,
       .expected_text = "Fuchsia"},
      {.desc_id = 1,
       .requested_lang_id = kLangEs,
       .expected_lang_id = kLangEs,
       .expected_text = "Fucsia"},
      {.desc_id = 2,
       .requested_lang_id = kLangEs,
       .expected_lang_id = kLangEs,
       .expected_text = "Dispositivo"},
      // Unlisted language ID and 0 both fall back to the first supported language ("EN").
      {.desc_id = 1,
       .requested_lang_id = kLangFr,
       .expected_lang_id = kLangEn,
       .expected_text = "Fuchsia"},
      {.desc_id = 1,
       .requested_lang_id = 0,
       .expected_lang_id = kLangEn,
       .expected_text = "Fuchsia"},
  };
  for (const Case& tc : kCases) {
    fidl::WireResult<fuchsia_hardware_usb::Usb::GetStringDescriptor> res =
        usb_fidl->GetStringDescriptor(tc.desc_id, tc.requested_lang_id);
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_ok());
    EXPECT_EQ(res->value()->actual_lang_id, tc.expected_lang_id);
    EXPECT_EQ(std::string_view(res->value()->descriptor.data(), res->value()->descriptor.size()),
              tc.expected_text);
  }
}

TEST_F(DeviceTest, UsbServiceGetStringDescriptorEncoding) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();
  constexpr uint16_t kLangEn = MakeConstant<uint16_t, 2>("EN");
  constexpr uint8_t kStringType = fidl::ToUnderlying(fdescriptor::DescriptorType::kString);

  // Populate the cached language ID table before intercepting EP0 control transfers.
  fidl::WireResult<fuchsia_hardware_usb::Usb::GetStringDescriptor> warm =
      usb_fidl->GetStringDescriptor(1, kLangEn);
  ASSERT_TRUE(warm.ok());
  ASSERT_TRUE(warm->is_ok());

  set_custom_control_handling(true);
  auto restore_control = fit::defer([&] {
    set_timeout_handler(nullptr);
    set_custom_control_handling(false);
  });

  auto fetch_raw = [&](const std::vector<uint8_t>& raw) {
    set_timeout_handler([&](sync_completion_t* completion, zx_duration_t) {
      std::optional<usb::BorrowedRequest<void>> req = hci().WaitForPendingRequest();
      EXPECT_TRUE(req.has_value());
      if (req.has_value()) {
        if (raw.size() > req->request()->header.length) {
          EXPECT_LE(raw.size(), req->request()->header.length);
          std::move(*req).Complete(ZX_ERR_BUFFER_TOO_SMALL, 0);
        } else {
          void* mapped = nullptr;
          if (zx_status_t status = req->Mmap(&mapped); status == ZX_OK) {
            memcpy(mapped, raw.data(), raw.size());
            std::move(*req).Complete(ZX_OK, raw.size());
          } else {
            std::move(*req).Complete(status, 0);
          }
        }
      }
      return sync_completion_wait(completion, ZX_TIME_INFINITE);
    });
    return usb_fidl->GetStringDescriptor(1, kLangEn);
  };

  // Empty string (bLength == 2).
  {
    auto res = fetch_raw({2, kStringType});
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_ok());
    EXPECT_EQ(res->value()->actual_lang_id, kLangEn);
    EXPECT_TRUE(res->value()->descriptor.empty());
  }

  // Max-length 3-byte UTF-8 expansion: 126 * U+4E2D (254 raw bytes) -> 378 UTF-8 bytes.
  {
    constexpr size_t kMaxCodeUnits = 126;
    std::vector<uint8_t> raw;
    raw.reserve(2 + (kMaxCodeUnits * 2));
    raw.push_back(static_cast<uint8_t>(2 + (kMaxCodeUnits * 2)));
    raw.push_back(kStringType);
    std::string expected;
    expected.reserve(kMaxCodeUnits * 3);
    for (size_t i = 0; i < kMaxCodeUnits; ++i) {
      raw.push_back(0x2D);
      raw.push_back(0x4E);
      expected.append("\xE4\xB8\xAD", 3);
    }
    auto res = fetch_raw(raw);
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_ok());
    EXPECT_EQ(res->value()->actual_lang_id, kLangEn);
    EXPECT_EQ(res->value()->descriptor.size(), 378u);
    EXPECT_LE(res->value()->descriptor.size(), fuchsia_hardware_usb::kMaxStringDescLen);
    EXPECT_EQ(std::string_view(res->value()->descriptor.data(), res->value()->descriptor.size()),
              std::string_view(expected));
  }

  // Unpaired UTF-16 surrogate (0xD800) is replaced with U+FFFD so FIDL encoding succeeds and the
  // channel remains usable.
  {
    auto res = fetch_raw({8, kStringType, 'A', 0x00, 0x00, 0xD8, 'B', 0x00});
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_ok());
    EXPECT_EQ(res->value()->actual_lang_id, kLangEn);
    EXPECT_EQ(std::string_view(res->value()->descriptor.data(), res->value()->descriptor.size()),
              std::string_view("A\xEF\xBF\xBD"
                               "B",
                               5));

    fidl::WireResult<fuchsia_hardware_usb::Usb::GetDeviceId> ping = usb_fidl->GetDeviceId();
    ASSERT_TRUE(ping.ok());
    EXPECT_EQ(ping.value().device_id, kDeviceId);
  }
}

TEST_F(DeviceTest, UsbServiceGetStringDescriptorErrors) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();
  constexpr uint16_t kLangEn = MakeConstant<uint16_t, 2>("EN");

  // Warm up the cached language ID table so the error check exercises string descriptor fetch.
  fidl::WireResult<fuchsia_hardware_usb::Usb::GetStringDescriptor> warm =
      usb_fidl->GetStringDescriptor(1, kLangEn);
  ASSERT_TRUE(warm.ok());
  ASSERT_TRUE(warm->is_ok());

  SetErrorState(ZX_ERR_IO_REFUSED);
  auto res = usb_fidl->GetStringDescriptor(2, kLangEn);
  SetErrorState(ZX_OK);
  ASSERT_TRUE(res.ok());
  ASSERT_TRUE(res->is_error());
  EXPECT_EQ(res->error_value(), ZX_ERR_IO_REFUSED);
}

TEST_F(DeviceTest, UsbServiceGetConfiguration) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetConfiguration> get_cfg_res =
      usb_fidl->GetConfiguration();
  ASSERT_TRUE(get_cfg_res.ok());
  EXPECT_EQ(get_cfg_res.value().configuration, 1);
}

TEST_F(DeviceTest, UsbServiceSetConfiguration) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fidl::WireResult<fuchsia_hardware_usb::Usb::SetConfiguration> set_cfg_res =
      usb_fidl->SetConfiguration(2);
  ASSERT_TRUE(set_cfg_res.ok());
  EXPECT_TRUE(set_cfg_res->is_ok());
  EXPECT_EQ(get_configuration(), 2);

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetConfiguration> get_cfg_res =
      usb_fidl->GetConfiguration();
  ASSERT_TRUE(get_cfg_res.ok());
  EXPECT_EQ(get_cfg_res.value().configuration, 2);
}

TEST_F(DeviceTest, UsbServiceResetEndpoint) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fidl::WireResult<fuchsia_hardware_usb::Usb::ResetEndpoint> reset_ep_res =
      usb_fidl->ResetEndpoint(0x81);
  ASSERT_TRUE(reset_ep_res.ok());
  EXPECT_TRUE(reset_ep_res->is_ok());
  EXPECT_EQ(get_reset_endpoint(), 0x81);
}

TEST_F(DeviceTest, UsbServiceGetCurrentFrame) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetCurrentFrame> frame_res =
      usb_fidl->GetCurrentFrame();
  ASSERT_TRUE(frame_res.ok());
  EXPECT_EQ(frame_res.value().frame, kCurrentFrame);
}

TEST_F(DeviceTest, UsbServiceGetMaxTransferSize) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetMaxTransferSize> ep_res =
      usb_fidl->GetMaxTransferSize(kTransferSizeEndpoint);
  ASSERT_TRUE(ep_res.ok());
  ASSERT_TRUE(ep_res->is_ok());
  EXPECT_EQ(ep_res->value()->size, kMaxTransferSize);

  // Valid EP0 (0x00) where FakeHci reports 0 capacity returns ZX_ERR_IO_NOT_PRESENT.
  {
    fidl::WireResult<fuchsia_hardware_usb::Usb::GetMaxTransferSize> res =
        usb_fidl->GetMaxTransferSize(0x00);
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_IO_NOT_PRESENT);
  }

  // 0x80 and an address with reserved bits (0x70) set are rejected with ZX_ERR_INVALID_ARGS.
  for (uint8_t bad_ep : {uint8_t{0x80}, uint8_t{0x10}}) {
    fidl::WireResult<fuchsia_hardware_usb::Usb::GetMaxTransferSize> res =
        usb_fidl->GetMaxTransferSize(bad_ep);
    ASSERT_TRUE(res.ok(), "GetMaxTransferSize(0x%02x) transport failed", bad_ep);
    ASSERT_TRUE(res->is_error(), "GetMaxTransferSize(0x%02x) unexpectedly succeeded", bad_ep);
    EXPECT_EQ(res->error_value(), ZX_ERR_INVALID_ARGS);
  }
}

TEST_F(DeviceTest, UsbServiceSetInterface) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  set_custom_control_handling(true);
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    std::optional<usb::BorrowedRequest<void>> request = hci().WaitForPendingRequest();
    EXPECT_TRUE(request.has_value());
    EXPECT_EQ(request->request()->setup.b_request, fdescriptor::StandardRequest::kSetInterface);
    EXPECT_EQ(request->request()->setup.w_value, 3);
    EXPECT_EQ(request->request()->setup.w_index, 1);
    request->Complete(ZX_OK, 0);
    return sync_completion_wait(completion, ZX_TIME_INFINITE);
  });
  fidl::WireResult<fuchsia_hardware_usb::Usb::SetInterface> set_if_res =
      usb_fidl->SetInterface(1, 3);
  ASSERT_TRUE(set_if_res.ok());
  EXPECT_TRUE(set_if_res->is_ok());
}

TEST_F(DeviceTest, UsbServiceControlTransferIn) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fdescriptor::wire::UsbSetup in_setup{
      .bm_request_type = kStandardDeviceIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
      .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice, 0),
      .w_index = 0,
      .w_length = sizeof(usb_device_descriptor_t),
  };
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> in_res =
      usb_fidl->ControlTransfer(in_setup, ZX_SEC(5), {});
  ASSERT_TRUE(in_res.ok());
  ASSERT_TRUE(in_res->is_ok());
  ASSERT_EQ(in_res->value()->read_data.size(), sizeof(usb_device_descriptor_t));
  const auto* dev_desc =
      reinterpret_cast<const usb_device_descriptor_t*>(in_res->value()->read_data.data());
  EXPECT_EQ(dev_desc->b_length, sizeof(usb_device_descriptor_t));
  EXPECT_EQ(dev_desc->b_descriptor_type,
            static_cast<uint8_t>(fdescriptor::DescriptorType::kDevice));
  EXPECT_EQ(dev_desc->id_vendor, kVendorId);
  EXPECT_EQ(dev_desc->id_product, kProductId);
}

TEST_F(DeviceTest, UsbServiceControlTransferSetConfiguration) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  uint8_t out_payload[4] = {0x11, 0x22, 0x33, 0x44};
  fdescriptor::wire::UsbSetup out_setup{
      .bm_request_type = kStandardDeviceOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 2,
      .w_index = 0,
      .w_length = 0,
  };
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> out_res = usb_fidl->ControlTransfer(
      out_setup, ZX_SEC(5), fidl::VectorView<uint8_t>::FromExternal(out_payload, 0));
  ASSERT_TRUE(out_res.ok());
  EXPECT_TRUE(out_res->is_ok());
  EXPECT_EQ(get_configuration(), 2);
  // Verify usb-bus internal current_config_index_ state was also updated, not bypassed.
  EXPECT_EQ(get_usb_protocol().GetConfiguration(), 2);
}

TEST_F(DeviceTest, UsbServiceControlTransferTimeout) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  fdescriptor::wire::UsbSetup in_setup{
      .bm_request_type = kStandardDeviceIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
      .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice, 0),
      .w_index = 0,
      .w_length = sizeof(usb_device_descriptor_t),
  };

  // Verify ControlTransfer honors timeout_ns via waiter_ and cancels EP0 on timeout.
  set_custom_control_handling(true);
  bool timeout_observed = false;
  zx_duration_t observed_timeout = 0;
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) -> zx_status_t {
    if (!timeout_observed) {
      timeout_observed = true;
      observed_timeout = duration;
      return ZX_ERR_TIMED_OUT;
    }
    return sync_completion_wait(completion, duration);
  });
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> timeout_res =
      usb_fidl->ControlTransfer(in_setup, ZX_MSEC(250), {});
  ASSERT_TRUE(timeout_res.ok());
  EXPECT_TRUE(timeout_observed);
  EXPECT_EQ(observed_timeout, ZX_MSEC(250));
  ASSERT_TRUE(timeout_res->is_error());
  EXPECT_EQ(timeout_res->error_value(), ZX_ERR_TIMED_OUT);
  set_custom_control_handling(false);
}

TEST_F(DeviceTest, UsbServiceControlTransferValidation) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  uint8_t out_payload[4] = {0x11, 0x22, 0x33, 0x44};
  fdescriptor::wire::UsbSetup in_setup{
      .bm_request_type = kStandardDeviceIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
      .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice, 0),
      .w_index = 0,
      .w_length = sizeof(usb_device_descriptor_t),
  };

  // Mismatched OUT write_data size vs. setup.w_length is rejected.
  fdescriptor::wire::UsbSetup bad_out_setup{
      .bm_request_type = kVendorDeviceOut,
      .b_request = 0x42,
      .w_value = 0,
      .w_index = 0,
      .w_length = 2,
  };
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> bad_out_res =
      usb_fidl->ControlTransfer(bad_out_setup, ZX_SEC(5),
                                fidl::VectorView<uint8_t>::FromExternal(out_payload, 4));
  ASSERT_TRUE(bad_out_res.ok());
  ASSERT_TRUE(bad_out_res->is_error());
  EXPECT_EQ(bad_out_res->error_value(), ZX_ERR_INVALID_ARGS);

  // IN request with non-empty write_data is rejected.
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> bad_in_res =
      usb_fidl->ControlTransfer(in_setup, ZX_SEC(5),
                                fidl::VectorView<uint8_t>::FromExternal(out_payload, 4));
  ASSERT_TRUE(bad_in_res.ok());
  ASSERT_TRUE(bad_in_res->is_error());
  EXPECT_EQ(bad_in_res->error_value(), ZX_ERR_INVALID_ARGS);

  // IN request with w_length exceeding maximum limit is rejected.
  fdescriptor::wire::UsbSetup oversize_in_setup{
      .bm_request_type = kStandardDeviceIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
      .w_value = 0,
      .w_index = 0,
      .w_length = static_cast<uint16_t>(fuchsia_hardware_usb::kMaxControlRequestLen + 10),
  };
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> oversize_in_res =
      usb_fidl->ControlTransfer(oversize_in_setup, ZX_SEC(5), {});
  ASSERT_TRUE(oversize_in_res.ok());
  ASSERT_TRUE(oversize_in_res->is_error());
  EXPECT_EQ(oversize_in_res->error_value(), ZX_ERR_INVALID_ARGS);

  // SET_CONFIGURATION bypass attempts are rejected.
  fdescriptor::wire::UsbSetup bad_cfg_val{
      .bm_request_type = kStandardDeviceOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 0x0102,
      .w_index = 0,
      .w_length = 0,
  };
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> bad_cfg_res =
      usb_fidl->ControlTransfer(bad_cfg_val, ZX_SEC(5), {});
  ASSERT_TRUE(bad_cfg_res.ok());
  ASSERT_TRUE(bad_cfg_res->is_error());
  EXPECT_EQ(bad_cfg_res->error_value(), ZX_ERR_INVALID_ARGS);

  fdescriptor::wire::UsbSetup bad_cfg_len{
      .bm_request_type = kStandardDeviceOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 1,
  };
  uint8_t dummy_byte = 0;
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> bad_cfg_len_res =
      usb_fidl->ControlTransfer(bad_cfg_len, ZX_SEC(5),
                                fidl::VectorView<uint8_t>::FromExternal(&dummy_byte, 1));
  ASSERT_TRUE(bad_cfg_len_res.ok());
  ASSERT_TRUE(bad_cfg_len_res->is_error());
  EXPECT_EQ(bad_cfg_len_res->error_value(), ZX_ERR_INVALID_ARGS);

  // SET_INTERFACE bypass attempts are rejected.
  fdescriptor::wire::UsbSetup bad_intf_val{
      .bm_request_type = kStandardInterfaceOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
      .w_value = 0x0100,
      .w_index = 0,
      .w_length = 0,
  };
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> bad_intf_res =
      usb_fidl->ControlTransfer(bad_intf_val, ZX_SEC(5), {});
  ASSERT_TRUE(bad_intf_res.ok());
  ASSERT_TRUE(bad_intf_res->is_error());
  EXPECT_EQ(bad_intf_res->error_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(DeviceTest, UsbServiceControlTransferOutPayload) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();
  uint8_t out_payload[4] = {0x11, 0x22, 0x33, 0x44};

  // Valid OUT control transfer with non-empty payload.
  set_custom_control_handling(true);
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    std::optional<usb::BorrowedRequest<void>> request = hci().WaitForPendingRequest();
    EXPECT_TRUE(request.has_value());
    EXPECT_EQ(request->request()->setup.bm_request_type, kVendorDeviceOut);
    EXPECT_EQ(request->request()->setup.b_request, 0x42);
    EXPECT_EQ(request->request()->header.length, 4u);
    uint8_t received[4] = {};
    size_t copied = (*request).CopyFrom(received, 4, 0);
    EXPECT_EQ(copied, 4u);
    EXPECT_EQ(received[0], 0x11);
    EXPECT_EQ(received[1], 0x22);
    EXPECT_EQ(received[2], 0x33);
    EXPECT_EQ(received[3], 0x44);
    request->Complete(ZX_OK, 4);
    return sync_completion_wait(completion, ZX_TIME_INFINITE);
  });
  fdescriptor::wire::UsbSetup valid_vendor_out{
      .bm_request_type = kVendorDeviceOut,
      .b_request = 0x42,
      .w_value = 0,
      .w_index = 0,
      .w_length = 4,
  };
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> vendor_out_res =
      usb_fidl->ControlTransfer(valid_vendor_out, ZX_SEC(5),
                                fidl::VectorView<uint8_t>::FromExternal(out_payload, 4));
  ASSERT_TRUE(vendor_out_res.ok());
  EXPECT_TRUE(vendor_out_res->is_ok());
  set_custom_control_handling(false);
}

TEST_F(DeviceTest, UsbServiceControlTransferStallRecovery) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();
  uint8_t out_payload[4] = {0x11, 0x22, 0x33, 0x44};

  // EP0 STALL recovery: when Control encounters ZX_ERR_IO_REFUSED, it resets EP0.
  set_custom_control_handling(true);
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    std::optional<usb::BorrowedRequest<void>> request = hci().WaitForPendingRequest();
    EXPECT_TRUE(request.has_value());
    request->Complete(ZX_ERR_IO_REFUSED, 0);
    return sync_completion_wait(completion, ZX_TIME_INFINITE);
  });
  fdescriptor::wire::UsbSetup valid_vendor_out{
      .bm_request_type = kVendorDeviceOut,
      .b_request = 0x42,
      .w_value = 0,
      .w_index = 0,
      .w_length = 4,
  };
  fidl::WireResult<fuchsia_hardware_usb::Usb::ControlTransfer> stall_res =
      usb_fidl->ControlTransfer(valid_vendor_out, ZX_SEC(5),
                                fidl::VectorView<uint8_t>::FromExternal(out_payload, 4));
  ASSERT_TRUE(stall_res.ok());
  ASSERT_TRUE(stall_res->is_error());
  EXPECT_EQ(stall_res->error_value(), ZX_ERR_IO_REFUSED);
  EXPECT_EQ(get_reset_endpoint(), 0);
  set_custom_control_handling(false);
}

TEST_F(DeviceTest, UsbServiceEnableAndConnectToEndpoint) {
  async::Loop hci_loop(&kAsyncLoopConfigNeverAttachToThread);
  ASSERT_OK(hci_loop.StartThread("fake-hci-loop"));
  auto hci = std::make_unique<FakeHci>(hci_loop.dispatcher());
  hci->set_include_endpoints_in_config(true);

  uint32_t enabled_in_count = 0;
  uint32_t enabled_out_count = 0;
  uint16_t last_in_max_packet_size = 0;
  bool last_has_ss_comp = false;
  uint8_t last_max_burst = 0;
  bool last_enable_flag = false;
  zx_status_t next_enable_status = ZX_OK;
  hci->set_enable_endpoint_hook([&](uint32_t device_id, const usb_endpoint_descriptor_t* ep_desc,
                                    const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable) {
    EXPECT_EQ(device_id, kDeviceId);
    if (next_enable_status != ZX_OK) {
      return next_enable_status;
    }
    last_enable_flag = enable;
    last_has_ss_comp = (ss_com_desc != nullptr);
    last_max_burst = ss_com_desc ? ss_com_desc->b_max_burst : 0;
    if (ep_desc->b_endpoint_address == 0x81) {
      enabled_in_count++;
      last_in_max_packet_size = usb_ep_max_packet(ep_desc);
    } else if (ep_desc->b_endpoint_address == 0x01) {
      enabled_out_count++;
    }
    return ZX_OK;
  });

  auto timer = fbl::MakeRefCounted<FakeTimer>();

  fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci> hci_endpoints =
      fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci>::Create();
  fidl::BindServer(hci_loop.dispatcher(), std::move(hci_endpoints.server), hci.get());

  fidl::Endpoints<fuchsia_hardware_usb::Usb> usb_endpoints =
      fidl::Endpoints<fuchsia_hardware_usb::Usb>::Create();
  fbl::RefPtr<UsbDevice> custom_dev;
  zx::result init_res = fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(), [&] {
    custom_dev = fbl::MakeRefCounted<UsbDevice>(
        ddk::UsbHciProtocolClient(hci->proto()), std::move(hci_endpoints.client), kDeviceId, kHubId,
        kDeviceSpeed, timer, (*dispatcher_)->async_dispatcher());
    ASSERT_OK(custom_dev->Init());
    custom_dev->BindUsbServer((*dispatcher_)->async_dispatcher(), std::move(usb_endpoints.server));
  });
  ASSERT_TRUE(init_res.is_ok());

  fidl::WireSyncClient<fuchsia_hardware_usb::Usb> client(std::move(usb_endpoints.client));

  // Invalid endpoints are rejected for ConnectToEndpoint
  fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint> ep0 =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  fidl::WireResult<fuchsia_hardware_usb::Usb::ConnectToEndpoint> bad_ep =
      client->ConnectToEndpoint(0x00, std::move(ep0.server));
  ASSERT_TRUE(bad_ep.ok());
  ASSERT_TRUE(bad_ep->is_error());
  EXPECT_EQ(bad_ep->error_value(), ZX_ERR_INVALID_ARGS);

  fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint> ep16 =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  fidl::WireResult<fuchsia_hardware_usb::Usb::ConnectToEndpoint> bad_ep16 =
      client->ConnectToEndpoint(16, std::move(ep16.server));
  ASSERT_TRUE(bad_ep16.ok());
  ASSERT_TRUE(bad_ep16->is_error());
  EXPECT_EQ(bad_ep16->error_value(), ZX_ERR_INVALID_ARGS);

  fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint> ep_res =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  fidl::WireResult<fuchsia_hardware_usb::Usb::ConnectToEndpoint> bad_ep_res =
      client->ConnectToEndpoint(0x11, std::move(ep_res.server));
  ASSERT_TRUE(bad_ep_res.ok());
  ASSERT_TRUE(bad_ep_res->is_error());
  EXPECT_EQ(bad_ep_res->error_value(), ZX_ERR_INVALID_ARGS);

  // EnableEndpoint configures the endpoint on the host controller.
  fdescriptor::wire::UsbEndpointDescriptor ep_out_desc{
      .b_length = sizeof(usb_endpoint_descriptor_t),
      .b_descriptor_type = static_cast<uint8_t>(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = 0x01,
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
      .b_interval = 0,
  };
  fdescriptor::wire::UsbSsEpCompDescriptor empty_ss_comp{};
  fidl::WireResult<fuchsia_hardware_usb::Usb::EnableEndpoint> enable_out_res =
      client->EnableEndpoint(ep_out_desc, empty_ss_comp, true);
  ASSERT_TRUE(enable_out_res.ok());
  EXPECT_TRUE(enable_out_res->is_ok());
  EXPECT_EQ(enabled_out_count, 1u);
  EXPECT_TRUE(last_enable_flag);
  EXPECT_FALSE(last_has_ss_comp);

  // ConnectToEndpoint(0x01) forwards to UsbHci::ConnectToEndpoint.
  fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint> ep_out =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  fidl::WireResult<fuchsia_hardware_usb::Usb::ConnectToEndpoint> out_res =
      client->ConnectToEndpoint(0x01, std::move(ep_out.server));
  ASSERT_TRUE(out_res.ok());
  EXPECT_TRUE(out_res->is_ok());

  // EnableEndpoint with SuperSpeed Endpoint Companion descriptor passes ss_com_desc through.
  fdescriptor::wire::UsbEndpointDescriptor ep_in_desc{
      .b_length = sizeof(usb_endpoint_descriptor_t),
      .b_descriptor_type = static_cast<uint8_t>(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = 0x81,
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 1024,
      .b_interval = 0,
  };
  fdescriptor::wire::UsbSsEpCompDescriptor ss_comp{
      .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
      .b_descriptor_type = static_cast<uint8_t>(fdescriptor::DescriptorType::kSsEpCompanion),
      .b_max_burst = 3,
      .bm_attributes = 0,
      .w_bytes_per_interval = 0,
  };
  fidl::WireResult<fuchsia_hardware_usb::Usb::EnableEndpoint> enable_in_res =
      client->EnableEndpoint(ep_in_desc, ss_comp, true);
  ASSERT_TRUE(enable_in_res.ok());
  EXPECT_TRUE(enable_in_res->is_ok());
  EXPECT_EQ(enabled_in_count, 1u);
  EXPECT_EQ(last_in_max_packet_size, 1024u);
  EXPECT_TRUE(last_has_ss_comp);
  EXPECT_EQ(last_max_burst, 3u);

  // If EnableEndpoint fails, it propagates the error.
  next_enable_status = ZX_ERR_IO_REFUSED;
  fidl::WireResult<fuchsia_hardware_usb::Usb::EnableEndpoint> fail_res =
      client->EnableEndpoint(ep_in_desc, empty_ss_comp, true);
  ASSERT_TRUE(fail_res.ok());
  ASSERT_TRUE(fail_res->is_error());
  EXPECT_EQ(fail_res->error_value(), ZX_ERR_IO_REFUSED);
  next_enable_status = ZX_OK;

  // The device must be destroyed on its dispatcher.
  zx::result tear_res =
      fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(), [&] { custom_dev.reset(); });
  ASSERT_TRUE(tear_res.is_ok());
  hci_loop.Shutdown();
}

TEST_F(DeviceTest, UsbServiceEndpointValidation) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& client = get_usb_fidl();
  fdescriptor::wire::UsbSsEpCompDescriptor empty_ss_comp{};

  // Endpoint 0 is rejected.
  fdescriptor::wire::UsbEndpointDescriptor bad_ep_desc{
      .b_length = sizeof(usb_endpoint_descriptor_t),
      .b_descriptor_type = static_cast<uint8_t>(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = 0x00,
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 64,
      .b_interval = 0,
  };
  fidl::WireResult<fuchsia_hardware_usb::Usb::EnableEndpoint> bad_en_ep0 =
      client->EnableEndpoint(bad_ep_desc, empty_ss_comp, true);
  ASSERT_TRUE(bad_en_ep0.ok());
  ASSERT_TRUE(bad_en_ep0->is_error());
  EXPECT_EQ(bad_en_ep0->error_value(), ZX_ERR_INVALID_ARGS);

  // Endpoint 0x80 is rejected.
  bad_ep_desc.b_endpoint_address = 0x80;
  fidl::WireResult<fuchsia_hardware_usb::Usb::EnableEndpoint> bad_en_ep80 =
      client->EnableEndpoint(bad_ep_desc, empty_ss_comp, true);
  ASSERT_TRUE(bad_en_ep80.ok());
  ASSERT_TRUE(bad_en_ep80->is_error());
  EXPECT_EQ(bad_en_ep80->error_value(), ZX_ERR_INVALID_ARGS);

  // Endpoint number > 15 is rejected.
  bad_ep_desc.b_endpoint_address = 16;
  fidl::WireResult<fuchsia_hardware_usb::Usb::EnableEndpoint> bad_en_ep16 =
      client->EnableEndpoint(bad_ep_desc, empty_ss_comp, true);
  ASSERT_TRUE(bad_en_ep16.ok());
  ASSERT_TRUE(bad_en_ep16->is_error());
  EXPECT_EQ(bad_en_ep16->error_value(), ZX_ERR_INVALID_ARGS);

  // Endpoint address with reserved bits (0x70) set is rejected.
  bad_ep_desc.b_endpoint_address = 0x11;
  fidl::WireResult<fuchsia_hardware_usb::Usb::EnableEndpoint> bad_en_res =
      client->EnableEndpoint(bad_ep_desc, empty_ss_comp, true);
  ASSERT_TRUE(bad_en_res.ok());
  ASSERT_TRUE(bad_en_res->is_error());
  EXPECT_EQ(bad_en_res->error_value(), ZX_ERR_INVALID_ARGS);

  // Endpoint descriptor length < sizeof(usb_endpoint_descriptor_t) is rejected.
  bad_ep_desc.b_endpoint_address = 0x01;
  bad_ep_desc.b_length = sizeof(usb_endpoint_descriptor_t) - 1;
  fidl::WireResult<fuchsia_hardware_usb::Usb::EnableEndpoint> bad_en_len =
      client->EnableEndpoint(bad_ep_desc, empty_ss_comp, true);
  ASSERT_TRUE(bad_en_len.ok());
  ASSERT_TRUE(bad_en_len->is_error());
  EXPECT_EQ(bad_en_len->error_value(), ZX_ERR_INVALID_ARGS);

  // Endpoint descriptor type != Endpoint is rejected.
  bad_ep_desc.b_length = sizeof(usb_endpoint_descriptor_t);
  bad_ep_desc.b_descriptor_type = static_cast<uint8_t>(fdescriptor::DescriptorType::kInterface);
  fidl::WireResult<fuchsia_hardware_usb::Usb::EnableEndpoint> bad_en_type =
      client->EnableEndpoint(bad_ep_desc, empty_ss_comp, true);
  ASSERT_TRUE(bad_en_type.ok());
  ASSERT_TRUE(bad_en_type->is_error());
  EXPECT_EQ(bad_en_type->error_value(), ZX_ERR_INVALID_ARGS);

  // ResetEndpoint validation:
  // ep_address == 0x00 is allowed (for EP0 stall recovery)
  fidl::WireResult<fuchsia_hardware_usb::Usb::ResetEndpoint> reset_ep0 =
      client->ResetEndpoint(0x00);
  ASSERT_TRUE(reset_ep0.ok());
  EXPECT_TRUE(reset_ep0->is_ok());

  // ep_address == 0x80 is rejected (EP0 is bidirectional, 0x80 is invalid)
  fidl::WireResult<fuchsia_hardware_usb::Usb::ResetEndpoint> reset_ep80 =
      client->ResetEndpoint(0x80);
  ASSERT_TRUE(reset_ep80.ok());
  ASSERT_TRUE(reset_ep80->is_error());
  EXPECT_EQ(reset_ep80->error_value(), ZX_ERR_INVALID_ARGS);

  // ep_address > 15 is rejected
  fidl::WireResult<fuchsia_hardware_usb::Usb::ResetEndpoint> reset_ep16 = client->ResetEndpoint(16);
  ASSERT_TRUE(reset_ep16.ok());
  ASSERT_TRUE(reset_ep16->is_error());
  EXPECT_EQ(reset_ep16->error_value(), ZX_ERR_INVALID_ARGS);

  // ep_address with reserved bits set is rejected
  fidl::WireResult<fuchsia_hardware_usb::Usb::ResetEndpoint> reset_ep_res =
      client->ResetEndpoint(0x11);
  ASSERT_TRUE(reset_ep_res.ok());
  ASSERT_TRUE(reset_ep_res->is_error());
  EXPECT_EQ(reset_ep_res->error_value(), ZX_ERR_INVALID_ARGS);

  // Valid endpoint resets succeed
  fidl::WireResult<fuchsia_hardware_usb::Usb::ResetEndpoint> reset_ep1 =
      client->ResetEndpoint(0x01);
  ASSERT_TRUE(reset_ep1.ok());
  EXPECT_TRUE(reset_ep1->is_ok());

  fidl::WireResult<fuchsia_hardware_usb::Usb::ResetEndpoint> reset_ep81 =
      client->ResetEndpoint(0x81);
  ASSERT_TRUE(reset_ep81.ok());
  EXPECT_TRUE(reset_ep81->is_ok());
}

// NOLINTEND(readability-suspicious-call-argument)

}  // namespace

// A fake HCI that pretends to be a device that does dodgy things with
// configuration descriptors: namely, changing the size they claim to be
// depending on how many requests for config descriptors have been made
// previously.
class EvilFakeHci : public FakeHci {
 public:
  EvilFakeHci(async_dispatcher_t* dispatcher, uint16_t initial_config_length,
              uint16_t subsequent_config_length)
      : FakeHci(dispatcher),
        initial_config_length_(initial_config_length),
        subsequent_config_length_(subsequent_config_length) {}

  void UsbHciRequestQueue(usb_request_t* usb_request_,
                          const usb_request_complete_callback_t* complete_cb_) override {
    usb::BorrowedRequest<void> request(usb_request_, *complete_cb_, sizeof(usb_request_t));
    EXPECT_EQ(request.request()->header.ep_address, 0);
    EXPECT_EQ(request.request()->setup.bm_request_type, kStandardDeviceIn);
    EXPECT_EQ(request.request()->setup.b_request, fdescriptor::StandardRequest::kGetDescriptor);

    if (request.request()->header.ep_address == 0) {
      if (request.request()->setup.bm_request_type == kStandardDeviceIn &&
          request.request()->setup.b_request ==
              fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor)) {
        auto type = usb_descriptor_type_from_w_value(request.request()->setup.w_value);
        uint8_t index = usb_descriptor_index_from_w_value(request.request()->setup.w_value);
        switch (type) {
          case fdescriptor::DescriptorType::kDevice: {
            usb_device_descriptor_t* descriptor;
            request.Mmap(reinterpret_cast<void**>(&descriptor));
            descriptor->b_length = sizeof(*descriptor);
            descriptor->b_descriptor_type =
                fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
            descriptor->b_num_configurations = 2;
            descriptor->id_vendor = kVendorId;
            descriptor->id_product = kProductId;
            descriptor->b_device_class = kDeviceClass;
            descriptor->b_device_sub_class = kDeviceSubclass;
            descriptor->b_device_protocol = kDeviceProtocol;
            request.Complete(ZX_OK, sizeof(*descriptor));
          }
            return;
          case fdescriptor::DescriptorType::kConfiguration: {
            usb_configuration_descriptor_t* descriptor;
            request.Mmap(reinterpret_cast<void**>(&descriptor));
            descriptor->b_length = sizeof(*descriptor);
            descriptor->b_descriptor_type =
                fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration);
            // Use the config descriptor lengths described in the constructor
            // arguments.
            descriptor->w_total_length =
                (config_descriptor_request_count_ % 2 == 0 ? initial_config_length_
                                                           : subsequent_config_length_);
            config_descriptor_request_count_++;
            descriptor->b_configuration_value = static_cast<uint8_t>(index + 1);
            request.Complete(ZX_OK, sizeof(*descriptor));
          }
            return;
          default:
            break;
        }
      }

      // The host should not send us any requests (like attempting to set a configuration)
      // after we do questionable things with wTotalLength.
      request.Complete(ZX_ERR_INVALID_ARGS, 0);
      return;
    }
    pending_requests_.push(std::move(request));
  }

 private:
  int config_descriptor_request_count_ = 0;
  uint16_t initial_config_length_;
  uint16_t subsequent_config_length_;
  usb::BorrowedRequestQueue<void> pending_requests_;
};

class EvilDeviceTest : public zxtest::Test {
 private:
  fdf_testing::DriverRuntime runtime_;

 public:
  EvilDeviceTest() : hci_(nullptr) {}

  void SetUp() override {
    dispatcher_ =
        std::make_unique<fdf::UnownedSynchronizedDispatcher>(runtime_.StartBackgroundDispatcher());
  }

  void TearDown() override { dispatcher_.reset(); }

 protected:
  fdf_testing::ScopedGlobalLogger logger_;
  std::unique_ptr<fdf::UnownedSynchronizedDispatcher> dispatcher_;
  std::unique_ptr<EvilFakeHci> hci_;
};

TEST_F(EvilDeviceTest, GetConfigurationDescriptorTooShortRejected) {
  // We expect this device to fail to initialize because wTotalLength is too
  // short -- 1 byte is shorter than the minimal config descriptor length, so
  // such a response is invalid.
  hci_ = std::make_unique<EvilFakeHci>((*dispatcher_)->async_dispatcher(), 1, 1);
  fbl::RefPtr<FakeTimer> timer = fbl::MakeRefCounted<FakeTimer>();

  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci>::Create();
  ScopedHciServer hci_server(hci_.get(), std::move(endpoints.server));
  auto device = fbl::MakeRefCounted<UsbDevice>(ddk::UsbHciProtocolClient(hci_->proto()),
                                               std::move(endpoints.client), kDeviceId, kHubId,
                                               kDeviceSpeed, timer, loop.dispatcher());
  auto result = device->Init();
  ASSERT_EQ(result, ZX_ERR_IO);
}

TEST_F(EvilDeviceTest, GetConfigurationDescriptorDifferentSizesAreRejected) {
  // We expect this device to fail to initialize because when we request its
  // configuration descriptors, the wTotalSize value we get back changes between
  // the first (size-fetching) request and second (full descriptor-fetching) request.
  hci_ = std::make_unique<EvilFakeHci>((*dispatcher_)->async_dispatcher(),
                                       sizeof(usb_configuration_descriptor_t), 65535);
  fbl::RefPtr<FakeTimer> timer = fbl::MakeRefCounted<FakeTimer>();

  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_hci::UsbHci>();
  ASSERT_OK(endpoints);
  ScopedHciServer hci_server(hci_.get(), std::move(endpoints->server));
  auto device = fbl::MakeRefCounted<UsbDevice>(ddk::UsbHciProtocolClient(hci_->proto()),
                                               std::move(endpoints->client), kDeviceId, kHubId,
                                               kDeviceSpeed, timer, loop.dispatcher());
  auto result = device->Init();
  ASSERT_EQ(result, ZX_ERR_IO);
}

// Fake HCI implementation that injects a configurable number of initial failures (EP0 STALLs,
// truncated reads, or full-length replies carrying the wrong descriptor type) for each EP0 control
// request issued during UsbDevice::Init (GET_DESCRIPTOR for the device descriptor, configuration
// descriptor header, and full configuration descriptor before succeeding on subsequent attempts,
// and SET_CONFIGURATION).
class FlakyInitFakeHci : public FakeHci {
 public:
  FlakyInitFakeHci(async_dispatcher_t* dispatcher, size_t device_desc_failures,
                   size_t config_header_failures, size_t config_full_failures,
                   size_t set_config_failures)
      : FakeHci(dispatcher),
        device_desc_failures_(device_desc_failures),
        config_header_failures_(config_header_failures),
        config_full_failures_(config_full_failures),
        set_config_failures_(set_config_failures) {}

  void UsbHciRequestQueue(usb_request_t* usb_request_,
                          const usb_request_complete_callback_t* complete_cb_) override {
    usb::BorrowedRequest<void> request(usb_request_, *complete_cb_, sizeof(usb_request_t));
    EXPECT_EQ(request.request()->header.ep_address, 0);
    if (request.request()->header.ep_address != 0) {
      request.Complete(ZX_ERR_INVALID_ARGS, 0);
      return;
    }

    if (request.request()->setup.bm_request_type == kStandardDeviceIn &&
        request.request()->setup.b_request ==
            fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor)) {
      auto type = usb_descriptor_type_from_w_value(request.request()->setup.w_value);
      switch (type) {
        case fdescriptor::DescriptorType::kDevice: {
          device_desc_attempts_++;
          void* mapped = nullptr;
          request.Mmap(&mapped);
          auto* descriptor = static_cast<usb_device_descriptor_t*>(mapped);
          if (device_desc_attempts_ <= device_desc_failures_) {
            // Inject distinct failure modes across successive attempts to ensure each failure
            // class (truncated reads, garbage/mismatched descriptor type, and STALLs) is retried.
            if (device_desc_attempts_ % 3 == 1) {
              // Case 1: Truncated read (short transfer). Returns fewer bytes than the descriptor
              // length.
              request.Complete(ZX_OK, 4);
              return;
            } else if (device_desc_attempts_ % 3 == 2) {
              // Case 2: Full-length reply carrying the wrong descriptor type (e.g. kConfiguration
              // instead of kDevice).
              memset(descriptor, 0, sizeof(*descriptor));
              descriptor->b_length = sizeof(*descriptor);
              descriptor->b_descriptor_type =
                  fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration);
              request.Complete(ZX_OK, sizeof(*descriptor));
              return;
            } else {
              // Case 3: Explicit STALL on EP0 (device rejects the request).
              request.Complete(ZX_ERR_IO_REFUSED, 0);
              return;
            }
          }
          descriptor->b_length = sizeof(*descriptor);
          descriptor->b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
          descriptor->b_num_configurations = 1;
          descriptor->id_vendor = kVendorId;
          descriptor->id_product = kProductId;
          descriptor->b_device_class = kDeviceClass;
          descriptor->b_device_sub_class = kDeviceSubclass;
          descriptor->b_device_protocol = kDeviceProtocol;
          request.Complete(ZX_OK, sizeof(*descriptor));
          return;
        }
        case fdescriptor::DescriptorType::kConfiguration: {
          static constexpr uint8_t kConfigWithInterface[18] = {
              sizeof(usb_configuration_descriptor_t),
              fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
              18,
              0,  // wTotalLength = 18
              1,  // bNumInterfaces = 1
              1,  // bConfigurationValue = 1
              0,
              0x80,
              50,
              sizeof(usb_interface_descriptor_t),
              fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
              0,
              0,
              0,
              0xff,
              0,
              0,
              0,
          };
          if (request.request()->header.length == sizeof(usb_configuration_descriptor_t)) {
            config_header_attempts_++;
            if (config_header_attempts_ <= config_header_failures_) {
              request.Complete(ZX_ERR_IO_REFUSED, 0);
              return;
            }
          } else {
            config_full_attempts_++;
            if (config_full_attempts_ <= config_full_failures_) {
              request.Complete(ZX_OK, sizeof(usb_configuration_descriptor_t));
              return;
            }
          }
          void* mapped;
          request.Mmap(&mapped);
          size_t copy_len =
              std::min<size_t>(request.request()->header.length, sizeof(kConfigWithInterface));
          memcpy(mapped, kConfigWithInterface, copy_len);
          request.Complete(ZX_OK, copy_len);
          return;
        }
        default:
          break;
      }
    }

    if (request.request()->setup.bm_request_type == kStandardDeviceOut &&
        request.request()->setup.b_request ==
            fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration)) {
      set_config_attempts_++;
      if (set_config_attempts_ <= set_config_failures_) {
        request.Complete(ZX_ERR_IO_REFUSED, 0);
        return;
      }
      request.Complete(ZX_OK, 0);
      return;
    }

    request.Complete(ZX_ERR_INVALID_ARGS, 0);
  }

  size_t device_desc_attempts() const { return device_desc_attempts_; }
  size_t config_header_attempts() const { return config_header_attempts_; }
  size_t config_full_attempts() const { return config_full_attempts_; }
  size_t set_config_attempts() const { return set_config_attempts_; }

 private:
  const size_t device_desc_failures_;
  const size_t config_header_failures_;
  const size_t config_full_failures_;
  const size_t set_config_failures_;
  size_t device_desc_attempts_ = 0;
  size_t config_header_attempts_ = 0;
  size_t config_full_attempts_ = 0;
  size_t set_config_attempts_ = 0;
};

TEST_F(EvilDeviceTest, InitRetriesTransientDescriptorFailures) {
  auto flaky_hci = std::make_unique<FlakyInitFakeHci>((*dispatcher_)->async_dispatcher(),
                                                      /*device_desc_failures=*/2,
                                                      /*config_header_failures=*/2,
                                                      /*config_full_failures=*/2,
                                                      /*set_config_failures=*/0);
  fbl::RefPtr<FakeTimer> timer = fbl::MakeRefCounted<FakeTimer>();

  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_hci::UsbHci>();
  ASSERT_OK(endpoints);
  ScopedHciServer hci_server(flaky_hci.get(), std::move(endpoints->server));
  fbl::RefPtr<UsbDevice> device;
  auto init_result = fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(), [&]() {
    device = fbl::MakeRefCounted<UsbDevice>(
        ddk::UsbHciProtocolClient(flaky_hci->proto()), std::move(endpoints->client), kDeviceId,
        kHubId, kDeviceSpeed, timer, (*dispatcher_)->async_dispatcher());
    ASSERT_OK(device->Init());
  });
  ASSERT_TRUE(init_result.is_ok());
  ASSERT_NOT_NULL(device);

  EXPECT_EQ(flaky_hci->device_desc_attempts(), 3u);
  EXPECT_EQ(flaky_hci->config_header_attempts(), 3u);
  EXPECT_EQ(flaky_hci->config_full_attempts(), 3u);
  EXPECT_EQ(flaky_hci->set_config_attempts(), 1u);

  auto remove_result =
      fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(), [&]() { device.reset(); });
  ASSERT_TRUE(remove_result.is_ok());
}

TEST_F(EvilDeviceTest, InitDoesNotRetrySetConfigurationStall) {
  // A STALL on SET_CONFIGURATION means the device rejected the configuration value, so Init()
  // fails immediately instead of re-sending it.
  auto flaky_hci = std::make_unique<FlakyInitFakeHci>((*dispatcher_)->async_dispatcher(),
                                                      /*device_desc_failures=*/0,
                                                      /*config_header_failures=*/0,
                                                      /*config_full_failures=*/0,
                                                      /*set_config_failures=*/1);
  fbl::RefPtr<FakeTimer> timer = fbl::MakeRefCounted<FakeTimer>();

  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_hci::UsbHci>();
  ASSERT_OK(endpoints);
  ScopedHciServer hci_server(flaky_hci.get(), std::move(endpoints->server));
  auto device = fbl::MakeRefCounted<UsbDevice>(ddk::UsbHciProtocolClient(flaky_hci->proto()),
                                               std::move(endpoints->client), kDeviceId, kHubId,
                                               kDeviceSpeed, timer, loop.dispatcher());
  ASSERT_EQ(device->Init(), ZX_ERR_IO_REFUSED);
  EXPECT_EQ(flaky_hci->set_config_attempts(), 1u);
}

TEST_F(EvilDeviceTest, InitFailsAfterExhaustingDescriptorRetries) {
  auto flaky_hci = std::make_unique<FlakyInitFakeHci>((*dispatcher_)->async_dispatcher(),
                                                      /*device_desc_failures=*/3,
                                                      /*config_header_failures=*/0,
                                                      /*config_full_failures=*/0,
                                                      /*set_config_failures=*/0);
  fbl::RefPtr<FakeTimer> timer = fbl::MakeRefCounted<FakeTimer>();

  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_hci::UsbHci>();
  ASSERT_OK(endpoints);
  ScopedHciServer hci_server(flaky_hci.get(), std::move(endpoints->server));
  auto device = fbl::MakeRefCounted<UsbDevice>(ddk::UsbHciProtocolClient(flaky_hci->proto()),
                                               std::move(endpoints->client), kDeviceId, kHubId,
                                               kDeviceSpeed, timer, loop.dispatcher());
  ASSERT_EQ(device->Init(), ZX_ERR_IO_REFUSED);
  EXPECT_EQ(flaky_hci->device_desc_attempts(), 3u);
}

// Fake HCI that fails EP0 requests with a transfer error other than a STALL.
class TransferErrorFakeHci : public FakeHci {
 public:
  explicit TransferErrorFakeHci(async_dispatcher_t* dispatcher, bool fail_only_set_config = false)
      : FakeHci(dispatcher), fail_only_set_config_(fail_only_set_config) {}

  void UsbHciRequestQueue(usb_request_t* usb_request_,
                          const usb_request_complete_callback_t* complete_cb_) override {
    if (fail_only_set_config_ &&
        !(usb_request_->setup.bm_request_type == kStandardDeviceOut &&
          usb_request_->setup.b_request ==
              fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration))) {
      FakeHci::UsbHciRequestQueue(usb_request_, complete_cb_);
      return;
    }
    usb::BorrowedRequest<void> request(usb_request_, *complete_cb_, sizeof(usb_request_t));
    attempts_++;
    request.Complete(ZX_ERR_IO_INVALID, 0);
  }

  size_t attempts() const { return attempts_; }

 private:
  bool fail_only_set_config_ = false;
  size_t attempts_ = 0;
};

TEST_F(EvilDeviceTest, InitDoesNotRetryNonStallTransferErrors) {
  // Only STALLs are retried: other transfer errors can leave EP0 halted, and a retried request
  // would never complete. Verify both descriptor reads and SET_CONFIGURATION fail immediately.
  for (bool fail_only_set_config : {false, true}) {
    auto error_hci = std::make_unique<TransferErrorFakeHci>((*dispatcher_)->async_dispatcher(),
                                                            fail_only_set_config);
    fbl::RefPtr<FakeTimer> timer = fbl::MakeRefCounted<FakeTimer>();

    async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
    auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_hci::UsbHci>();
    ASSERT_OK(endpoints);
    ScopedHciServer hci_server(error_hci.get(), std::move(endpoints->server));
    auto device = fbl::MakeRefCounted<UsbDevice>(ddk::UsbHciProtocolClient(error_hci->proto()),
                                                 std::move(endpoints->client), kDeviceId, kHubId,
                                                 kDeviceSpeed, timer, loop.dispatcher());
    ASSERT_EQ(device->Init(), ZX_ERR_IO_INVALID);
    EXPECT_EQ(error_hci->attempts(), 1u);
  }
}

namespace {

TEST(TestFakes, FakeTimerWaitsOnCompletionWithoutHandler) {
  auto timer = fbl::MakeRefCounted<FakeTimer>();
  sync_completion_t completion;
  EXPECT_EQ(timer->Wait(&completion, 0), ZX_ERR_TIMED_OUT);
  sync_completion_signal(&completion);
  EXPECT_OK(timer->Wait(&completion, 0));

  timer->set_timeout_handler([](sync_completion_t*, zx_duration_t) { return ZX_ERR_INTERNAL; });
  EXPECT_EQ(timer->Wait(&completion, 0), ZX_ERR_INTERNAL);
  timer->set_timeout_handler(nullptr);
  EXPECT_OK(timer->Wait(&completion, 0));
}

TEST(TestFakes, FakeHciEnableEndpointWithoutHookReturnsBadState) {
  FakeHci hci(nullptr);
  usb_endpoint_descriptor_t ep_desc = {};
  EXPECT_EQ(hci.UsbHciEnableEndpoint(kDeviceId, &ep_desc, nullptr, true), ZX_ERR_BAD_STATE);
  hci.set_enable_endpoint_hook([](uint32_t, const usb_endpoint_descriptor_t*,
                                  const usb_ss_ep_comp_descriptor_t*, bool) { return ZX_OK; });
  EXPECT_OK(hci.UsbHciEnableEndpoint(kDeviceId, &ep_desc, nullptr, true));
  hci.set_enable_endpoint_hook(nullptr);
  EXPECT_EQ(hci.UsbHciEnableEndpoint(kDeviceId, &ep_desc, nullptr, true), ZX_ERR_BAD_STATE);
}

TEST(TestFakes, ThreadSafeHookKeepsReplacedHookAliveWhileRunning) {
  ThreadSafeHook<int()> hook;
  sync_completion_t entered;
  sync_completion_t release;
  hook.Set([&entered, &release, value = std::make_unique<int>(1)] {
    sync_completion_signal(&entered);
    sync_completion_wait(&release, ZX_TIME_INFINITE);
    return *value;
  });
  int old_result = 0;
  std::thread caller([&] {
    std::shared_ptr<const fit::function<int()>> snapshot = hook.Load();
    if (snapshot) {
      old_result = (*snapshot)();
    }
  });
  EXPECT_OK(sync_completion_wait(&entered, ZX_TIME_INFINITE));
  // Replace the hook while `caller` is still running the previous one.
  hook.Set([] { return 2; });
  sync_completion_signal(&release);
  caller.join();
  EXPECT_EQ(old_result, 1);

  std::shared_ptr<const fit::function<int()>> current = hook.Load();
  ASSERT_TRUE(current != nullptr);
  EXPECT_EQ((*current)(), 2);
  hook.Set(nullptr);
  EXPECT_TRUE(hook.Load() == nullptr);
}

TEST(TestFakes, FakeTimerRecordsDestructionWhenFlagProvided) {
  auto destroyed = std::make_shared<std::atomic<bool>>(false);
  bool destroyed_when_handler_freed = true;
  {
    auto timer = fbl::MakeRefCounted<FakeTimer>(destroyed);
    auto guard = fit::defer([&] { destroyed_when_handler_freed = destroyed->load(); });
    timer->set_timeout_handler(
        [guard = std::move(guard)](sync_completion_t*, zx_duration_t) { return ZX_OK; });
    EXPECT_FALSE(destroyed->load());
  }
  EXPECT_TRUE(destroyed->load());
  EXPECT_FALSE(destroyed_when_handler_freed);
}

TEST(TestFakes, FakeHciPopAndWaitForPendingRequestReturnsPreQueuedAndCountsAllQueues) {
  FakeHci hci(nullptr);
  auto complete_remaining =
      fit::defer([&hci] { hci.pending_requests().CompleteAll(ZX_ERR_CANCELED, 0); });

  const size_t req_size = hci.UsbHciGetRequestSize();
  const usb_request_complete_callback_t noop_release_cb = {
      .callback = [](void*, usb_request_t* r) { usb_request_release(r); },
      .ctx = nullptr,
  };

  EXPECT_FALSE(hci.pop_pending_request().has_value());
  EXPECT_EQ(hci.request_queue_count(), 0u);

  // Non-empty `pop_pending_request()` drains the request and leaves queue empty.
  {
    std::optional<usb::Request<void>> req;
    ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 1, req_size));
    ASSERT_TRUE(req.has_value());
    if (!req.has_value()) {
      return;
    }
    hci.UsbHciRequestQueue(req->take(), &noop_release_cb);
    EXPECT_EQ(hci.request_queue_count(), 1u);
    std::optional<usb::BorrowedRequest<void>> got = hci.pop_pending_request();
    ASSERT_TRUE(got.has_value());
    if (!got.has_value()) {
      return;
    }
    std::move(*got).Complete(ZX_OK, 0);
    EXPECT_FALSE(hci.pop_pending_request().has_value());
  }

  // Pre-queued fast path returns without waiting for a signal.
  {
    std::optional<usb::Request<void>> req;
    ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 1, req_size));
    ASSERT_TRUE(req.has_value());
    if (!req.has_value()) {
      return;
    }
    hci.UsbHciRequestQueue(req->take(), &noop_release_cb);
    EXPECT_EQ(hci.request_queue_count(), 2u);
    std::optional<usb::BorrowedRequest<void>> got = hci.WaitForPendingRequest(zx::sec(10));
    ASSERT_TRUE(got.has_value());
    if (!got.has_value()) {
      return;
    }
    std::move(*got).Complete(ZX_OK, 0);
  }

  // `request_queue_count()` also counts immediate error, empty, and EP0 calls.
  {
    hci.SetErrorState(ZX_ERR_IO);
    std::optional<usb::Request<void>> req;
    ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 1, req_size));
    ASSERT_TRUE(req.has_value());
    if (!req.has_value()) {
      return;
    }
    hci.UsbHciRequestQueue(req->take(), &noop_release_cb);
    EXPECT_EQ(hci.request_queue_count(), 3u);
    EXPECT_FALSE(hci.pop_pending_request().has_value());
    hci.SetErrorState(ZX_OK);
  }
  {
    hci.SetEmptyState(true);
    std::optional<usb::Request<void>> req;
    ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 1, req_size));
    ASSERT_TRUE(req.has_value());
    if (!req.has_value()) {
      return;
    }
    hci.UsbHciRequestQueue(req->take(), &noop_release_cb);
    EXPECT_EQ(hci.request_queue_count(), 4u);
    EXPECT_FALSE(hci.pop_pending_request().has_value());
    hci.SetEmptyState(false);
  }
  {
    std::optional<usb::Request<void>> req;
    ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 0, req_size));
    ASSERT_TRUE(req.has_value());
    if (!req.has_value()) {
      return;
    }
    req->request()->setup.bm_request_type = 0;
    req->request()->setup.b_request = 0;
    hci.UsbHciRequestQueue(req->take(), &noop_release_cb);
    EXPECT_EQ(hci.request_queue_count(), 5u);
    EXPECT_FALSE(hci.pop_pending_request().has_value());
  }
}

TEST(TestFakes, FakeHciWaitForPendingRequestResetsCompletionAndWakesAsync) {
  FakeHci hci(nullptr);
  auto complete_remaining =
      fit::defer([&hci] { hci.pending_requests().CompleteAll(ZX_ERR_CANCELED, 0); });

  const size_t req_size = hci.UsbHciGetRequestSize();
  const usb_request_complete_callback_t noop_release_cb = {
      .callback = [](void*, usb_request_t* r) { usb_request_release(r); },
      .ctx = nullptr,
  };

  {
    std::optional<usb::Request<void>> req;
    ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 1, req_size));
    ASSERT_TRUE(req.has_value());
    if (!req.has_value()) {
      return;
    }
    hci.UsbHciRequestQueue(req->take(), &noop_release_cb);
    std::optional<usb::BorrowedRequest<void>> got = hci.pop_pending_request();
    ASSERT_TRUE(got.has_value());
    if (!got.has_value()) {
      return;
    }
    std::move(*got).Complete(ZX_OK, 0);
  }

  // Prior queue signaled `request_queued_completion_`. Verify empty timeout
  // resets the completion instead of spinning past the deadline.
  EXPECT_FALSE(hci.WaitForPendingRequest(zx::msec(1)).has_value());

  // Bounded wait fails fast if `request_queued_completion_` is not signaled.
  // 20ms delay normally lets the waiter block first, though scheduling jitter
  // may hit the fast path.
  {
    std::optional<usb::Request<void>> req;
    ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 1, req_size));
    ASSERT_TRUE(req.has_value());
    if (!req.has_value()) {
      return;
    }
    std::thread queuer([&] {
      zx::nanosleep(zx::deadline_after(zx::msec(20)));
      hci.UsbHciRequestQueue(req->take(), &noop_release_cb);
    });
    auto join_queuer = fit::defer([&] {
      if (queuer.joinable()) {
        queuer.join();
      }
    });
    std::optional<usb::BorrowedRequest<void>> popped = hci.WaitForPendingRequest(zx::sec(10));
    queuer.join();
    EXPECT_EQ(hci.request_queue_count(), 2u);
    ASSERT_TRUE(popped.has_value());
    if (!popped.has_value()) {
      return;
    }
    std::move(*popped).Complete(ZX_OK, 0);
  }
}

TEST(TestFakes, FakeHciTracksResetEndpointHookAndCounter) {
  std::optional<std::pair<uint32_t, uint8_t>> reset_args;
  FakeHci hci(nullptr);
  auto clear_hooks = fit::defer([&hci] { hci.ClearHooks(); });

  hci.set_reset_endpoint_hook([&](uint32_t device_id, uint8_t ep_address) {
    reset_args = std::make_pair(device_id, ep_address);
    return ZX_ERR_IO;
  });
  EXPECT_EQ(hci.UsbHciResetEndpoint(kDeviceId, 0x81), ZX_ERR_IO);
  EXPECT_EQ(hci.reset_endpoint(), 0x81);
  EXPECT_EQ(hci.reset_endpoint_count(), 1u);
  EXPECT_EQ(reset_args, (std::optional<std::pair<uint32_t, uint8_t>>{{kDeviceId, 0x81}}));

  EXPECT_EQ(hci.UsbHciResetEndpoint(kDeviceId + 1, 0x02), ZX_ERR_IO);
  EXPECT_EQ(hci.reset_endpoint(), 0x81);
  EXPECT_EQ(hci.reset_endpoint_count(), 2u);
  EXPECT_EQ(reset_args, (std::optional<std::pair<uint32_t, uint8_t>>{{kDeviceId + 1, 0x02}}));

  hci.set_reset_endpoint_hook(nullptr);
  EXPECT_EQ(hci.UsbHciResetEndpoint(kDeviceId, 0x03), ZX_OK);
  EXPECT_EQ(hci.reset_endpoint(), 0x03);
  EXPECT_EQ(hci.reset_endpoint_count(), 3u);
  EXPECT_EQ(reset_args, (std::optional<std::pair<uint32_t, uint8_t>>{{kDeviceId + 1, 0x02}}));
}

TEST(TestFakes, FakeHciTracksCancelAllHookAndCounter) {
  std::optional<std::pair<uint32_t, uint8_t>> cancel_args;
  std::atomic<zx_status_t> completed_status = ZX_ERR_SHOULD_WAIT;
  FakeHci hci(nullptr);
  auto clear_hooks = fit::defer([&hci] { hci.ClearHooks(); });
  auto complete_remaining =
      fit::defer([&hci] { hci.pending_requests().CompleteAll(ZX_ERR_CANCELED, 0); });

  const usb_request_complete_callback_t record_cb = {
      .callback = [](void* ctx, usb_request_t* r) {
        static_cast<std::atomic<zx_status_t>*>(ctx)->store(r->response.status);
        usb_request_release(r);
      },
      .ctx = &completed_status,
  };
  std::optional<usb::Request<void>> req;
  ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 0x02, hci.UsbHciGetRequestSize()));
  ASSERT_TRUE(req.has_value());
  if (!req.has_value()) {
    return;
  }
  req->request()->header.device_id = kDeviceId;
  hci.UsbHciRequestQueue(req->take(), &record_cb);

  EXPECT_EQ(hci.last_cancel_all(), std::nullopt);
  hci.set_cancel_all_hook([&](uint32_t device_id, uint8_t ep_address) {
    cancel_args = std::make_pair(device_id, ep_address);
    return ZX_ERR_TIMED_OUT;
  });
  EXPECT_EQ(hci.UsbHciCancelAll(kDeviceId, 0x02), ZX_ERR_TIMED_OUT);
  EXPECT_EQ(hci.cancel_all_count(), 1u);
  EXPECT_EQ(hci.last_cancel_all(),
            (std::optional<std::pair<uint32_t, uint8_t>>{{kDeviceId, 0x02}}));
  EXPECT_EQ(cancel_args, (std::optional<std::pair<uint32_t, uint8_t>>{{kDeviceId, 0x02}}));
  // With a hook installed, pending requests stay queued until unhooked.
  EXPECT_EQ(completed_status.load(), ZX_ERR_SHOULD_WAIT);

  hci.set_cancel_all_hook(nullptr);
  EXPECT_EQ(hci.UsbHciCancelAll(kDeviceId, 0x02), ZX_OK);
  EXPECT_EQ(hci.cancel_all_count(), 2u);
  EXPECT_EQ(completed_status.load(), ZX_ERR_CANCELED);
}

TEST(TestFakes, FakeHciTracksConnectToEndpointHookAndCounter) {
  std::optional<std::pair<uint32_t, uint8_t>> connect_args;
  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(loop.StartThread("fake-hci-connect-hook-test"));
  FakeHci hci(loop.dispatcher());
  auto clear_hooks = fit::defer([&hci] { hci.ClearHooks(); });
  auto shutdown_loop = fit::defer([&loop] { loop.Shutdown(); });

  auto hci_endpoints = fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci>::Create();
  fidl::BindServer(loop.dispatcher(), std::move(hci_endpoints.server), &hci);
  fidl::WireSyncClient<fuchsia_hardware_usb_hci::UsbHci> client(std::move(hci_endpoints.client));

  hci.set_connect_to_endpoint_hook([&](uint32_t device_id, uint8_t ep_address) {
    connect_args = std::make_pair(device_id, ep_address);
    return ZX_ERR_BAD_STATE;
  });
  {
    auto ep_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto connect_res = client->ConnectToEndpoint(kDeviceId, 0x81, std::move(ep_endpoints.server));
    ASSERT_OK(connect_res.status());
    ASSERT_TRUE(connect_res->is_error());
    EXPECT_EQ(connect_res->error_value(), ZX_ERR_BAD_STATE);
    EXPECT_EQ(hci.connect_to_endpoint_count(), 1u);
    EXPECT_EQ(connect_args, (std::optional<std::pair<uint32_t, uint8_t>>{{kDeviceId, 0x81}}));
  }

  hci.set_connect_to_endpoint_hook([&](uint32_t device_id, uint8_t ep_address) {
    connect_args = std::make_pair(device_id, ep_address);
    return ZX_OK;
  });
  {
    auto ep_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto connect_res = client->ConnectToEndpoint(kDeviceId, 0x04, std::move(ep_endpoints.server));
    ASSERT_OK(connect_res.status());
    EXPECT_TRUE(connect_res->is_ok());
    EXPECT_EQ(hci.connect_to_endpoint_count(), 2u);
    EXPECT_EQ(connect_args, (std::optional<std::pair<uint32_t, uint8_t>>{{kDeviceId, 0x04}}));
  }

  hci.set_connect_to_endpoint_hook(nullptr);
  {
    auto ep_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto connect_res = client->ConnectToEndpoint(kDeviceId, 0x05, std::move(ep_endpoints.server));
    ASSERT_OK(connect_res.status());
    EXPECT_TRUE(connect_res->is_ok());
    EXPECT_EQ(hci.connect_to_endpoint_count(), 3u);
    EXPECT_EQ(connect_args, (std::optional<std::pair<uint32_t, uint8_t>>{{kDeviceId, 0x04}}));
  }
}

TEST(TestFakes, FakeHciClearHooksRestoresDefaultBehavior) {
  std::atomic<size_t> hook_calls = 0;
  std::atomic<zx_status_t> completed_status = ZX_ERR_SHOULD_WAIT;
  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  ASSERT_OK(loop.StartThread("fake-hci-clear-hooks-test"));
  FakeHci hci(loop.dispatcher());
  auto clear_hooks = fit::defer([&hci] { hci.ClearHooks(); });
  auto complete_remaining =
      fit::defer([&hci] { hci.pending_requests().CompleteAll(ZX_ERR_CANCELED, 0); });
  auto shutdown_loop = fit::defer([&loop] { loop.Shutdown(); });

  hci.set_enable_endpoint_hook(
      [&](uint32_t, const usb_endpoint_descriptor_t*, const usb_ss_ep_comp_descriptor_t*, bool) {
        hook_calls.fetch_add(1);
        return ZX_OK;
      });
  hci.set_reset_endpoint_hook([&](uint32_t, uint8_t) {
    hook_calls.fetch_add(1);
    return ZX_ERR_IO;
  });
  hci.set_cancel_all_hook([&](uint32_t, uint8_t) {
    hook_calls.fetch_add(1);
    return ZX_ERR_TIMED_OUT;
  });
  hci.set_connect_to_endpoint_hook([&](uint32_t, uint8_t) {
    hook_calls.fetch_add(1);
    return ZX_ERR_BAD_STATE;
  });

  const usb_endpoint_descriptor_t ep_desc{};
  auto hci_endpoints = fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci>::Create();
  fidl::BindServer(loop.dispatcher(), std::move(hci_endpoints.server), &hci);
  fidl::WireSyncClient<fuchsia_hardware_usb_hci::UsbHci> client(std::move(hci_endpoints.client));

  // Verify each installed hook runs before calling `ClearHooks()`.
  EXPECT_EQ(hci.UsbHciEnableEndpoint(kDeviceId, &ep_desc, nullptr, true), ZX_OK);
  EXPECT_EQ(hci.UsbHciResetEndpoint(kDeviceId, 0x81), ZX_ERR_IO);
  EXPECT_EQ(hci.UsbHciCancelAll(kDeviceId, 0x02), ZX_ERR_TIMED_OUT);
  {
    auto ep_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto res = client->ConnectToEndpoint(kDeviceId, 0x81, std::move(ep_endpoints.server));
    ASSERT_OK(res.status());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  }
  EXPECT_EQ(hook_calls.load(), 4u);

  const usb_request_complete_callback_t record_cb = {
      .callback = [](void* ctx, usb_request_t* r) {
        static_cast<std::atomic<zx_status_t>*>(ctx)->store(r->response.status);
        usb_request_release(r);
      },
      .ctx = &completed_status,
  };
  std::optional<usb::Request<void>> req;
  ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 0x02, hci.UsbHciGetRequestSize()));
  ASSERT_TRUE(req.has_value());
  if (!req.has_value()) {
    return;
  }
  req->request()->header.device_id = kDeviceId;
  hci.UsbHciRequestQueue(req->take(), &record_cb);

  hci.ClearHooks();

  EXPECT_EQ(hci.UsbHciEnableEndpoint(kDeviceId, &ep_desc, nullptr, true), ZX_ERR_BAD_STATE);
  EXPECT_EQ(hci.UsbHciResetEndpoint(kDeviceId, 0x81), ZX_OK);
  EXPECT_EQ(hci.UsbHciCancelAll(kDeviceId, 0x02), ZX_OK);
  EXPECT_EQ(completed_status.load(), ZX_ERR_CANCELED);
  {
    auto ep_endpoints = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto res = client->ConnectToEndpoint(kDeviceId, 0x81, std::move(ep_endpoints.server));
    ASSERT_OK(res.status());
    EXPECT_TRUE(res->is_ok());
  }
  EXPECT_EQ(hook_calls.load(), 4u);
}

constexpr zx::duration kTestTimeout = zx::sec(10);

// Polls until `thread` enters `ZX_THREAD_STATE_BLOCKED_FUTEX` (waiting on a
// mutex such as `ep0_cancel_lock_`, `set_config_lock_`, or `lang_ids_lock_`),
// or fails immediately if `unexpected_progress` fires.
void WaitForThreadBlocked(const zx::thread& thread, const std::atomic<bool>& unexpected_progress) {
  ASSERT_TRUE(thread.is_valid());
  const zx::time deadline = zx::deadline_after(kTestTimeout);
  while (true) {
    ASSERT_FALSE(unexpected_progress.load());
    zx_info_thread_t info = {};
    ASSERT_OK(thread.get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr));
    if (info.state == ZX_THREAD_STATE_BLOCKED_FUTEX) {
      return;
    }
    ASSERT_NE(info.state, ZX_THREAD_STATE_DEAD);
    ASSERT_LT(zx::clock::get_monotonic(), deadline);
    zx::nanosleep(zx::deadline_after(zx::usec(100)));
  }
}

struct StandaloneUsbDevice {
  async_dispatcher_t* dispatcher = nullptr;
  std::unique_ptr<FakeHci> hci;
  std::optional<ScopedHciServer> hci_server;
  fbl::RefPtr<FakeTimer> timer;
  fbl::RefPtr<UsbDevice> dev;
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb_device::Device>> dev_binding;
  fidl::ClientEnd<fuchsia_hardware_usb_device::Device> dev_client_end;
  bool released = false;

  void Init(async_dispatcher_t* disp, std::unique_ptr<FakeHci> custom_hci = nullptr,
            bool init_device = true) {
    dispatcher = disp;
    hci = custom_hci ? std::move(custom_hci) : std::make_unique<FakeHci>(dispatcher);
    timer = fbl::MakeRefCounted<FakeTimer>();

    auto hci_endpoints = fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci>::Create();
    hci_server.emplace(hci.get(), std::move(hci_endpoints.server));
    auto dev_endpoints = fidl::Endpoints<fuchsia_hardware_usb_device::Device>::Create();
    dev_client_end = std::move(dev_endpoints.client);

    zx::result init_res = fdf::RunOnDispatcherSync(dispatcher, [&] {
      dev = fbl::MakeRefCounted<UsbDevice>(ddk::UsbHciProtocolClient(hci->proto()),
                                           std::move(hci_endpoints.client), kDeviceId, kHubId,
                                           kDeviceSpeed, timer, dispatcher);
      if (init_device) {
        ASSERT_OK(dev->Init());
      }
      dev_binding.emplace(dispatcher, std::move(dev_endpoints.server), dev.get(),
                          fidl::kIgnoreBindingClosure);
    });
    ASSERT_TRUE(init_res.is_ok());
    ASSERT_NE(dev.get(), nullptr);
  }

  fidl::WireSyncClient<fuchsia_hardware_usb::Usb> BindUsbClient() {
    auto usb_endpoints = fidl::Endpoints<fuchsia_hardware_usb::Usb>::Create();
    zx::result res = fdf::RunOnDispatcherSync(
        dispatcher, [&] { dev->BindUsbServer(dispatcher, std::move(usb_endpoints.server)); });
    EXPECT_OK(res);
    return fidl::WireSyncClient<fuchsia_hardware_usb::Usb>(std::move(usb_endpoints.client));
  }

  ddk::UsbProtocolClient usb_protocol() { return DeviceTest::GetUsbProtocol(*dev); }

  void Release() {
    if (released || !dev) {
      return;
    }
    released = true;
    hci->ClearHooks();
    timer->set_timeout_handler(nullptr);
    zx::result res = fdf::RunOnDispatcherSync(dispatcher, [&] {
      dev_binding.reset();
      dev.reset();
    });
    EXPECT_OK(res);
    hci_server.reset();
  }

  ~StandaloneUsbDevice() { Release(); }
};

class StandaloneDeviceTest : public zxtest::Test {
 private:
  // Declared first so that it outlives everything that uses its dispatchers.
  fdf_testing::DriverRuntime runtime_;

 public:
  void SetUp() override {
    dispatcher_ =
        std::make_unique<fdf::UnownedSynchronizedDispatcher>(runtime_.StartBackgroundDispatcher());
  }

  void TearDown() override { dispatcher_.reset(); }

  async_dispatcher_t* dispatcher() const { return (*dispatcher_)->async_dispatcher(); }

 private:
  fdf_testing::ScopedGlobalLogger logger_;
  std::unique_ptr<fdf::UnownedSynchronizedDispatcher> dispatcher_;
};

void CompleteStringControl(usb::BorrowedRequest<void> req, std::string_view text) {
  const size_t len = 2u + (text.size() * 2u);
  if (len > 255u) {
    std::move(req).Complete(ZX_ERR_INVALID_ARGS, 0);
    ASSERT_LE(len, 255u);
    return;
  }
  uint8_t buf[256] = {};
  buf[0] = static_cast<uint8_t>(len);
  buf[1] = static_cast<uint8_t>(fdescriptor::DescriptorType::kString);
  for (size_t i = 0; i < text.size(); ++i) {
    buf[2u + (i * 2u)] = static_cast<uint8_t>(text[i]);
    buf[2u + (i * 2u) + 1u] = 0;
  }
  void* mapped = nullptr;
  if (req.Mmap(&mapped) == ZX_OK) {
    memcpy(mapped, buf, len);
    std::move(req).Complete(ZX_OK, len);
  } else {
    std::move(req).Complete(ZX_ERR_INTERNAL, 0);
  }
}

auto MakeXhciResetHook(std::atomic<bool>& ep0_stalled) {
  return [&ep0_stalled](uint32_t device_id, uint8_t ep_address) {
    EXPECT_EQ(device_id, kDeviceId);
    EXPECT_EQ(ep_address, 0u);
    return ep0_stalled.exchange(false) ? ZX_OK : ZX_ERR_INVALID_ARGS;
  };
}

TEST_F(StandaloneDeviceTest, GetStringDescriptorLangIdStallResetsEp0OnceAndFallsBackToUsEnglish) {
  std::atomic<bool> ep0_stalled = false;
  std::atomic<size_t> wait_calls = 0;
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  fixture.hci->set_reset_endpoint_hook(MakeXhciResetHook(ep0_stalled));
  fixture.hci->set_custom_control_handling(true);
  fixture.timer->set_timeout_handler([&](sync_completion_t* completion, zx_duration_t) {
    const size_t idx = wait_calls.fetch_add(1);
    std::optional<usb::BorrowedRequest<void>> req =
        fixture.hci->WaitForPendingRequest(kTestTimeout);
    EXPECT_TRUE(req.has_value());
    if (req.has_value()) {
      if (idx == 0) {
        ep0_stalled.store(true);
        std::move(*req).Complete(ZX_ERR_IO_REFUSED, 0);
      } else {
        EXPECT_EQ(le16toh(req->request()->setup.w_index), 0x0409u);
        CompleteStringControl(std::move(*req), "OK");
      }
    }
    return sync_completion_wait(completion, kTestTimeout.get());
  });

  fidl::WireSyncClient<fuchsia_hardware_usb_device::Device> dev_client(
      std::move(fixture.dev_client_end));
  auto res = dev_client->GetStringDescriptor(1, MakeConstant<uint16_t, 2>("ES"));
  ASSERT_TRUE(res.ok());
  EXPECT_OK(res.value().s);
  EXPECT_EQ(res.value().actual_lang_id, 0x0409);
  EXPECT_EQ(std::string_view(res.value().desc.data(), res.value().desc.size()), "OK");
  EXPECT_EQ(fixture.hci->reset_endpoint_count(), 1u);
}

TEST_F(StandaloneDeviceTest, GetStringDescriptorTransientStallRetriesOnce) {
  std::atomic<bool> ep0_stalled = false;
  std::atomic<size_t> stall_budget = 1;
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  fidl::WireSyncClient<fuchsia_hardware_usb_device::Device> dev_client(
      std::move(fixture.dev_client_end));

  auto warm = dev_client->GetStringDescriptor(1, MakeConstant<uint16_t, 2>("EN"));
  ASSERT_TRUE(warm.ok());
  ASSERT_OK(warm.value().s);

  fixture.hci->set_reset_endpoint_hook(MakeXhciResetHook(ep0_stalled));
  fixture.hci->set_custom_control_handling(true);
  fixture.timer->set_timeout_handler([&](sync_completion_t* completion, zx_duration_t) {
    std::optional<usb::BorrowedRequest<void>> req =
        fixture.hci->WaitForPendingRequest(kTestTimeout);
    EXPECT_TRUE(req.has_value());
    if (req.has_value()) {
      if (stall_budget.load() > 0) {
        stall_budget.fetch_sub(1);
        ep0_stalled.store(true);
        std::move(*req).Complete(ZX_ERR_IO_REFUSED, 0);
      } else {
        CompleteStringControl(std::move(*req), "Hi");
      }
    }
    return sync_completion_wait(completion, kTestTimeout.get());
  });

  auto transient = dev_client->GetStringDescriptor(2, MakeConstant<uint16_t, 2>("EN"));
  ASSERT_TRUE(transient.ok());
  EXPECT_OK(transient.value().s);
  EXPECT_EQ(std::string_view(transient.value().desc.data(), transient.value().desc.size()), "Hi");
  EXPECT_EQ(fixture.hci->reset_endpoint_count(), 1u);
}

TEST_F(StandaloneDeviceTest, GetStringDescriptorPersistentStallFailsAfterRetry) {
  std::atomic<bool> ep0_stalled = false;
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  fidl::WireSyncClient<fuchsia_hardware_usb_device::Device> dev_client(
      std::move(fixture.dev_client_end));

  auto warm = dev_client->GetStringDescriptor(1, MakeConstant<uint16_t, 2>("EN"));
  ASSERT_TRUE(warm.ok());
  ASSERT_OK(warm.value().s);

  fixture.hci->set_reset_endpoint_hook(MakeXhciResetHook(ep0_stalled));
  fixture.hci->set_custom_control_handling(true);
  fixture.timer->set_timeout_handler([&](sync_completion_t* completion, zx_duration_t) {
    std::optional<usb::BorrowedRequest<void>> req =
        fixture.hci->WaitForPendingRequest(kTestTimeout);
    EXPECT_TRUE(req.has_value());
    if (req.has_value()) {
      ep0_stalled.store(true);
      std::move(*req).Complete(ZX_ERR_IO_REFUSED, 0);
    }
    return sync_completion_wait(completion, kTestTimeout.get());
  });

  const size_t queued_before = fixture.hci->request_queue_count();
  auto persistent = dev_client->GetStringDescriptor(2, MakeConstant<uint16_t, 2>("EN"));
  ASSERT_TRUE(persistent.ok());
  EXPECT_EQ(persistent.value().s, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(fixture.hci->request_queue_count(), queued_before + 2u);
  EXPECT_EQ(fixture.hci->reset_endpoint_count(), 2u);
}

TEST_F(StandaloneDeviceTest, GetStringDescriptorDisconnectDuringEp0ResetPropagatesNotPresent) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  fidl::WireSyncClient<fuchsia_hardware_usb_device::Device> dev_client(
      std::move(fixture.dev_client_end));

  auto warm = dev_client->GetStringDescriptor(1, MakeConstant<uint16_t, 2>("EN"));
  ASSERT_TRUE(warm.ok());
  ASSERT_OK(warm.value().s);

  fixture.hci->set_reset_endpoint_hook([](uint32_t, uint8_t) { return ZX_ERR_IO_NOT_PRESENT; });
  fixture.hci->set_custom_control_handling(true);
  fixture.timer->set_timeout_handler([&](sync_completion_t* completion, zx_duration_t) {
    std::optional<usb::BorrowedRequest<void>> req =
        fixture.hci->WaitForPendingRequest(kTestTimeout);
    EXPECT_TRUE(req.has_value());
    if (req.has_value()) {
      std::move(*req).Complete(ZX_ERR_IO_REFUSED, 0);
    }
    return sync_completion_wait(completion, kTestTimeout.get());
  });

  const size_t queued_before = fixture.hci->request_queue_count();
  auto disconnected = dev_client->GetStringDescriptor(2, MakeConstant<uint16_t, 2>("EN"));
  ASSERT_TRUE(disconnected.ok());
  EXPECT_EQ(disconnected.value().s, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(fixture.hci->request_queue_count(), queued_before + 1u);
  EXPECT_EQ(fixture.hci->reset_endpoint_count(), 1u);
}

TEST_F(StandaloneDeviceTest, GetStringDescriptorResetEndpointFailureMatrix) {
  struct Case {
    zx_status_t transfer_status;
    zx_status_t reset_status;
    zx_status_t expected_status;
  };
  const Case kCases[] = {
      {
          .transfer_status = ZX_ERR_IO_REFUSED,
          .reset_status = ZX_ERR_IO_NOT_PRESENT,
          .expected_status = ZX_ERR_IO_NOT_PRESENT,
      },
      {
          .transfer_status = ZX_ERR_IO_INVALID,
          .reset_status = ZX_ERR_IO_NOT_PRESENT,
          .expected_status = ZX_ERR_IO_NOT_PRESENT,
      },
      {
          .transfer_status = ZX_ERR_IO_REFUSED,
          .reset_status = ZX_ERR_IO,
          .expected_status = ZX_ERR_IO,
      },
      {
          .transfer_status = ZX_ERR_IO_INVALID,
          .reset_status = ZX_ERR_IO,
          .expected_status = ZX_ERR_IO,
      },
      {
          .transfer_status = ZX_ERR_IO_REFUSED,
          .reset_status = ZX_ERR_INVALID_ARGS,
          .expected_status = ZX_OK,
      },
      {
          .transfer_status = ZX_ERR_IO_INVALID,
          .reset_status = ZX_ERR_INVALID_ARGS,
          .expected_status = ZX_ERR_IO_INVALID,
      },
      {
          .transfer_status = ZX_ERR_IO_REFUSED,
          .reset_status = ZX_ERR_NOT_SUPPORTED,
          .expected_status = ZX_OK,
      },
      {
          .transfer_status = ZX_ERR_IO_INVALID,
          .reset_status = ZX_ERR_NOT_SUPPORTED,
          .expected_status = ZX_ERR_IO_INVALID,
      },
      {
          .transfer_status = ZX_ERR_IO_REFUSED,
          .reset_status = ZX_OK,
          .expected_status = ZX_OK,
      },
      {
          .transfer_status = ZX_ERR_IO_INVALID,
          .reset_status = ZX_OK,
          .expected_status = ZX_ERR_IO_INVALID,
      },
  };
  for (const Case& c : kCases) {
    StandaloneUsbDevice fixture;
    ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
    fixture.hci->set_reset_endpoint_hook(
        [reset_status = c.reset_status](uint32_t, uint8_t) { return reset_status; });
    fixture.hci->set_custom_control_handling(true);
    fixture.timer->set_timeout_handler([&](sync_completion_t* completion, zx_duration_t) {
      std::optional<usb::BorrowedRequest<void>> req =
          fixture.hci->WaitForPendingRequest(kTestTimeout);
      EXPECT_TRUE(req.has_value());
      if (req.has_value()) {
        std::move(*req).Complete(c.transfer_status, 0);
      }
      return sync_completion_wait(completion, kTestTimeout.get());
    });
    const size_t queued_before = fixture.hci->request_queue_count();
    fidl::WireSyncClient<fuchsia_hardware_usb_device::Device> dev_client(
        std::move(fixture.dev_client_end));
    auto res = dev_client->GetStringDescriptor(0, 0);
    ASSERT_TRUE(res.ok());
    EXPECT_EQ(res.value().s, c.expected_status);
    EXPECT_EQ(fixture.hci->reset_endpoint_count(), 1u);
    EXPECT_EQ(fixture.hci->request_queue_count(), queued_before + 1u);
    if (c.expected_status == ZX_OK) {
      ASSERT_EQ(res.value().desc.size(), 2u);
      EXPECT_EQ(static_cast<uint8_t>(res.value().desc[0]), 0x09u);
      EXPECT_EQ(static_cast<uint8_t>(res.value().desc[1]), 0x04u);
    } else {
      EXPECT_TRUE(res.value().desc.empty());
    }
  }
}

TEST_F(StandaloneDeviceTest, GetStringDescriptorNonStallErrorDoesNotRetry) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  fidl::WireSyncClient<fuchsia_hardware_usb_device::Device> dev_client(
      std::move(fixture.dev_client_end));
  auto warm = dev_client->GetStringDescriptor(1, MakeConstant<uint16_t, 2>("EN"));
  ASSERT_TRUE(warm.ok());
  ASSERT_OK(warm.value().s);

  fixture.hci->set_reset_endpoint_hook([](uint32_t, uint8_t) { return ZX_ERR_INVALID_ARGS; });
  fixture.hci->set_custom_control_handling(true);
  fixture.timer->set_timeout_handler([&](sync_completion_t* completion, zx_duration_t) {
    std::optional<usb::BorrowedRequest<void>> req =
        fixture.hci->WaitForPendingRequest(kTestTimeout);
    EXPECT_TRUE(req.has_value());
    if (req.has_value()) {
      std::move(*req).Complete(ZX_ERR_IO_INVALID, 0);
    }
    return sync_completion_wait(completion, kTestTimeout.get());
  });
  const size_t queued_before = fixture.hci->request_queue_count();
  auto res = dev_client->GetStringDescriptor(2, MakeConstant<uint16_t, 2>("EN"));
  ASSERT_TRUE(res.ok());
  EXPECT_EQ(res.value().s, ZX_ERR_IO_INVALID);
  EXPECT_TRUE(res.value().desc.empty());
  EXPECT_EQ(fixture.hci->request_queue_count(), queued_before + 1u);
  EXPECT_EQ(fixture.hci->reset_endpoint_count(), 1u);
}

struct Ep0ResetGateState {
  sync_completion_t reset0_entered;
  sync_completion_t release_reset0;
  std::atomic<size_t> reset0_calls = 0;
  std::atomic<size_t> reset_nonzero_calls = 0;
  std::atomic<size_t> active_ep0_ops = 0;
  std::atomic<size_t> max_concurrent_ep0_ops = 0;
};

struct ResetCbState {
  sync_completion_t done;
  std::atomic<zx_status_t> status{ZX_ERR_INTERNAL};
};

using ProbeRequest = usb::CallbackRequest<sizeof(max_align_t)>;

zx_status_t AllocResetProbeRequest(size_t req_size, uint8_t ep_address,
                                   std::optional<ProbeRequest>* out_req,
                                   std::shared_ptr<ResetCbState>* out_state) {
  auto cb_state = std::make_shared<ResetCbState>();
  const zx_status_t status =
      ProbeRequest::Alloc(out_req, 0, 0, req_size, [cb_state](ProbeRequest r) {
        cb_state->status.store(r.request()->response.status);
        sync_completion_signal(&cb_state->done);
      });
  if (status != ZX_OK) {
    return status;
  }
  if (!out_req->has_value()) {
    return ZX_ERR_NO_MEMORY;
  }
  ProbeRequest& req = **out_req;
  req.request()->reset = true;
  req.request()->reset_address = ep_address;
  *out_state = std::move(cb_state);
  return ZX_OK;
}

std::shared_ptr<Ep0ResetGateState> InstallEp0ResetGateHook(FakeHci* hci) {
  auto state = std::make_shared<Ep0ResetGateState>();
  hci->set_reset_endpoint_hook([state](uint32_t, uint8_t ep_address) {
    if (ep_address == 1) {
      state->reset_nonzero_calls.fetch_add(1);
      return ZX_OK;
    }
    if (ep_address == 3) {
      return ZX_ERR_BAD_STATE;
    }
    if (ep_address != 0) {
      return ZX_OK;
    }
    const size_t active = state->active_ep0_ops.fetch_add(1) + 1;
    size_t prev_max = state->max_concurrent_ep0_ops.load();
    while (active > prev_max &&
           !state->max_concurrent_ep0_ops.compare_exchange_weak(prev_max, active)) {
    }
    state->reset0_calls.fetch_add(1);
    sync_completion_signal(&state->reset0_entered);
    EXPECT_OK(sync_completion_wait(&state->release_reset0, kTestTimeout.get()));
    state->active_ep0_ops.fetch_sub(1);
    return ZX_OK;
  });
  return state;
}

void AssertReset0ContenderBlocks(ddk::UsbProtocolClient usb_proto,
                                 const std::shared_ptr<Ep0ResetGateState>& state) {
  std::atomic<bool> contender_done = false;
  std::atomic<zx_status_t> contender_status = ZX_ERR_INTERNAL;
  sync_completion_t contender_started;
  zx::thread contender_handle;
  std::thread t_contender;
  auto join_contender = fit::defer([&] {
    sync_completion_signal(&state->release_reset0);
    if (t_contender.joinable()) {
      t_contender.join();
    }
  });
  t_contender = std::thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &contender_handle));
    sync_completion_signal(&contender_started);
    contender_status.store(usb_proto.ResetEndpoint(0));
    contender_done.store(true);
  });
  ASSERT_OK(sync_completion_wait(&contender_started, kTestTimeout.get()));
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlocked(contender_handle, contender_done));
  EXPECT_EQ(state->reset0_calls.load(), 1u);

  sync_completion_signal(&state->release_reset0);
  t_contender.join();
  join_contender.cancel();
  EXPECT_OK(contender_status.load());
}

TEST_F(StandaloneDeviceTest, UsbResetEndpointZeroSerializesAndAllowsNonZeroEndpoints) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  ddk::UsbProtocolClient usb_proto = fixture.usb_protocol();

  std::shared_ptr<Ep0ResetGateState> state = InstallEp0ResetGateHook(fixture.hci.get());
  std::atomic<zx_status_t> first_reset_status = ZX_ERR_INTERNAL;
  std::thread t_first;
  auto join_first = fit::defer([&] {
    sync_completion_signal(&state->release_reset0);
    if (t_first.joinable()) {
      t_first.join();
    }
  });

  t_first = std::thread([&] { first_reset_status.store(usb_proto.ResetEndpoint(0)); });
  ASSERT_OK(sync_completion_wait(&state->reset0_entered, kTestTimeout.get()));

  EXPECT_OK(usb_proto.ResetEndpoint(1));
  EXPECT_EQ(state->reset_nonzero_calls.load(), 1u);

  ASSERT_NO_FATAL_FAILURE(AssertReset0ContenderBlocks(usb_proto, state));
  t_first.join();
  join_first.cancel();
  EXPECT_OK(first_reset_status.load());
  EXPECT_EQ(state->reset0_calls.load(), 2u);
  EXPECT_EQ(state->max_concurrent_ep0_ops.load(), 1u);
}

TEST_F(StandaloneDeviceTest, CallbackDispatcherResetZeroSerializesUnderEp0CancelLock) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  ddk::UsbProtocolClient usb_proto = fixture.usb_protocol();

  std::shared_ptr<Ep0ResetGateState> state = InstallEp0ResetGateHook(fixture.hci.get());
  std::shared_ptr<ResetCbState> cb_state;
  std::optional<ProbeRequest> reset0_req;
  ASSERT_OK(AllocResetProbeRequest(fixture.dev->UsbGetRequestSize(), 0, &reset0_req, &cb_state));
  if (!reset0_req.has_value()) {
    return;
  }

  auto release_reset0 = fit::defer([&] { sync_completion_signal(&state->release_reset0); });
  reset0_req->Queue(usb_proto);
  ASSERT_OK(sync_completion_wait(&state->reset0_entered, kTestTimeout.get()));

  ASSERT_NO_FATAL_FAILURE(AssertReset0ContenderBlocks(usb_proto, state));
  release_reset0.cancel();
  ASSERT_OK(sync_completion_wait(&cb_state->done, kTestTimeout.get()));
  EXPECT_OK(cb_state->status.load());
  EXPECT_EQ(state->reset0_calls.load(), 2u);
  EXPECT_EQ(state->max_concurrent_ep0_ops.load(), 1u);
}

TEST_F(StandaloneDeviceTest, ControlErrorRecoveryResetZeroSerializesUnderEp0CancelLock) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  ddk::UsbProtocolClient usb_proto = fixture.usb_protocol();

  std::shared_ptr<Ep0ResetGateState> state = InstallEp0ResetGateHook(fixture.hci.get());
  fixture.hci->SetErrorState(ZX_ERR_IO_REFUSED);

  std::atomic<zx_status_t> control_status = ZX_ERR_INTERNAL;
  std::thread t_control;
  auto join_control = fit::defer([&] {
    fixture.hci->SetErrorState(ZX_OK);
    sync_completion_signal(&state->release_reset0);
    if (t_control.joinable()) {
      t_control.join();
    }
  });

  t_control = std::thread([&] {
    uint8_t buf[sizeof(usb_device_descriptor_t)] = {};
    size_t actual = 0;
    control_status.store(usb_proto.ControlIn(
        kStandardDeviceIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice, 0), 0, kTestTimeout.get(), buf,
        sizeof(buf), &actual));
  });
  ASSERT_OK(sync_completion_wait(&state->reset0_entered, kTestTimeout.get()));

  ASSERT_NO_FATAL_FAILURE(AssertReset0ContenderBlocks(usb_proto, state));
  t_control.join();
  join_control.cancel();
  fixture.hci->SetErrorState(ZX_OK);
  EXPECT_EQ(control_status.load(), ZX_ERR_IO_REFUSED);
  EXPECT_EQ(state->reset0_calls.load(), 2u);
  EXPECT_EQ(state->max_concurrent_ep0_ops.load(), 1u);
}

TEST_F(StandaloneDeviceTest, UsbCancelAllDrainsResetRequestsUnderEp0CancelLock) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  ddk::UsbProtocolClient usb_proto = fixture.usb_protocol();

  std::shared_ptr<Ep0ResetGateState> state = InstallEp0ResetGateHook(fixture.hci.get());

  std::shared_ptr<ResetCbState> drain_reset0_state;
  std::optional<ProbeRequest> drain_reset0_req;
  ASSERT_OK(AllocResetProbeRequest(fixture.dev->UsbGetRequestSize(), 0, &drain_reset0_req,
                                   &drain_reset0_state));
  if (!drain_reset0_req.has_value()) {
    return;
  }
  ProbeRequest& drain_reset0 = *drain_reset0_req;

  std::shared_ptr<ResetCbState> drain_reset1_state;
  std::optional<ProbeRequest> drain_reset1_req;
  ASSERT_OK(AllocResetProbeRequest(fixture.dev->UsbGetRequestSize(), 1, &drain_reset1_req,
                                   &drain_reset1_state));
  if (!drain_reset1_req.has_value()) {
    return;
  }
  ProbeRequest& drain_reset1 = *drain_reset1_req;

  std::shared_ptr<ResetCbState> extra_reset_state;
  std::optional<ProbeRequest> extra_reset_req;
  ASSERT_OK(AllocResetProbeRequest(fixture.dev->UsbGetRequestSize(), 3, &extra_reset_req,
                                   &extra_reset_state));
  if (!extra_reset_req.has_value()) {
    return;
  }
  ProbeRequest& extra_reset = *extra_reset_req;

  std::atomic<zx_status_t> cancel_status = ZX_ERR_INTERNAL;
  std::thread t_cancel;
  // Declared before `join_cancel` (so destroyed after `join_cancel` joins `t_cancel`), ensuring
  // `fixture.Release()` shuts down `callback_dispatcher_` before `drain_reset*` and `extra_reset`
  // unwind even on early failure.
  auto release_fixture = fit::defer([&] { fixture.Release(); });
  auto join_cancel = fit::defer([&] {
    sync_completion_signal(&state->release_reset0);
    if (t_cancel.joinable()) {
      t_cancel.join();
    }
  });

  // Queue reset requests during `hci_.CancelAll()` so `UsbCancelAll()` must drain them on
  // `callback_dispatcher_` before returning.
  fixture.hci->set_cancel_all_hook([&](uint32_t, uint8_t) {
    drain_reset0.Queue(usb_proto);
    drain_reset1.Queue(usb_proto);
    return ZX_OK;
  });

  t_cancel = std::thread([&] { cancel_status.store(usb_proto.CancelAll(0)); });

  ASSERT_OK(sync_completion_wait(&state->reset0_entered, kTestTimeout.get()));

  // Verify `CompleteQueuedRequests()` dropped `callback_lock_` before calling `UsbResetEndpoint()`:
  // `Queue(usb_proto)` acquires `callback_lock_` via `RequestComplete()` -> `QueueCallback()`.
  extra_reset.Queue(usb_proto);

  ASSERT_NO_FATAL_FAILURE(AssertReset0ContenderBlocks(usb_proto, state));
  t_cancel.join();
  join_cancel.cancel();
  EXPECT_TRUE(sync_completion_signaled(&drain_reset0_state->done));
  EXPECT_TRUE(sync_completion_signaled(&drain_reset1_state->done));
  ASSERT_OK(sync_completion_wait(&extra_reset_state->done, kTestTimeout.get()));
  EXPECT_OK(cancel_status.load());
  EXPECT_OK(drain_reset0_state->status.load());
  EXPECT_OK(drain_reset1_state->status.load());
  EXPECT_EQ(extra_reset_state->status.load(), ZX_ERR_BAD_STATE);
  EXPECT_EQ(state->reset0_calls.load(), 2u);
  EXPECT_EQ(state->reset_nonzero_calls.load(), 1u);
  EXPECT_EQ(state->max_concurrent_ep0_ops.load(), 1u);
}

TEST_F(DeviceTest, GetStringDescriptorLanguageTableNullBufferBounds) {
  auto usb = get_usb_protocol();
  const size_t queue_before = hci().request_queue_count();
  // Validate before `lang_ids_` discovery or EP0 I/O when `desc_id != 0`.
  uint16_t actual_lang_id = 0x1234;
  size_t actual = 99;
  EXPECT_EQ(usb.GetStringDescriptor(1, 0x0409, &actual_lang_id, nullptr, 8, &actual),
            ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(actual_lang_id, 0x1234u);
  EXPECT_EQ(actual, 99u);
  EXPECT_EQ(hci().request_queue_count(), queue_before);

  actual = 99;
  EXPECT_OK(usb.GetStringDescriptor(0, 0, nullptr, nullptr, 0, &actual));
  EXPECT_EQ(actual, 0u);

  actual = 99;
  EXPECT_EQ(usb.GetStringDescriptor(0, 0, nullptr, nullptr, 1, &actual), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(actual, 99u);
  EXPECT_EQ(usb.GetStringDescriptor(0, 0, nullptr, nullptr, 4, &actual), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(actual, 99u);
}

// Completes a held control request in `hci` to exercise late-free paths.
void CompleteHeldRequest(FakeHci& hci, zx_status_t status) {
  std::optional<usb::BorrowedRequest<void>> late = hci.WaitForPendingRequest(kTestTimeout);
  ASSERT_TRUE(late.has_value());
  if (late.has_value()) {
    std::move(*late).Complete(status, 0);
  }
}

class ScopedControlMock {
 public:
  ScopedControlMock(FakeHci& hci, FakeTimer& timer) : hci_(hci), timer_(timer) {
    hci_.set_custom_control_handling(true);
  }
  ~ScopedControlMock() {
    timer_.set_timeout_handler(nullptr);
    hci_.ClearHooks();
    hci_.pending_requests().CompleteAll(ZX_ERR_CANCELED, 0);
    hci_.set_custom_control_handling(false);
  }

 private:
  FakeHci& hci_;
  FakeTimer& timer_;
};

TEST_F(StandaloneDeviceTest, ReinitializeSerializesWithSetConfiguration) {
  sync_completion_t first_entered;
  sync_completion_t release_first;
  std::atomic<size_t> call_count = 0;
  std::atomic<size_t> active_controls = 0;
  std::atomic<size_t> max_active_controls = 0;
  std::atomic<bool> unexpected_concurrent = false;
  std::vector<uint16_t> config_values;
  fbl::Mutex config_lock;

  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));

  ddk::UsbProtocolClient usb_proto = fixture.usb_protocol();
  ASSERT_OK(usb_proto.ResetDevice());

  fixture.hci->set_custom_control_handling(true);
  fixture.timer->set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    EXPECT_EQ(duration, ZX_TIME_INFINITE);
    const size_t now = active_controls.fetch_add(1) + 1;
    if (now > 1) {
      unexpected_concurrent.store(true);
    }
    size_t prev = max_active_controls.load();
    while (now > prev && !max_active_controls.compare_exchange_weak(prev, now)) {
    }
    auto dec = fit::defer([&] { active_controls.fetch_sub(1); });
    if (call_count.fetch_add(1) == 0) {
      sync_completion_signal(&first_entered);
      EXPECT_OK(sync_completion_wait(&release_first, kTestTimeout.get()));
    }
    std::optional<usb::BorrowedRequest<void>> request =
        fixture.hci->WaitForPendingRequest(kTestTimeout);
    EXPECT_TRUE(request.has_value());
    if (request.has_value()) {
      {
        fbl::AutoLock lock(&config_lock);
        config_values.push_back(request->request()->setup.w_value);
      }
      std::move(*request).Complete(ZX_OK, 0);
    }
    return sync_completion_wait(completion, kTestTimeout.get());
  });

  fidl::WireSyncClient<fuchsia_hardware_usb_device::Device> dev_client(
      std::move(fixture.dev_client_end));

  // Part 1: `UsbSetConfiguration(2)` holds `set_config_lock_` while
  // `Reinitialize()` contends and `GetConfiguration()` stays unblocked.
  zx_status_t set_cfg1_status = ZX_ERR_INTERNAL;
  zx_status_t reinit_status = ZX_ERR_INTERNAL;
  sync_completion_t reinit_handle_ready;
  zx::thread reinit_handle;
  std::thread t_set_cfg1;
  std::thread t_reinit;
  auto join_part1 = fit::defer([&] {
    sync_completion_signal(&release_first);
    if (t_reinit.joinable()) {
      t_reinit.join();
    }
    if (t_set_cfg1.joinable()) {
      t_set_cfg1.join();
    }
  });

  t_set_cfg1 = std::thread([&] { set_cfg1_status = usb_proto.SetConfiguration(2); });
  ASSERT_OK(sync_completion_wait(&first_entered, kTestTimeout.get()));

  t_reinit = std::thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &reinit_handle));
    sync_completion_signal(&reinit_handle_ready);
    reinit_status = fixture.dev->Reinitialize();
  });
  ASSERT_OK(sync_completion_wait(&reinit_handle_ready, kTestTimeout.get()));
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlocked(reinit_handle, unexpected_concurrent));

  auto cfg_res = dev_client->GetConfiguration();
  ASSERT_TRUE(cfg_res.ok());
  EXPECT_EQ(cfg_res.value().configuration, 1);

  sync_completion_signal(&release_first);
  t_set_cfg1.join();
  t_reinit.join();
  join_part1.cancel();

  EXPECT_OK(set_cfg1_status);
  EXPECT_OK(reinit_status);
  EXPECT_EQ(usb_proto.GetConfiguration(), 2);
  EXPECT_EQ(max_active_controls.load(), 1u);
  {
    fbl::AutoLock lock(&config_lock);
    EXPECT_EQ(config_values, (std::vector<uint16_t>{2, 2}));
  }

  // Part 2: `Reinitialize()` keeps `resetting_ = true` while `SetConfiguration`
  // blocks and `UsbResetDevice()` sees `ZX_ERR_BAD_STATE`.
  ASSERT_OK(usb_proto.ResetDevice());
  sync_completion_reset(&first_entered);
  sync_completion_reset(&release_first);
  call_count.store(0);
  {
    fbl::AutoLock lock(&config_lock);
    config_values.clear();
  }

  zx_status_t set_cfg2_status = ZX_ERR_INTERNAL;
  sync_completion_t set_cfg2_handle_ready;
  zx::thread set_cfg2_handle;
  std::thread t_reinit2;
  std::thread t_set_cfg2;
  auto join_part2 = fit::defer([&] {
    sync_completion_signal(&release_first);
    if (t_set_cfg2.joinable()) {
      t_set_cfg2.join();
    }
    if (t_reinit2.joinable()) {
      t_reinit2.join();
    }
  });

  reinit_status = ZX_ERR_INTERNAL;
  t_reinit2 = std::thread([&] { reinit_status = fixture.dev->Reinitialize(); });
  ASSERT_OK(sync_completion_wait(&first_entered, kTestTimeout.get()));
  EXPECT_EQ(usb_proto.ResetDevice(), ZX_ERR_BAD_STATE);

  t_set_cfg2 = std::thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &set_cfg2_handle));
    sync_completion_signal(&set_cfg2_handle_ready);
    set_cfg2_status = usb_proto.SetConfiguration(1);
  });
  ASSERT_OK(sync_completion_wait(&set_cfg2_handle_ready, kTestTimeout.get()));
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlocked(set_cfg2_handle, unexpected_concurrent));

  auto cfg_mid = dev_client->GetConfiguration();
  ASSERT_TRUE(cfg_mid.ok());
  EXPECT_EQ(cfg_mid.value().configuration, 2);

  sync_completion_signal(&release_first);
  t_reinit2.join();
  t_set_cfg2.join();
  join_part2.cancel();

  EXPECT_OK(reinit_status);
  EXPECT_OK(set_cfg2_status);
  EXPECT_EQ(usb_proto.GetConfiguration(), 1);
  EXPECT_EQ(max_active_controls.load(), 1u);
  {
    fbl::AutoLock lock(&config_lock);
    EXPECT_EQ(config_values, (std::vector<uint16_t>{2, 1}));
  }
}

TEST_F(StandaloneDeviceTest, ConcurrentGetStringDescriptorFetchesLangIdsOnce) {
  sync_completion_t entered_lang_fetch;
  sync_completion_t release_lang_fetch;
  std::atomic<size_t> lang_fetch_waits = 0;
  std::atomic<bool> unexpected_second_fetch = false;

  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  fixture.timer->set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    if (lang_fetch_waits.fetch_add(1) == 0) {
      sync_completion_signal(&entered_lang_fetch);
      EXPECT_OK(sync_completion_wait(&release_lang_fetch, kTestTimeout.get()));
    } else if (!sync_completion_signaled(&release_lang_fetch)) {
      unexpected_second_fetch.store(true);
    }
    return sync_completion_wait(completion, duration);
  });

  fidl::WireSyncClient<fuchsia_hardware_usb_device::Device> dev_client(
      std::move(fixture.dev_client_end));
  const size_t queue_count_before = fixture.hci->request_queue_count();

  auto fetch_string = [&](std::string* out) -> zx_status_t {
    uint8_t buf[fuchsia_hardware_usb_device::wire::kMaxStringDescSize] = {};
    size_t actual = 0;
    uint16_t actual_lang_id = 0;
    const zx_status_t st = fixture.dev->UsbGetStringDescriptor(
        1, MakeConstant<uint16_t, 2>("EN"), &actual_lang_id, buf, sizeof(buf), &actual);
    if (st == ZX_OK) {
      out->assign(reinterpret_cast<const char*>(buf), actual);
    }
    return st;
  };

  zx_status_t first_status = ZX_ERR_INTERNAL;
  zx_status_t second_status = ZX_ERR_INTERNAL;
  std::string first_str;
  std::string second_str;
  sync_completion_t second_handle_ready;
  zx::thread second_handle;
  std::thread t_first;
  std::thread t_second;
  auto join_all = fit::defer([&] {
    sync_completion_signal(&release_lang_fetch);
    if (t_second.joinable()) {
      t_second.join();
    }
    if (t_first.joinable()) {
      t_first.join();
    }
  });

  t_first = std::thread([&] { first_status = fetch_string(&first_str); });
  ASSERT_OK(sync_completion_wait(&entered_lang_fetch, kTestTimeout.get()));

  t_second = std::thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &second_handle));
    sync_completion_signal(&second_handle_ready);
    second_status = fetch_string(&second_str);
  });
  ASSERT_OK(sync_completion_wait(&second_handle_ready, kTestTimeout.get()));
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlocked(second_handle, unexpected_second_fetch));

  // GetConfiguration() stays unblocked while lang_ids_lock_ holds EP0.
  auto cfg_res = dev_client->GetConfiguration();
  ASSERT_TRUE(cfg_res.ok());
  EXPECT_EQ(cfg_res.value().configuration, 1);

  sync_completion_signal(&release_lang_fetch);
  t_first.join();
  t_second.join();
  join_all.cancel();

  EXPECT_OK(first_status);
  EXPECT_EQ(first_str, "Fuchsia");
  EXPECT_OK(second_status);
  EXPECT_EQ(second_str, "Fuchsia");
  // 1 lang_ids_ fetch + 2 string descriptor fetches (3 EP0 transfers total).
  EXPECT_EQ(fixture.hci->request_queue_count() - queue_count_before, 3u);
}

TEST_F(DeviceTest, SetConfigurationErrorPreservesCurrentConfiguration) {
  auto usb = get_usb_protocol();
  auto initial = get_fidl()->GetConfiguration();
  ASSERT_OK(initial.status());
  const uint8_t initial_config = initial.value().configuration;

  SetErrorState(ZX_ERR_IO_REFUSED);
  auto cleanup = fit::defer([&] { SetErrorState(ZX_OK); });
  EXPECT_EQ(usb.SetConfiguration(2), ZX_ERR_IO_REFUSED);
  cleanup.call();

  auto after = get_fidl()->GetConfiguration();
  ASSERT_OK(after.status());
  EXPECT_EQ(after.value().configuration, initial_config);
}

TEST_F(DeviceTest, ReinitializeFailureReturnsErrorAndClearsResetting) {
  auto usb = get_usb_protocol();
  ASSERT_OK(usb.ResetDevice());

  SetErrorState(ZX_ERR_IO_REFUSED);
  auto cleanup = fit::defer([&] { SetErrorState(ZX_OK); });
  EXPECT_EQ(get_device().Reinitialize(), ZX_ERR_IO_REFUSED);
  cleanup.call();

  EXPECT_OK(usb.ResetDevice());
}

TEST_F(DeviceTest, ControlTransferNonPositiveTimeoutDefaultsToFiveSeconds) {
  const fdescriptor::wire::UsbSetup kSetups[] = {
      {
          .bm_request_type = kStandardDeviceIn,
          .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
          .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice, 0),
          .w_index = 0,
          .w_length = sizeof(usb_device_descriptor_t),
      },
      {
          .bm_request_type = kStandardDeviceOut,
          .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
          .w_value = 1,
          .w_index = 0,
          .w_length = 0,
      },
      {
          .bm_request_type = kStandardInterfaceOut,
          .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
          .w_value = 0,
          .w_index = 0,
          .w_length = 0,
      },
  };
  struct TimeoutCase {
    zx_duration_t input_timeout;
    zx_duration_t expected_timeout;
  };
  const TimeoutCase kTimeouts[] = {
      {.input_timeout = 0, .expected_timeout = ZX_SEC(5)},
      {.input_timeout = -1, .expected_timeout = ZX_SEC(5)},
      {.input_timeout = ZX_MSEC(50), .expected_timeout = ZX_MSEC(50)},
  };
  for (const auto& setup : kSetups) {
    for (const TimeoutCase& tc : kTimeouts) {
      ScopedControlMock mock(hci(), timer());
      std::atomic<size_t> wait_calls = 0;
      std::atomic<zx_duration_t> observed_timeout = 0;
      set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
        if (wait_calls.fetch_add(1) == 0) {
          observed_timeout.store(duration);
          std::optional<usb::BorrowedRequest<void>> req = hci().WaitForPendingRequest(kTestTimeout);
          EXPECT_TRUE(req.has_value());
          if (req.has_value()) {
            const size_t actual =
                usb_request_is_in(setup.bm_request_type) ? sizeof(usb_device_descriptor_t) : 0u;
            std::move(*req).Complete(ZX_OK, actual);
          }
        }
        return sync_completion_wait(completion, duration);
      });
      auto res = get_usb_fidl()->ControlTransfer(setup, tc.input_timeout, {});
      ASSERT_TRUE(res.ok());
      ASSERT_TRUE(res->is_ok());
      EXPECT_EQ(wait_calls.load(), 1u);
      EXPECT_EQ(observed_timeout.load(), tc.expected_timeout);
    }
  }
}

TEST_F(DeviceTest, ControlTimeoutWithConcurrentNonStallErrorAndFailedCancelPreservesReqStatus) {
  ScopedControlMock mock(hci(), timer());
  sync_completion_t* control_completion = nullptr;
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t) {
    control_completion = completion;
    return ZX_ERR_TIMED_OUT;
  });
  hci().set_cancel_all_hook([&](uint32_t, uint8_t ep_address) -> zx_status_t {
    if (ep_address == 0) {
      auto req = hci().WaitForPendingRequest(kTestTimeout);
      EXPECT_TRUE(req.has_value());
      if (req.has_value()) {
        req->Complete(ZX_ERR_IO_DATA_INTEGRITY, 0);
        EXPECT_OK(sync_completion_wait(control_completion, kTestTimeout.get()));
      }
      return ZX_ERR_NOT_SUPPORTED;
    }
    return ZX_OK;
  });

  uint8_t buf[sizeof(usb_device_descriptor_t)] = {};
  size_t actual = 0;
  EXPECT_EQ(get_usb_protocol().ControlIn(
                kStandardDeviceIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
                usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice, 0), 0, ZX_MSEC(10),
                buf, sizeof(buf), &actual),
            ZX_ERR_IO_DATA_INTEGRITY);
}

TEST_F(DeviceTest, ControlTimeoutDisconnectCancelOverridesNonStallError) {
  struct DisconnectRaceCase {
    zx_status_t req_complete_status;
    zx_status_t expected_status;
  };
  const DisconnectRaceCase kCases[] = {
      {.req_complete_status = ZX_ERR_IO_INVALID, .expected_status = ZX_ERR_IO_NOT_PRESENT},
      {.req_complete_status = ZX_ERR_IO, .expected_status = ZX_ERR_IO_NOT_PRESENT},
      {.req_complete_status = ZX_OK, .expected_status = ZX_OK},
  };
  for (const DisconnectRaceCase& c : kCases) {
    ScopedControlMock mock(hci(), timer());
    const size_t reset_before = hci().reset_endpoint_count();
    sync_completion_t* control_completion = nullptr;
    set_timeout_handler([&](sync_completion_t* completion, zx_duration_t) {
      control_completion = completion;
      return ZX_ERR_TIMED_OUT;
    });
    hci().set_cancel_all_hook([&](uint32_t, uint8_t ep_address) -> zx_status_t {
      if (ep_address == 0) {
        const size_t actual = c.req_complete_status == ZX_OK ? sizeof(usb_device_descriptor_t) : 0u;
        auto req = hci().WaitForPendingRequest(kTestTimeout);
        EXPECT_TRUE(req.has_value());
        if (req.has_value()) {
          req->Complete(c.req_complete_status, actual);
          EXPECT_OK(sync_completion_wait(control_completion, kTestTimeout.get()));
        }
        return ZX_ERR_IO_NOT_PRESENT;
      }
      return ZX_OK;
    });

    uint8_t buf[sizeof(usb_device_descriptor_t)] = {};
    size_t actual = 0;
    EXPECT_EQ(
        get_usb_protocol().ControlIn(
            kStandardDeviceIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
            usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice, 0), 0, ZX_MSEC(10), buf,
            sizeof(buf), &actual),
        c.expected_status);
    EXPECT_EQ(hci().reset_endpoint_count(), reset_before);
  }
}

const fdescriptor::wire::UsbSetup kGetDeviceDescSetup{
    .bm_request_type = kStandardDeviceIn,
    .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
    .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice, 0),
    .w_index = 0,
    .w_length = sizeof(usb_device_descriptor_t),
};

TEST_F(DeviceTest, ControlTimeoutDisconnectAbandonsImmediately) {
  for (zx_status_t late_status : {ZX_ERR_IO_NOT_PRESENT, ZX_ERR_IO_INVALID}) {
    ScopedControlMock mock(hci(), timer());
    const size_t reset_before = hci().reset_endpoint_count();
    std::atomic<size_t> wait_calls = 0;
    std::atomic<size_t> cancel_calls = 0;
    set_timeout_handler([&](sync_completion_t*, zx_duration_t) {
      wait_calls.fetch_add(1);
      return ZX_ERR_TIMED_OUT;
    });
    hci().set_cancel_all_hook([&](uint32_t device_id, uint8_t ep_address) {
      EXPECT_EQ(device_id, kDeviceId);
      EXPECT_EQ(ep_address, 0u);
      cancel_calls.fetch_add(1);
      return ZX_ERR_IO_NOT_PRESENT;
    });

    auto res = get_usb_fidl()->ControlTransfer(kGetDeviceDescSetup, ZX_MSEC(50), {});
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(wait_calls.load(), 1u);
    EXPECT_EQ(cancel_calls.load(), 1u);
    EXPECT_EQ(hci().reset_endpoint_count(), reset_before);
    ASSERT_NO_FATAL_FAILURE(CompleteHeldRequest(hci(), late_status));
  }
}

TEST_F(StandaloneDeviceTest, AbandonedControlCompletesAfterDeviceDestruction) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));

  fixture.hci->set_custom_control_handling(true);
  fixture.timer->set_timeout_handler([&](sync_completion_t*, zx_duration_t) {
    EXPECT_TRUE(fixture.hci->WaitUntilPendingRequestQueued(kTestTimeout));
    return ZX_ERR_TIMED_OUT;
  });
  // Keep `CancelAll` failing across `fixture.Release()` (`~UsbDevice()` ->
  // `StopCallbackDispatcher()`) so the abandoned request stays held until after destruction.
  fixture.hci->set_cancel_all_status(ZX_ERR_IO_NOT_PRESENT);

  ddk::UsbProtocolClient usb_proto = fixture.usb_protocol();
  uint8_t buf[sizeof(usb_device_descriptor_t)] = {};
  size_t actual = 0;
  EXPECT_EQ(usb_proto.ControlIn(kStandardDeviceIn,
                                fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
                                usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice, 0), 0,
                                ZX_MSEC(50), buf, sizeof(buf), &actual),
            ZX_ERR_IO_NOT_PRESENT);

  // Destroy `UsbDevice` before the HCI returns the abandoned request; `ControlComplete()` must
  // free the request and its `ControlCompletion` state without referencing `UsbDevice`.
  const size_t cancel_before_release = fixture.hci->cancel_all_count();
  fixture.Release();
  EXPECT_EQ(fixture.hci->cancel_all_count(), cancel_before_release + 1u);
  ASSERT_NO_FATAL_FAILURE(CompleteHeldRequest(*fixture.hci, ZX_ERR_CANCELED));
}

class CustomConfigFakeHci : public FakeHci {
 public:
  CustomConfigFakeHci(async_dispatcher_t* dispatcher, std::vector<uint8_t> config1,
                      std::vector<uint8_t> config2)
      : FakeHci(dispatcher), configs_{std::move(config1), std::move(config2)} {}

  void UsbHciRequestQueue(usb_request_t* usb_request,
                          const usb_request_complete_callback_t* complete_cb) override {
    if (usb_request->header.ep_address == 0 &&
        usb_request->setup.bm_request_type == kStandardDeviceIn &&
        usb_request->setup.b_request ==
            fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor) &&
        usb_descriptor_type_from_w_value(usb_request->setup.w_value) ==
            fdescriptor::DescriptorType::kConfiguration) {
      const uint8_t index = usb_descriptor_index_from_w_value(usb_request->setup.w_value);
      if (index < configs_.size()) {
        usb::BorrowedRequest<void> request(usb_request, *complete_cb, sizeof(usb_request_t));
        const std::vector<uint8_t>& cfg = configs_[index];
        void* mapped = nullptr;
        if (zx_status_t status = request.Mmap(&mapped); status != ZX_OK) {
          request.Complete(status, 0);
          return;
        }
        const size_t copy_len = std::min<size_t>(request.request()->header.length, cfg.size());
        memcpy(mapped, cfg.data(), copy_len);
        request.Complete(ZX_OK, copy_len);
        return;
      }
    }
    FakeHci::UsbHciRequestQueue(usb_request, complete_cb);
  }

 private:
  std::array<std::vector<uint8_t>, 2> configs_;
};

TEST_F(StandaloneDeviceTest, UsbServiceGetDescriptorsSizeBounds) {
  static_assert(fuchsia_hardware_usb::kMaxDescriptorLen + 1 <= UINT16_MAX);
  auto make_config = [](uint8_t config_value, uint16_t total_len) {
    std::vector<uint8_t> buf(total_len, 0);
    const usb_configuration_descriptor_t header = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = htole16(total_len),
        .b_num_interfaces = 0,
        .b_configuration_value = config_value,
        .i_configuration = 0,
        .bm_attributes = 0x80,
        .b_max_power = 50,
    };
    memcpy(buf.data(), &header, sizeof(header));
    for (size_t i = sizeof(header); i < buf.size(); ++i) {
      buf[i] = static_cast<uint8_t>(((i * 31u) + config_value) & 0xffu);
    }
    return buf;
  };

  const std::vector<uint8_t> max_config =
      make_config(1, static_cast<uint16_t>(fuchsia_hardware_usb::kMaxDescriptorLen));
  const std::vector<uint8_t> oversize_config =
      make_config(2, static_cast<uint16_t>(fuchsia_hardware_usb::kMaxDescriptorLen + 1));

  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(
      dispatcher(),
      std::make_unique<CustomConfigFakeHci>(dispatcher(), max_config, oversize_config)));
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb> client = fixture.BindUsbClient();

  // Config 1 matches kMaxDescriptorLen exactly and is returned intact.
  fidl::WireResult<fuchsia_hardware_usb::Usb::GetDescriptors> max_res = client->GetDescriptors();
  ASSERT_TRUE(max_res.ok());
  ASSERT_TRUE(max_res->is_ok());
  ASSERT_EQ(max_res->value()->descriptors.size(), max_config.size());
  EXPECT_BYTES_EQ(max_res->value()->descriptors.data(), max_config.data(), max_config.size());

  // Switching to config 2 (kMaxDescriptorLen + 1 bytes) causes GetDescriptors to fail cleanly.
  fidl::WireResult<fuchsia_hardware_usb::Usb::SetConfiguration> set_cfg_res =
      client->SetConfiguration(2);
  ASSERT_TRUE(set_cfg_res.ok());
  ASSERT_TRUE(set_cfg_res->is_ok());

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetDescriptors> oversize_res =
      client->GetDescriptors();
  ASSERT_TRUE(oversize_res.ok());
  ASSERT_TRUE(oversize_res->is_error());
  EXPECT_EQ(oversize_res->error_value(), ZX_ERR_OUT_OF_RANGE);
}

TEST_F(StandaloneDeviceTest, UsbServiceGetDescriptorsBeforeInitReturnsBadState) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(
      fixture.Init(dispatcher(), /*custom_hci=*/nullptr, /*init_device=*/false));
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb> client = fixture.BindUsbClient();

  fidl::WireResult<fuchsia_hardware_usb::Usb::GetDescriptors> desc_res = client->GetDescriptors();
  ASSERT_TRUE(desc_res.ok());
  ASSERT_TRUE(desc_res->is_error());
  EXPECT_EQ(desc_res->error_value(), ZX_ERR_BAD_STATE);
}

TEST_F(DeviceTest, StopCallbackDispatcherCancelsAbandonedControlTransfer) {
  ScopedControlMock mock(hci(), timer());
  set_timeout_handler([this](sync_completion_t*, zx_duration_t) {
    EXPECT_TRUE(hci().WaitUntilPendingRequestQueued(kTestTimeout));
    return ZX_ERR_TIMED_OUT;
  });
  hci().set_cancel_all_hook([](uint32_t, uint8_t ep_address) {
    EXPECT_EQ(ep_address, 0u);
    return ZX_ERR_BAD_STATE;
  });

  auto res = get_usb_fidl()->ControlTransfer(kGetDeviceDescSetup, ZX_MSEC(50), {});
  ASSERT_TRUE(res.ok());
  ASSERT_TRUE(res->is_error());
  EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  EXPECT_EQ(GetEndpointPendingCount(0), 0u);

  // Clear the failing hook so `StopCallbackDispatcher()`'s `CancelEp0InHci()` drains the
  // abandoned control transfer even though `eps_[0].pending_reqs` is empty.
  hci().ClearHooks();
  const size_t cancel_before_stop = hci().cancel_all_count();
  StopCallbackDispatcher();
  EXPECT_EQ(hci().cancel_all_count(), cancel_before_stop + 1u);
  EXPECT_EQ(hci().last_cancel_all(),
            (std::optional<std::pair<uint32_t, uint8_t>>{{kDeviceId, 0u}}));
  EXPECT_TRUE(get_pending_requests().is_empty());
}

TEST_F(DeviceTest, StopCallbackDispatcherSkipsEp0CancelWhenNoTransferAbandoned) {
  // Normal control transfer completion and a timed-out control transfer that completes during
  // `CancelAll(0)` must leave `has_abandoned_control_` false so teardown skips `CancelAll(0)`.
  {
    auto ok_res = get_usb_fidl()->ControlTransfer(kGetDeviceDescSetup, ZX_MSEC(50), {});
    ASSERT_TRUE(ok_res.ok());
    ASSERT_TRUE(ok_res->is_ok());
  }
  {
    ScopedControlMock mock(hci(), timer());
    sync_completion_t* control_completion = nullptr;
    set_timeout_handler([&](sync_completion_t* completion, zx_duration_t) {
      control_completion = completion;
      return ZX_ERR_TIMED_OUT;
    });
    hci().set_cancel_all_hook([this, &control_completion](uint32_t, uint8_t ep_address) {
      EXPECT_EQ(ep_address, 0u);
      auto req = hci().WaitForPendingRequest(kTestTimeout);
      EXPECT_TRUE(req.has_value());
      if (req.has_value()) {
        req->Complete(ZX_ERR_IO_INVALID, 0);
        EXPECT_OK(sync_completion_wait(control_completion, kTestTimeout.get()));
      }
      return ZX_OK;
    });
    auto timed_out = get_usb_fidl()->ControlTransfer(kGetDeviceDescSetup, ZX_MSEC(50), {});
    ASSERT_TRUE(timed_out.ok());
    ASSERT_TRUE(timed_out->is_error());
    EXPECT_EQ(timed_out->error_value(), ZX_ERR_TIMED_OUT);
  }
  EXPECT_EQ(GetEndpointPendingCount(0), 0u);
  const size_t cancel_before_stop = hci().cancel_all_count();
  StopCallbackDispatcher();
  EXPECT_EQ(hci().cancel_all_count(), cancel_before_stop);
}

TEST_F(DeviceTest, ControlTimeoutAsyncDrainMatrix) {
  struct DrainCase {
    zx_status_t cancel_return;
    zx_status_t req_complete_status;
    zx_status_t expected_status;
    size_t expected_resets;
  };
  const DrainCase kDrainCases[] = {
      {
          .cancel_return = ZX_ERR_IO,
          .req_complete_status = ZX_ERR_IO,
          .expected_status = ZX_ERR_IO,
          .expected_resets = 0u,
      },
      {
          .cancel_return = ZX_ERR_IO,
          .req_complete_status = ZX_ERR_CANCELED,
          .expected_status = ZX_ERR_IO,
          .expected_resets = 0u,
      },
      {
          .cancel_return = ZX_OK,
          .req_complete_status = ZX_ERR_CANCELED,
          .expected_status = ZX_ERR_TIMED_OUT,
          .expected_resets = 0u,
      },
      {
          .cancel_return = ZX_OK,
          .req_complete_status = ZX_ERR_IO,
          .expected_status = ZX_ERR_TIMED_OUT,
          .expected_resets = 0u,
      },
      {
          .cancel_return = ZX_ERR_IO,
          .req_complete_status = ZX_ERR_IO_REFUSED,
          .expected_status = ZX_ERR_IO_REFUSED,
          .expected_resets = 1u,
      },
      {
          .cancel_return = ZX_OK,
          .req_complete_status = ZX_ERR_IO_REFUSED,
          .expected_status = ZX_ERR_IO_REFUSED,
          .expected_resets = 1u,
      },
      {
          .cancel_return = ZX_OK,
          .req_complete_status = ZX_OK,
          .expected_status = ZX_OK,
          .expected_resets = 0u,
      },
      {
          .cancel_return = ZX_OK,
          .req_complete_status = ZX_ERR_IO_INVALID,
          .expected_status = ZX_ERR_TIMED_OUT,
          .expected_resets = 0u,
      },
      {
          .cancel_return = ZX_ERR_IO,
          .req_complete_status = ZX_OK,
          .expected_status = ZX_OK,
          .expected_resets = 0u,
      },
      {
          .cancel_return = ZX_ERR_IO,
          .req_complete_status = ZX_ERR_IO_INVALID,
          .expected_status = ZX_ERR_IO_INVALID,
          .expected_resets = 1u,
      },
      {
          .cancel_return = ZX_ERR_IO,
          .req_complete_status = ZX_ERR_IO_NOT_PRESENT,
          .expected_status = ZX_ERR_IO_NOT_PRESENT,
          .expected_resets = 0u,
      },
      {
          .cancel_return = ZX_OK,
          .req_complete_status = ZX_ERR_IO_NOT_PRESENT,
          .expected_status = ZX_ERR_IO_NOT_PRESENT,
          .expected_resets = 0u,
      },
  };
  for (const DrainCase& c : kDrainCases) {
    ScopedControlMock mock(hci(), timer());
    const size_t reset_before = hci().reset_endpoint_count();
    sync_completion_t entered_second_wait;
    std::atomic<size_t> wait_calls = 0;
    std::atomic<size_t> cancel_calls = 0;
    std::atomic<bool> completed_by_drain = false;
    std::atomic<bool> abort_drain = false;
    std::thread drain_thread;
    auto join_drain = fit::defer([&] {
      abort_drain.store(true);
      sync_completion_signal(&entered_second_wait);
      if (drain_thread.joinable()) {
        drain_thread.join();
      }
    });

    set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
      const size_t idx = wait_calls.fetch_add(1);
      if (idx == 0) {
        return ZX_ERR_TIMED_OUT;
      }
      if (idx == 1) {
        EXPECT_EQ(duration, ZX_MSEC(10));
        sync_completion_signal(&entered_second_wait);
        return sync_completion_wait(completion, kTestTimeout.get());
      }
      return sync_completion_wait(completion, duration);
    });
    hci().set_cancel_all_hook([&](uint32_t device_id, uint8_t ep_address) {
      EXPECT_EQ(device_id, kDeviceId);
      EXPECT_EQ(ep_address, 0u);
      if (cancel_calls.fetch_add(1) == 0) {
        auto req = hci().WaitForPendingRequest(kTestTimeout);
        EXPECT_TRUE(req.has_value());
        drain_thread =
            std::thread([req = std::move(req), &entered_second_wait, &abort_drain,
                         &completed_by_drain, req_status = c.req_complete_status]() mutable {
              EXPECT_OK(sync_completion_wait(&entered_second_wait, kTestTimeout.get()));
              if (!req.has_value()) {
                return;
              }
              if (abort_drain.load()) {
                req->Complete(ZX_ERR_CANCELED, 0);
                return;
              }
              completed_by_drain.store(true);
              const size_t actual = req_status == ZX_OK ? sizeof(usb_device_descriptor_t) : 0u;
              req->Complete(req_status, actual);
            });
      }
      return c.cancel_return;
    });

    auto res = get_usb_fidl()->ControlTransfer(kGetDeviceDescSetup, ZX_MSEC(50), {});
    ASSERT_TRUE(res.ok());
    if (c.expected_status == ZX_OK) {
      ASSERT_TRUE(res->is_ok());
      EXPECT_EQ(res->value()->read_data.size(), sizeof(usb_device_descriptor_t));
    } else {
      ASSERT_TRUE(res->is_error());
      EXPECT_EQ(res->error_value(), c.expected_status);
    }
    EXPECT_EQ(cancel_calls.load(), 1u);
    EXPECT_EQ(wait_calls.load(), 2u);
    EXPECT_TRUE(completed_by_drain.load());
    EXPECT_EQ(hci().reset_endpoint_count(), reset_before + c.expected_resets);
  }
}

TEST_F(DeviceTest, ControlTimeoutRetryThenDisconnectAbandons) {
  ScopedControlMock mock(hci(), timer());
  std::atomic<size_t> cancel_calls = 0;
  fbl::Mutex wait_lock;
  std::vector<zx_duration_t> wait_durations;
  set_timeout_handler([&](sync_completion_t*, zx_duration_t duration) {
    fbl::AutoLock lock(&wait_lock);
    wait_durations.push_back(duration);
    return ZX_ERR_TIMED_OUT;
  });
  hci().set_cancel_all_hook([&](uint32_t, uint8_t) {
    return cancel_calls.fetch_add(1) == 0 ? ZX_ERR_IO : ZX_ERR_IO_NOT_PRESENT;
  });
  auto res = get_usb_fidl()->ControlTransfer(kGetDeviceDescSetup, ZX_MSEC(50), {});
  ASSERT_TRUE(res.ok());
  ASSERT_TRUE(res->is_error());
  EXPECT_EQ(res->error_value(), ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(cancel_calls.load(), 2u);
  {
    fbl::AutoLock lock(&wait_lock);
    EXPECT_EQ(wait_durations, (std::vector<zx_duration_t>{ZX_MSEC(50), ZX_MSEC(10)}));
  }
  ASSERT_NO_FATAL_FAILURE(CompleteHeldRequest(hci(), ZX_ERR_IO_NOT_PRESENT));
}

TEST_F(DeviceTest, ControlTimeoutTransientIoThenOkCancel) {
  // Transient `ZX_ERR_IO` on attempt 0 followed by `ZX_OK` on attempt 1 waits once for 10ms
  // without re-issuing `CancelAll(0)`, reporting `ZX_ERR_TIMED_OUT` with 0 resets whether
  // completed with `ZX_ERR_IO_INVALID` or abandoned.
  for (bool complete_on_second_attempt : {false, true}) {
    ScopedControlMock mock(hci(), timer());
    const size_t reset_before = hci().reset_endpoint_count();
    std::atomic<size_t> cancel_calls = 0;
    fbl::Mutex wait_lock;
    std::vector<zx_duration_t> wait_durations;
    sync_completion_t* control_completion = nullptr;
    set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
      control_completion = completion;
      {
        fbl::AutoLock lock(&wait_lock);
        wait_durations.push_back(duration);
      }
      if (sync_completion_signaled(completion)) {
        return sync_completion_wait(completion, duration);
      }
      return ZX_ERR_TIMED_OUT;
    });
    hci().set_cancel_all_hook([&](uint32_t, uint8_t) {
      if (cancel_calls.fetch_add(1) == 0) {
        return ZX_ERR_IO;
      }
      if (complete_on_second_attempt) {
        auto req = hci().WaitForPendingRequest(kTestTimeout);
        EXPECT_TRUE(req.has_value());
        if (req.has_value()) {
          req->Complete(ZX_ERR_IO_INVALID, 0);
          EXPECT_OK(sync_completion_wait(control_completion, kTestTimeout.get()));
        }
      }
      return ZX_OK;
    });
    auto res = get_usb_fidl()->ControlTransfer(kGetDeviceDescSetup, ZX_MSEC(50), {});
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_TIMED_OUT);
    EXPECT_EQ(cancel_calls.load(), 2u);
    EXPECT_EQ(hci().reset_endpoint_count(), reset_before);
    {
      fbl::AutoLock lock(&wait_lock);
      EXPECT_EQ(wait_durations,
                (std::vector<zx_duration_t>{ZX_MSEC(50), ZX_MSEC(10), ZX_MSEC(10)}));
    }
    if (!complete_on_second_attempt) {
      ASSERT_NO_FATAL_FAILURE(CompleteHeldRequest(hci(), ZX_ERR_CANCELED));
    }
  }
}

TEST_F(DeviceTest, ControlTimeoutBackoffCapAndNonRetryableCancel) {
  const std::vector<zx_duration_t> kExpectedIoBackoff = {
      ZX_MSEC(50),  ZX_MSEC(10),  ZX_MSEC(20),  ZX_MSEC(40),  ZX_MSEC(80),  ZX_MSEC(160),
      ZX_MSEC(250), ZX_MSEC(250), ZX_MSEC(250), ZX_MSEC(250), ZX_MSEC(250),
  };
  struct CapCase {
    zx_status_t cancel_status;
    zx_status_t expected_status;
    size_t expected_cancels;
    std::vector<zx_duration_t> expected_waits;
    fdescriptor::wire::UsbSetup case_setup;
  };
  const fdescriptor::wire::UsbSetup zero_len_out_setup{
      .bm_request_type = kStandardDeviceOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
      .w_value = 0,
      .w_index = 0,
      .w_length = 0,
  };
  const CapCase kCapCases[] = {
      {
          .cancel_status = ZX_ERR_IO,
          .expected_status = ZX_ERR_IO,
          .expected_cancels = 10u,
          .expected_waits = kExpectedIoBackoff,
          .case_setup = kGetDeviceDescSetup,
      },
      {
          // `ZX_OK` gives an async completion one 10ms window then abandons without re-cancelling.
          .cancel_status = ZX_OK,
          .expected_status = ZX_ERR_TIMED_OUT,
          .expected_cancels = 1u,
          .expected_waits = {ZX_MSEC(50), ZX_MSEC(10)},
          .case_setup = kGetDeviceDescSetup,
      },
      {
          .cancel_status = ZX_ERR_BAD_STATE,
          .expected_status = ZX_ERR_BAD_STATE,
          .expected_cancels = 1u,
          .expected_waits = {ZX_MSEC(50)},
          .case_setup = zero_len_out_setup,
      },
  };
  for (const CapCase& c : kCapCases) {
    ScopedControlMock mock(hci(), timer());
    const size_t reset_before = hci().reset_endpoint_count();
    std::atomic<size_t> cancel_calls = 0;
    fbl::Mutex wait_lock;
    std::vector<zx_duration_t> wait_durations;
    set_timeout_handler([&](sync_completion_t*, zx_duration_t duration) {
      fbl::AutoLock lock(&wait_lock);
      wait_durations.push_back(duration);
      return ZX_ERR_TIMED_OUT;
    });
    hci().set_cancel_all_hook([&](uint32_t, uint8_t) {
      cancel_calls.fetch_add(1);
      return c.cancel_status;
    });
    auto res = get_usb_fidl()->ControlTransfer(c.case_setup, ZX_MSEC(50), {});
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), c.expected_status);
    EXPECT_EQ(cancel_calls.load(), c.expected_cancels);
    EXPECT_EQ(hci().reset_endpoint_count(), reset_before);
    {
      fbl::AutoLock lock(&wait_lock);
      EXPECT_EQ(wait_durations, c.expected_waits);
    }
    ASSERT_NO_FATAL_FAILURE(CompleteHeldRequest(hci(), ZX_ERR_IO));
  }
}

TEST_F(DeviceTest, ControlTimeoutAlreadySignaledCompletion) {
  // Completion signaled right before `CancelAll` skips `CancelAll` and preserves hardware status.
  struct SignaledCase {
    zx_status_t complete_status;
    size_t actual_bytes;
    size_t expected_resets;
  };
  const SignaledCase kSignaledCases[] = {
      {
          .complete_status = ZX_OK,
          .actual_bytes = sizeof(usb_device_descriptor_t),
          .expected_resets = 0u,
      },
      {
          .complete_status = ZX_ERR_IO_REFUSED,
          .actual_bytes = 0u,
          .expected_resets = 1u,
      },
      {
          .complete_status = ZX_ERR_IO_INVALID,
          .actual_bytes = 0u,
          .expected_resets = 1u,
      },
      {
          .complete_status = ZX_ERR_CANCELED,
          .actual_bytes = 0u,
          .expected_resets = 0u,
      },
  };
  for (const SignaledCase& c : kSignaledCases) {
    ScopedControlMock mock(hci(), timer());
    const size_t cancel_before = hci().cancel_all_count();
    const size_t reset_before = hci().reset_endpoint_count();
    std::atomic<size_t> wait_calls = 0;
    set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
      if (wait_calls.fetch_add(1) == 0) {
        std::optional<usb::BorrowedRequest<void>> req = hci().WaitForPendingRequest(kTestTimeout);
        EXPECT_TRUE(req.has_value());
        if (req.has_value()) {
          std::move(*req).Complete(c.complete_status, c.actual_bytes);
          EXPECT_OK(sync_completion_wait(completion, kTestTimeout.get()));
        }
        return ZX_ERR_TIMED_OUT;
      }
      return sync_completion_wait(completion, duration);
    });
    auto res = get_usb_fidl()->ControlTransfer(kGetDeviceDescSetup, ZX_MSEC(50), {});
    ASSERT_TRUE(res.ok());
    if (c.complete_status == ZX_OK) {
      ASSERT_TRUE(res->is_ok());
      EXPECT_EQ(res->value()->read_data.size(), c.actual_bytes);
    } else {
      ASSERT_TRUE(res->is_error());
      EXPECT_EQ(res->error_value(), c.complete_status);
    }
    EXPECT_EQ(hci().cancel_all_count(), cancel_before);
    EXPECT_EQ(hci().reset_endpoint_count(), reset_before + c.expected_resets);
  }

  // Completion winning the CAS against `TryAbandon()` right as the post-`ZX_OK` drain wait times
  // out is not abandoned: `ZX_ERR_IO_INVALID` reports `ZX_ERR_TIMED_OUT` (0 resets) and `ZX_OK`
  // preserves the completed response.
  for (zx_status_t late_status : {ZX_ERR_IO_INVALID, ZX_OK}) {
    ScopedControlMock mock(hci(), timer());
    const size_t reset_before = hci().reset_endpoint_count();
    std::atomic<size_t> wait_calls = 0;
    std::atomic<size_t> cancel_calls = 0;
    set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
      const size_t idx = wait_calls.fetch_add(1);
      if (idx == 0) {
        return ZX_ERR_TIMED_OUT;
      }
      if (idx == 1) {
        std::optional<usb::BorrowedRequest<void>> req = hci().WaitForPendingRequest(kTestTimeout);
        EXPECT_TRUE(req.has_value());
        if (req.has_value()) {
          const size_t actual = late_status == ZX_OK ? sizeof(usb_device_descriptor_t) : 0u;
          std::move(*req).Complete(late_status, actual);
          EXPECT_OK(sync_completion_wait(completion, kTestTimeout.get()));
        }
        return ZX_ERR_TIMED_OUT;
      }
      return sync_completion_wait(completion, duration);
    });
    hci().set_cancel_all_hook([&](uint32_t, uint8_t) {
      cancel_calls.fetch_add(1);
      return ZX_OK;
    });
    auto res = get_usb_fidl()->ControlTransfer(kGetDeviceDescSetup, ZX_MSEC(50), {});
    ASSERT_TRUE(res.ok());
    if (late_status == ZX_OK) {
      ASSERT_TRUE(res->is_ok());
      EXPECT_EQ(res->value()->read_data.size(), sizeof(usb_device_descriptor_t));
    } else {
      ASSERT_TRUE(res->is_error());
      EXPECT_EQ(res->error_value(), ZX_ERR_TIMED_OUT);
    }
    EXPECT_EQ(cancel_calls.load(), 1u);
    EXPECT_EQ(hci().reset_endpoint_count(), reset_before);
  }
}

// Verifies that `run_cancel` (which must invoke `hci_.CancelAll(kDeviceId, 0)` under
// `ep0_cancel_lock_`) blocks a concurrent `usb.ResetEndpoint(0)` until `CancelAll(0)` returns.
void AssertEp0CancelSerializesWithResetEndpoint(ddk::UsbProtocolClient usb, FakeHci& hci,
                                                zx_status_t cancel_return,
                                                fit::function<void()> run_cancel) {
  struct GateState {
    sync_completion_t cancel_entered;
    sync_completion_t release_cancel;
    std::atomic<size_t> active_ep0_ops = 0;
    std::atomic<size_t> max_concurrent_ep0_ops = 0;
    std::atomic<size_t> cancel_calls = 0;
    std::atomic<size_t> reset_calls = 0;
  };
  auto state = std::make_shared<GateState>();

  auto record_entry = [](GateState& s) {
    const size_t now = s.active_ep0_ops.fetch_add(1) + 1;
    size_t prev = s.max_concurrent_ep0_ops.load();
    while (now > prev && !s.max_concurrent_ep0_ops.compare_exchange_weak(prev, now)) {
    }
  };
  hci.set_cancel_all_hook([&hci, state, cancel_return, record_entry](uint32_t, uint8_t ep_address) {
    EXPECT_EQ(ep_address, 0u);
    record_entry(*state);
    state->cancel_calls.fetch_add(1);
    sync_completion_signal(&state->cancel_entered);
    EXPECT_OK(sync_completion_wait(&state->release_cancel, kTestTimeout.get()));
    // Completes while `ep0_cancel_lock_` is held, exercising
    // `ep0_cancel_lock_ -> eps_[0].lock` and `ep0_cancel_lock_ -> callback_lock_`.
    hci.pending_requests().CompleteAll(ZX_ERR_CANCELED, 0);
    state->active_ep0_ops.fetch_sub(1);
    return cancel_return;
  });
  hci.set_reset_endpoint_hook([state, record_entry](uint32_t, uint8_t ep_address) {
    EXPECT_EQ(ep_address, 0u);
    record_entry(*state);
    state->reset_calls.fetch_add(1);
    state->active_ep0_ops.fetch_sub(1);
    return ZX_OK;
  });

  std::atomic<bool> reset_done = false;
  std::atomic<zx_status_t> reset_status = ZX_ERR_INTERNAL;
  sync_completion_t reset_handle_ready;
  zx::thread reset_handle;
  std::thread t_cancel;
  std::thread t_reset;
  auto join_all = fit::defer([&] {
    sync_completion_signal(&state->release_cancel);
    if (t_reset.joinable()) {
      t_reset.join();
    }
    if (t_cancel.joinable()) {
      t_cancel.join();
    }
  });

  t_cancel = std::thread([&] { run_cancel(); });
  ASSERT_OK(sync_completion_wait(&state->cancel_entered, kTestTimeout.get()));

  t_reset = std::thread([&] {
    EXPECT_OK(zx::thread::self()->duplicate(ZX_RIGHT_SAME_RIGHTS, &reset_handle));
    sync_completion_signal(&reset_handle_ready);
    reset_status.store(usb.ResetEndpoint(0));
    reset_done.store(true);
  });
  ASSERT_OK(sync_completion_wait(&reset_handle_ready, kTestTimeout.get()));
  ASSERT_NO_FATAL_FAILURE(WaitForThreadBlocked(reset_handle, reset_done));
  EXPECT_EQ(state->reset_calls.load(), 0u);

  sync_completion_signal(&state->release_cancel);
  t_reset.join();
  t_cancel.join();
  join_all.cancel();

  EXPECT_OK(reset_status.load());
  EXPECT_EQ(state->cancel_calls.load(), 1u);
  EXPECT_EQ(state->reset_calls.load(), 1u);
  EXPECT_EQ(state->max_concurrent_ep0_ops.load(), 1u);
}

TEST_F(DeviceTest, CancelEp0TimeoutAndUsbCancelAllZeroSerializeUnderEp0CancelLock) {
  auto usb = get_usb_protocol();
  for (const bool via_control_timeout : {true, false}) {
    ScopedControlMock mock(hci(), timer());
    std::atomic<size_t> wait_calls = 0;
    set_timeout_handler(
        [via_control_timeout, &wait_calls](sync_completion_t* completion, zx_duration_t duration) {
          if (via_control_timeout && wait_calls.fetch_add(1) == 0) {
            return ZX_ERR_TIMED_OUT;
          }
          return sync_completion_wait(completion, duration);
        });
    std::atomic<zx_status_t> cancel_status = ZX_ERR_INTERNAL;
    ASSERT_NO_FATAL_FAILURE(
        AssertEp0CancelSerializesWithResetEndpoint(usb, hci(), ZX_ERR_CANCELED, [&] {
          if (via_control_timeout) {
            uint8_t buf[sizeof(usb_device_descriptor_t)] = {};
            size_t actual = 0;
            cancel_status.store(usb.ControlIn(
                kStandardDeviceIn, fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
                usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice, 0), 0, ZX_MSEC(10),
                buf, sizeof(buf), &actual));
          } else {
            cancel_status.store(usb.CancelAll(0));
          }
        }));
    EXPECT_EQ(cancel_status.load(), ZX_ERR_CANCELED);
  }
}

TEST_F(DeviceTest, StopCallbackDispatcherSerializesEp0CancelUnderEp0CancelLock) {
  auto usb = get_usb_protocol();
  std::optional<usb::Request<>> ep0_req;
  ASSERT_OK(usb::Request<>::Alloc(&ep0_req, 0, 0, get_parent_request_size()));
  ASSERT_TRUE(ep0_req.has_value());
  if (!ep0_req.has_value()) {
    return;
  }
  std::atomic<bool> callback_called = false;
  usb_request_complete_callback_t complete_cb = {
      .callback = [](void* ctx, usb_request_t*) {
        static_cast<std::atomic<bool>*>(ctx)->store(true);
      },
      .ctx = &callback_called,
  };

  auto stop_dispatcher = fit::defer([&] { StopCallbackDispatcher(); });
  ScopedControlMock mock(hci(), timer());
  usb.RequestQueue(ep0_req->request(), &complete_cb);
  ASSERT_EQ(GetEndpointPendingCount(0), 1u);

  ASSERT_NO_FATAL_FAILURE(AssertEp0CancelSerializesWithResetEndpoint(
      usb, hci(), ZX_OK, [&] { StopCallbackDispatcher(); }));
  EXPECT_EQ(GetEndpointPendingCount(0), 0u);
  EXPECT_TRUE(get_pending_requests().is_empty());
  EXPECT_FALSE(callback_called.load());
}

TEST_F(DeviceTest, UsbRequestQueueRejectsInvalidEndpointAddress) {
  auto usb = get_usb_protocol();
  const std::thread::id caller_thread = std::this_thread::get_id();

  struct CallbackState {
    sync_completion_t done;
    fbl::Mutex lock;
    zx_status_t status __TA_GUARDED(lock) = ZX_OK;
    zx_off_t actual __TA_GUARDED(lock) = 0;
    uint64_t silent_completions_count __TA_GUARDED(lock) = 0;
    std::thread::id cb_thread __TA_GUARDED(lock);
  };

  auto make_complete_cb = [](CallbackState* state) -> usb_request_complete_callback_t {
    return {
        .callback = [](void* ctx, usb_request_t* completed) {
          auto* s = static_cast<CallbackState*>(ctx);
          {
            fbl::AutoLock guard(&s->lock);
            s->status = completed->response.status;
            s->actual = completed->response.actual;
            s->silent_completions_count = completed->response.silent_completions_count;
            s->cb_thread = std::this_thread::get_id();
          }
          sync_completion_signal(&s->done);
        },
        .ctx = state,
    };
  };

  constexpr uint8_t kBadEndpoints[] = {
      0x10, 0x11, 0x21, 0x41, 0x7f, 0x80, 0x90, 0x91, 0xa1, 0xc1, 0xff,
  };
  const size_t initial_hci_queues = hci().request_queue_count();
  for (uint8_t bad_ep : kBadEndpoints) {
    std::optional<usb::Request<>> req;
    ASSERT_OK(usb::Request<>::Alloc(&req, 0, bad_ep, get_parent_request_size()));
    ASSERT_TRUE(req.has_value());
    if (!req.has_value()) {
      return;
    }
    // Seed non-error response fields so omitting the status/actual/silent-count
    // overwrite fails the assertions below, and exercise cb_on_error_only = true
    // to ensure error rejections still invoke the callback.
    req->request()->cb_on_error_only = (bad_ep == 0x80);
    req->request()->response.status = ZX_OK;
    req->request()->response.actual = 42;
    req->request()->response.silent_completions_count = 9;

    CallbackState state;
    // If an assertion fails before the callback completes, complete any queued
    // HCI requests and stop callback_dispatcher_ before |req| and |state|
    // leave scope.
    auto stop_on_unwind = fit::defer([&] {
      hci().pending_requests().CompleteAll(ZX_ERR_CANCELED, 0);
      StopCallbackDispatcher();
    });
    usb_request_complete_callback_t complete_cb = make_complete_cb(&state);

    usb.RequestQueue(req->request(), &complete_cb);
    ASSERT_OK(sync_completion_wait(&state.done, kTestTimeout.get()));
    stop_on_unwind.cancel();

    {
      fbl::AutoLock guard(&state.lock);
      EXPECT_EQ(state.status, ZX_ERR_INVALID_ARGS);
      EXPECT_EQ(state.actual, 0u);
      EXPECT_EQ(state.silent_completions_count, 0u);
      // Non-direct rejections must still complete on callback_dispatcher_, not
      // synchronously inline on the caller's stack.
      EXPECT_NE(state.cb_thread, caller_thread);
    }
    EXPECT_EQ(hci().request_queue_count(), initial_hci_queues);
    EXPECT_TRUE(get_pending_requests().is_empty());
    EXPECT_EQ(GetEndpointPendingCount(0x00), 0u);
  }

  // Verify valid boundary endpoint addresses (EP0, EP1 OUT/IN, EP15 OUT/IN)
  // still enqueue and complete normally.
  constexpr uint8_t kGoodEndpoints[] = {0x00, 0x01, 0x81, 0x0f, 0x8f};
  for (uint8_t good_ep : kGoodEndpoints) {
    constexpr size_t kExpectedActual = 7;
    std::optional<usb::Request<>> req;
    const size_t alloc_size = good_ep == 0x00 ? kExpectedActual : 0;
    ASSERT_OK(usb::Request<>::Alloc(&req, alloc_size, good_ep, get_parent_request_size()));
    ASSERT_TRUE(req.has_value());
    if (!req.has_value()) {
      return;
    }
    if (good_ep == 0x00) {
      req->request()->setup.bm_request_type = kStandardDeviceIn;
      req->request()->setup.w_length = kExpectedActual;
    }

    CallbackState state;
    auto stop_on_unwind = fit::defer([&] {
      hci().pending_requests().CompleteAll(ZX_ERR_CANCELED, 0);
      StopCallbackDispatcher();
    });
    ScopedControlMock mock(hci(), timer());
    usb_request_complete_callback_t complete_cb = make_complete_cb(&state);

    usb.RequestQueue(req->request(), &complete_cb);
    ASSERT_EQ(GetEndpointPendingCount(good_ep), 1u);

    auto hci_req = hci().WaitForPendingRequest(kTestTimeout);
    ASSERT_TRUE(hci_req.has_value());
    if (!hci_req.has_value()) {
      return;
    }
    hci_req->Complete(ZX_OK, 7);

    ASSERT_OK(sync_completion_wait(&state.done, kTestTimeout.get()));
    stop_on_unwind.cancel();
    {
      fbl::AutoLock guard(&state.lock);
      EXPECT_OK(state.status);
      EXPECT_EQ(state.actual, 7u);
    }
    EXPECT_EQ(GetEndpointPendingCount(good_ep), 0u);
  }
}

TEST_F(DeviceTest, ControlRequestQueueRejectsInvalidBufferGeometry) {
  auto usb = get_usb_protocol();
  const size_t initial_hci_queues = hci().request_queue_count();

  enum class InvalidCase : uint8_t {
    kHeaderTooSmall,
    kNullVirt,
    kOffsetPastSize,
    kRemainingTooSmall,
  };
  constexpr InvalidCase kCases[] = {
      InvalidCase::kHeaderTooSmall,
      InvalidCase::kNullVirt,
      InvalidCase::kOffsetPastSize,
      InvalidCase::kRemainingTooSmall,
  };

  for (bool is_in : {false, true}) {
    for (bool direct : {false, true}) {
      for (InvalidCase bad_case : kCases) {
        std::optional<usb::Request<>> req;
        ASSERT_OK(usb::Request<>::Alloc(&req, 8, 0, get_parent_request_size()));
        ASSERT_TRUE(req.has_value());

        usb_request_t* raw = req->request();
        const zx_vaddr_t orig_virt = raw->virt;
        const zx_off_t orig_offset = raw->offset;
        const uint64_t orig_size = raw->size;
        auto restore = fit::defer([&] {
          raw->virt = orig_virt;
          raw->offset = orig_offset;
          raw->size = orig_size;
        });

        raw->direct = direct;
        raw->header.ep_address = 0;
        raw->header.length = 8;
        raw->setup.bm_request_type = is_in ? kStandardDeviceIn : kStandardDeviceOut;
        raw->setup.w_length = 8;
        switch (bad_case) {
          case InvalidCase::kHeaderTooSmall:
            raw->header.length = 4;
            break;
          case InvalidCase::kNullVirt:
            raw->virt = 0;
            break;
          case InvalidCase::kOffsetPastSize:
            raw->offset = raw->size + 1;
            break;
          case InvalidCase::kRemainingTooSmall:
            raw->offset = raw->size - 4;
            break;
        }

        sync_completion_t done;
        std::atomic<zx_status_t> status = ZX_OK;
        std::atomic<size_t> actual = 99;
        struct Ctx {
          sync_completion_t* done;
          std::atomic<zx_status_t>* status;
          std::atomic<size_t>* actual;
        } ctx{&done, &status, &actual};
        usb_request_complete_callback_t cb = {
            .callback = [](void* raw_ctx, usb_request_t* completed) {
              auto* c = static_cast<Ctx*>(raw_ctx);
              c->status->store(completed->response.status);
              c->actual->store(completed->response.actual);
              sync_completion_signal(c->done);
            },
            .ctx = &ctx,
        };

        usb.RequestQueue(raw, &cb);
        ASSERT_OK(sync_completion_wait(&done, kTestTimeout.get()));
        EXPECT_EQ(status.load(), ZX_ERR_BUFFER_TOO_SMALL);
        EXPECT_EQ(actual.load(), 0u);
      }
    }
  }
  EXPECT_EQ(hci().request_queue_count(), initial_hci_queues);
}

TEST_F(DeviceTest, CancelAllEp0DrainsHciAndCallbackDispatchersBeforeReturning) {
  auto usb = get_usb_protocol();
  ScopedControlMock mock(hci(), timer());

  constexpr size_t kNumReqs = 32;
  for (bool direct : {false, true}) {
    using Request = usb::CallbackRequest<sizeof(max_align_t)>;
    std::atomic<size_t> completed = 0;
    std::atomic<size_t> canceled = 0;
    const size_t base_count = hci().pending_enqueued_count();

    for (size_t i = 0; i < kNumReqs; ++i) {
      std::optional<Request> req;
      ASSERT_OK(Request::Alloc(&req, 0, 0, get_parent_request_size(), [&](Request owned) {
        if (owned.request()->response.status == ZX_ERR_CANCELED) {
          canceled.fetch_add(1);
        }
        completed.fetch_add(1);
      }));
      req->request()->direct = direct;
      req->request()->setup.bm_request_type = kStandardDeviceOut;
      req->request()->setup.w_length = 0;
      req->Queue(usb);
    }

    ASSERT_TRUE(hci().WaitUntilPendingEnqueuedCount(base_count + kNumReqs, kTestTimeout));
    ASSERT_OK(usb.CancelAll(0));
    EXPECT_EQ(completed.load(), kNumReqs);
    EXPECT_EQ(canceled.load(), kNumReqs);
    EXPECT_EQ(GetEndpointPendingCount(0), 0u);
  }
}

TEST_F(DeviceTest, StopCallbackDispatcherCancelsActiveDirectEp0Request) {
  auto usb = get_usb_protocol();
  ScopedControlMock mock(hci(), timer());

  std::optional<usb::Request<>> req;
  ASSERT_OK(usb::Request<>::Alloc(&req, 0, 0, get_parent_request_size()));
  req->request()->direct = true;
  req->request()->setup.bm_request_type = kStandardDeviceOut;
  req->request()->setup.w_length = 0;

  usb_request_complete_callback_t cb = {
      .callback = [](void*, usb_request_t*) {},
      .ctx = nullptr,
  };
  usb.RequestQueue(req->request(), &cb);

  ASSERT_TRUE(hci().WaitUntilPendingRequestQueued(kTestTimeout));
  // Direct EP0 requests bypass eps_[0].pending_reqs, so teardown must still cancel EP0 via
  // active_direct_ep0_reqs_.
  EXPECT_EQ(GetEndpointPendingCount(0), 0u);

  const size_t cancel_before_stop = hci().cancel_all_count();
  StopCallbackDispatcher();
  EXPECT_EQ(hci().cancel_all_count(), cancel_before_stop + 1u);
  EXPECT_EQ(hci().last_cancel_all(),
            (std::optional<std::pair<uint32_t, uint8_t>>{{kDeviceId, 0u}}));
  EXPECT_TRUE(get_pending_requests().is_empty());
}

}  // namespace
}  // namespace usb_bus
