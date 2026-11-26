// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-bus/usb-device.h"

#include <fidl/fuchsia.hardware.usb.device/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.hci/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/zx/clock.h>
#include <lib/zx/thread.h>
#include <lib/zx/time.h>

#include <string_view>
#include <thread>

#include <fbl/ref_counted.h>
#include <usb/descriptors.h>
#include <usb/request-cpp.h>
#include <zxtest/zxtest.h>

#include "src/devices/testing/mock-ddk/mock-device.h"
#include "src/devices/usb/drivers/usb-bus/tests/common.h"
#include "src/devices/usb/drivers/usb-bus/usb-bus.h"
#include "src/lib/utf_conversion/utf_conversion.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_bus {

class DeviceTest : public zxtest::Test {
 public:
  auto& get_fidl() { return fidl_; }
  auto& get_usb_fidl() { return usb_fidl_; }

  auto& get_device() { return *device_; }

  void SetUp() override {
    auto runtime = fdf_testing::DriverRuntime::GetInstance();
    dispatcher_ =
        std::make_unique<fdf::UnownedSynchronizedDispatcher>(runtime->StartBackgroundDispatcher());
    hci_ = std::make_unique<FakeHci>((*dispatcher_)->async_dispatcher());

    timer_ = fbl::MakeRefCounted<FakeTimer>();

    auto hci_endpoints = fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci>::Create();
    auto usb_endpoints = fidl::Endpoints<fuchsia_hardware_usb::Usb>::Create();
    auto result = fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(), [&]() {
      auto device = fbl::MakeRefCounted<UsbDevice>(
          root_.get(), ddk::UsbHciProtocolClient(hci_->proto()), std::move(hci_endpoints.client),
          kDeviceId, kHubId, kDeviceSpeed, timer_, (*dispatcher_)->async_dispatcher());
      ASSERT_OK(device->Init((*dispatcher_)->async_dispatcher()));
      device->BindUsbServer((*dispatcher_)->async_dispatcher(), std::move(usb_endpoints.server));
      device_ = device.get();
    });
    EXPECT_TRUE(result.is_ok());
    auto endpoints = fidl::Endpoints<fuchsia_hardware_usb_device::Device>::Create();
    fidl::BindServer((*dispatcher_)->async_dispatcher(), std::move(endpoints.server), device_);
    fidl_.Bind(std::move(endpoints.client));
    usb_fidl_.Bind(std::move(usb_endpoints.client));
  }

  void TearDown() override {
    hci_->ClearHooks();
    timer_->set_timeout_handler(nullptr);
    timer_->set_callback_wait_handler(nullptr);
    auto result = fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(),
                                           [&] { device_->DdkAsyncRemove(); });
    EXPECT_OK(result);
    if (result.is_ok()) {
      EXPECT_OK(mock_ddk::ReleaseFlaggedDevices(root_.get(), (*dispatcher_)->async_dispatcher()));
    }
    hci_.reset();
    dispatcher_.reset();
  }

  void CancelAll() { ASSERT_OK(device_->UsbCancelAll(1)); }

  size_t get_parent_request_size() { return device_->UsbGetRequestSize(); }

  ddk::UsbProtocolClient get_usb_protocol() {
    usb_protocol_t usb;
    device_->DdkGetProtocol(ZX_PROTOCOL_USB, &usb);
    return ddk::UsbProtocolClient(&usb);
  }

  ddk::UsbBusProtocolClient get_usb_bus_protocol() {
    usb_bus_protocol_t usb;
    device_->DdkGetProtocol(ZX_PROTOCOL_USB_BUS, &usb);
    return ddk::UsbBusProtocolClient(&usb);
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

 protected:
  std::shared_ptr<MockDevice> root_{MockDevice::FakeRootParent()};
  fdf_testing::DriverRuntime* runtime() { return fdf_testing::DriverRuntime::GetInstance(); }
  std::unique_ptr<fdf::UnownedSynchronizedDispatcher> dispatcher_;

 private:
  fbl::RefPtr<FakeTimer> timer_;
  fidl::WireSyncClient<fuchsia_hardware_usb_device::Device> fidl_;
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb> usb_fidl_;
  std::unique_ptr<FakeHci> hci_;
  // UsbDevice context pointer owned by us through MockDdk
  UsbDevice* device_;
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
    auto requests = get_pending_requests();
    auto request = requests.pop();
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
    auto requests = get_pending_requests();
    auto request = requests.pop();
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

TEST_F(DeviceTest, GetSpeed) {
  auto usb = get_usb_protocol();
  ASSERT_EQ(usb.GetSpeed(), kDeviceSpeed);
}

TEST_F(DeviceTest, SetInterface) {
  auto usb = get_usb_protocol();
  set_custom_control_handling(true);
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    EXPECT_EQ(duration, ZX_TIME_INFINITE);
    auto requests = get_pending_requests();
    auto request = requests.pop();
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
    auto requests = get_pending_requests();
    auto request = requests.pop();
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

TEST_F(DeviceTest, UsbServiceSetInterface) {
  fidl::WireSyncClient<fuchsia_hardware_usb::Usb>& usb_fidl = get_usb_fidl();

  set_custom_control_handling(true);
  set_timeout_handler([&](sync_completion_t* completion, zx_duration_t duration) {
    usb::BorrowedRequestQueue<void> requests = get_pending_requests();
    std::optional<usb::BorrowedRequest<void>> request = requests.pop();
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
    usb::BorrowedRequestQueue<void> requests = get_pending_requests();
    std::optional<usb::BorrowedRequest<void>> request = requests.pop();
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
    usb::BorrowedRequestQueue<void> requests = get_pending_requests();
    std::optional<usb::BorrowedRequest<void>> request = requests.pop();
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

  std::shared_ptr<MockDevice> custom_root = MockDevice::FakeRootParent();
  fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci> hci_endpoints =
      fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci>::Create();
  fidl::BindServer(hci_loop.dispatcher(), std::move(hci_endpoints.server), hci.get());

  fidl::Endpoints<fuchsia_hardware_usb::Usb> usb_endpoints =
      fidl::Endpoints<fuchsia_hardware_usb::Usb>::Create();
  UsbDevice* custom_dev = nullptr;
  zx::result init_res = fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(), [&] {
    auto dev = fbl::MakeRefCounted<UsbDevice>(
        custom_root.get(), ddk::UsbHciProtocolClient(hci->proto()), std::move(hci_endpoints.client),
        kDeviceId, kHubId, kDeviceSpeed, timer, (*dispatcher_)->async_dispatcher());
    ASSERT_OK(dev->Init((*dispatcher_)->async_dispatcher()));
    dev->BindUsbServer((*dispatcher_)->async_dispatcher(), std::move(usb_endpoints.server));
    custom_dev = dev.get();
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

  zx::result tear_res = fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(),
                                                 [&] { custom_dev->DdkAsyncRemove(); });
  ASSERT_OK(tear_res);
  ASSERT_OK(mock_ddk::ReleaseFlaggedDevices(custom_root.get(), (*dispatcher_)->async_dispatcher()));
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
 public:
  EvilDeviceTest() : hci_(nullptr) {}

  void SetUp() override {
    auto runtime = fdf_testing::DriverRuntime::GetInstance();
    dispatcher_ =
        std::make_unique<fdf::UnownedSynchronizedDispatcher>(runtime->StartBackgroundDispatcher());
  }

  void TearDown() override { dispatcher_.reset(); }

 protected:
  std::shared_ptr<MockDevice> root_{MockDevice::FakeRootParent()};
  fdf_testing::DriverRuntime* runtime() { return fdf_testing::DriverRuntime::GetInstance(); }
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
  auto device = fbl::MakeRefCounted<UsbDevice>(
      root_.get(), ddk::UsbHciProtocolClient(hci_->proto()), std::move(endpoints.client), kDeviceId,
      kHubId, kDeviceSpeed, timer, loop.dispatcher());
  auto result = device->Init(loop.dispatcher());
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
  std::shared_ptr<MockDevice> root = MockDevice::FakeRootParent();
  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_hci::UsbHci>();
  ASSERT_OK(endpoints);
  auto device = fbl::MakeRefCounted<UsbDevice>(root.get(), ddk::UsbHciProtocolClient(hci_->proto()),
                                               std::move(endpoints->client), kDeviceId, kHubId,
                                               kDeviceSpeed, timer, loop.dispatcher());
  auto result = device->Init(loop.dispatcher());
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

  std::shared_ptr<MockDevice> root = MockDevice::FakeRootParent();
  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_hci::UsbHci>();
  ASSERT_OK(endpoints);
  UsbDevice* raw_device = nullptr;
  auto init_result = fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(), [&]() {
    auto device = fbl::MakeRefCounted<UsbDevice>(
        root.get(), ddk::UsbHciProtocolClient(flaky_hci->proto()), std::move(endpoints->client),
        kDeviceId, kHubId, kDeviceSpeed, timer, (*dispatcher_)->async_dispatcher());
    ASSERT_OK(device->Init((*dispatcher_)->async_dispatcher()));
    raw_device = device.get();
  });
  ASSERT_TRUE(init_result.is_ok());
  ASSERT_NOT_NULL(raw_device);

  EXPECT_EQ(flaky_hci->device_desc_attempts(), 3u);
  EXPECT_EQ(flaky_hci->config_header_attempts(), 3u);
  EXPECT_EQ(flaky_hci->config_full_attempts(), 3u);
  EXPECT_EQ(flaky_hci->set_config_attempts(), 1u);

  auto remove_result = fdf::RunOnDispatcherSync((*dispatcher_)->async_dispatcher(),
                                                [&] { raw_device->DdkAsyncRemove(); });
  ASSERT_OK(remove_result);
  ASSERT_OK(mock_ddk::ReleaseFlaggedDevices(root.get(), (*dispatcher_)->async_dispatcher()));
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
  std::shared_ptr<MockDevice> root = MockDevice::FakeRootParent();
  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_hci::UsbHci>();
  ASSERT_OK(endpoints);
  auto device = fbl::MakeRefCounted<UsbDevice>(
      root.get(), ddk::UsbHciProtocolClient(flaky_hci->proto()), std::move(endpoints->client),
      kDeviceId, kHubId, kDeviceSpeed, timer, loop.dispatcher());
  ASSERT_EQ(device->Init(loop.dispatcher()), ZX_ERR_IO_REFUSED);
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
  std::shared_ptr<MockDevice> root = MockDevice::FakeRootParent();
  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_hci::UsbHci>();
  ASSERT_OK(endpoints);
  auto device = fbl::MakeRefCounted<UsbDevice>(
      root.get(), ddk::UsbHciProtocolClient(flaky_hci->proto()), std::move(endpoints->client),
      kDeviceId, kHubId, kDeviceSpeed, timer, loop.dispatcher());
  ASSERT_EQ(device->Init(loop.dispatcher()), ZX_ERR_IO_REFUSED);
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
    std::shared_ptr<MockDevice> root = MockDevice::FakeRootParent();
    auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_hci::UsbHci>();
    ASSERT_OK(endpoints);
    auto device = fbl::MakeRefCounted<UsbDevice>(
        root.get(), ddk::UsbHciProtocolClient(error_hci->proto()), std::move(endpoints->client),
        kDeviceId, kHubId, kDeviceSpeed, timer, loop.dispatcher());
    ASSERT_EQ(device->Init(loop.dispatcher()), ZX_ERR_IO_INVALID);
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
      .callback =
          [](void* ctx, usb_request_t* r) {
            static_cast<std::atomic<zx_status_t>*>(ctx)->store(r->response.status);
            usb_request_release(r);
          },
      .ctx = &completed_status,
  };
  std::optional<usb::Request<void>> req;
  ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 1, hci.UsbHciGetRequestSize()));
  ASSERT_TRUE(req.has_value());
  if (!req.has_value()) {
    return;
  }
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
      .callback =
          [](void* ctx, usb_request_t* r) {
            static_cast<std::atomic<zx_status_t>*>(ctx)->store(r->response.status);
            usb_request_release(r);
          },
      .ctx = &completed_status,
  };
  std::optional<usb::Request<void>> req;
  ASSERT_OK(usb::Request<void>::Alloc(&req, 0, 1, hci.UsbHciGetRequestSize()));
  ASSERT_TRUE(req.has_value());
  if (!req.has_value()) {
    return;
  }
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

// Polls until `thread` enters `ZX_THREAD_STATE_BLOCKED_FUTEX` (waiting on `ep0_reset_lock_`, which
// has no internal hook seam; mutual exclusion itself is asserted via `reset0_calls` and
// `max_concurrent_ep0_ops`), or fails immediately if `unexpected_progress` fires.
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
  fbl::RefPtr<FakeTimer> timer;
  std::shared_ptr<MockDevice> root;
  UsbDevice* dev = nullptr;
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb_device::Device>> dev_binding;
  fidl::ClientEnd<fuchsia_hardware_usb_device::Device> dev_client_end;
  bool released = false;

  void Init(async_dispatcher_t* disp) {
    dispatcher = disp;
    hci = std::make_unique<FakeHci>(dispatcher);
    timer = fbl::MakeRefCounted<FakeTimer>();
    root = MockDevice::FakeRootParent();

    auto hci_endpoints = fidl::Endpoints<fuchsia_hardware_usb_hci::UsbHci>::Create();
    auto dev_endpoints = fidl::Endpoints<fuchsia_hardware_usb_device::Device>::Create();
    dev_client_end = std::move(dev_endpoints.client);

    zx::result init_res = fdf::RunOnDispatcherSync(dispatcher, [&] {
      auto device = fbl::MakeRefCounted<UsbDevice>(
          root.get(), ddk::UsbHciProtocolClient(hci->proto()), std::move(hci_endpoints.client),
          kDeviceId, kHubId, kDeviceSpeed, timer, dispatcher);
      ASSERT_OK(device->Init(dispatcher));
      dev = device.get();
      dev_binding.emplace(dispatcher, std::move(dev_endpoints.server), dev,
                          fidl::kIgnoreBindingClosure);
    });
    ASSERT_TRUE(init_res.is_ok());
    ASSERT_NE(dev, nullptr);
  }

  void Release() {
    if (released || !dev) {
      return;
    }
    released = true;
    hci->ClearHooks();
    timer->set_timeout_handler(nullptr);
    timer->set_callback_wait_handler(nullptr);
    zx::result res = fdf::RunOnDispatcherSync(dispatcher, [&] {
      dev_binding.reset();
      dev->DdkAsyncRemove();
    });
    EXPECT_OK(res);
    if (res.is_ok()) {
      EXPECT_OK(mock_ddk::ReleaseFlaggedDevices(root.get(), dispatcher));
    }
    dev = nullptr;
  }

  ~StandaloneUsbDevice() { Release(); }
};

class StandaloneDeviceTest : public zxtest::Test {
 public:
  void SetUp() override {
    auto* runtime = fdf_testing::DriverRuntime::GetInstance();
    dispatcher_ =
        std::make_unique<fdf::UnownedSynchronizedDispatcher>(runtime->StartBackgroundDispatcher());
  }

  void TearDown() override { dispatcher_.reset(); }

  async_dispatcher_t* dispatcher() const { return (*dispatcher_)->async_dispatcher(); }

 private:
  // Keeps the process-wide `DriverRuntime` initialized for `StartBackgroundDispatcher()`.
  std::shared_ptr<MockDevice> root_{MockDevice::FakeRootParent()};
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
    std::optional<usb::BorrowedRequest<void>> req = fixture.hci->pop_pending_request();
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
    std::optional<usb::BorrowedRequest<void>> req = fixture.hci->pop_pending_request();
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
    std::optional<usb::BorrowedRequest<void>> req = fixture.hci->pop_pending_request();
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
    std::optional<usb::BorrowedRequest<void>> req = fixture.hci->pop_pending_request();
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
      std::optional<usb::BorrowedRequest<void>> req = fixture.hci->pop_pending_request();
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
    std::optional<usb::BorrowedRequest<void>> req = fixture.hci->pop_pending_request();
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
  fbl::Mutex thread_ids_lock;
  std::optional<std::thread::id> reset0_thread_id __TA_GUARDED(thread_ids_lock);
  std::optional<std::thread::id> reset1_thread_id __TA_GUARDED(thread_ids_lock);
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
      {
        fbl::AutoLock lock(&state->thread_ids_lock);
        if (!state->reset1_thread_id.has_value()) {
          state->reset1_thread_id = std::this_thread::get_id();
        }
      }
      state->reset_nonzero_calls.fetch_add(1);
      return ZX_OK;
    }
    if (ep_address == 3) {
      return ZX_ERR_BAD_STATE;
    }
    if (ep_address != 0) {
      return ZX_OK;
    }
    {
      fbl::AutoLock lock(&state->thread_ids_lock);
      if (!state->reset0_thread_id.has_value()) {
        state->reset0_thread_id = std::this_thread::get_id();
      }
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
  usb_protocol_t raw_usb = {};
  ASSERT_OK(fixture.dev->DdkGetProtocol(ZX_PROTOCOL_USB, &raw_usb));
  ddk::UsbProtocolClient usb_proto(&raw_usb);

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

TEST_F(StandaloneDeviceTest, CallbackThreadResetZeroSerializesUnderEp0ResetLock) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  usb_protocol_t raw_usb = {};
  ASSERT_OK(fixture.dev->DdkGetProtocol(ZX_PROTOCOL_USB, &raw_usb));
  ddk::UsbProtocolClient usb_proto(&raw_usb);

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

TEST_F(StandaloneDeviceTest, ControlErrorRecoveryResetZeroSerializesUnderEp0ResetLock) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  usb_protocol_t raw_usb = {};
  ASSERT_OK(fixture.dev->DdkGetProtocol(ZX_PROTOCOL_USB, &raw_usb));
  ddk::UsbProtocolClient usb_proto(&raw_usb);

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

TEST_F(StandaloneDeviceTest, UsbCancelAllDrainsResetRequestsUnderEp0ResetLock) {
  StandaloneUsbDevice fixture;
  ASSERT_NO_FATAL_FAILURE(fixture.Init(dispatcher()));
  usb_protocol_t raw_usb = {};
  ASSERT_OK(fixture.dev->DdkGetProtocol(ZX_PROTOCOL_USB, &raw_usb));
  ddk::UsbProtocolClient usb_proto(&raw_usb);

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

  // Queued once `StopCallbackThread()` wakes `CallbackThread()` after setting
  // `callback_thread_stop_ = true`, so `CallbackThread()` runs `drain_trigger` on its final
  // `done == true` iteration and leaves `drain_reset0`/`drain_reset1` for `UsbCancelAll()`.
  std::optional<ProbeRequest> drain_trigger_req;
  ASSERT_OK(ProbeRequest::Alloc(&drain_trigger_req, 0, 0, fixture.dev->UsbGetRequestSize(),
                                [&](ProbeRequest) {
                                  drain_reset0.Queue(usb_proto);
                                  drain_reset1.Queue(usb_proto);
                                }));
  ASSERT_TRUE(drain_trigger_req.has_value());
  if (!drain_trigger_req.has_value()) {
    return;
  }
  ProbeRequest& drain_trigger = *drain_trigger_req;
  drain_trigger.request()->reset = true;
  drain_trigger.request()->reset_address = 2;

  struct DrainWaitState {
    fbl::RefPtr<FakeTimer> timer;
    ddk::UsbProtocolClient usb_proto;
    ProbeRequest* drain_trigger = nullptr;
    sync_completion_t callback_parked;
    std::atomic<bool> skip_or_done_drain{false};
  };
  auto drain_wait = std::make_shared<DrainWaitState>();
  drain_wait->timer = fixture.timer;
  drain_wait->usb_proto = usb_proto;
  drain_wait->drain_trigger = &drain_trigger;

  std::optional<ProbeRequest> kick_req;
  ASSERT_OK(ProbeRequest::Alloc(
      &kick_req, 0, 0, fixture.dev->UsbGetRequestSize(), [drain_wait](ProbeRequest) {
        // Runs on `CallbackThread()` after `callback_thread_completion_` reset
        // and before the next `WaitForCallback()` wait, ensuring no stale
        // signal wakes `callback_wait_handler` early.
        drain_wait->timer->set_callback_wait_handler(
            [drain_wait](sync_completion_t* completion, zx_duration_t) {
              sync_completion_signal(&drain_wait->callback_parked);
              const zx_status_t wait_status = sync_completion_wait(completion, kTestTimeout.get());
              if (wait_status == ZX_OK && !drain_wait->skip_or_done_drain.exchange(true)) {
                drain_wait->drain_trigger->Queue(drain_wait->usb_proto);
              }
              return wait_status;
            });
      }));
  ASSERT_TRUE(kick_req.has_value());
  if (!kick_req.has_value()) {
    return;
  }
  ProbeRequest& kick = *kick_req;
  kick.request()->reset = true;
  kick.request()->reset_address = 2;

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
  // `fixture.Release()` stops `CallbackThread()` before `kick`, `drain_reset*`, and `extra_reset`
  // unwind even on early failure.
  auto release_fixture = fit::defer([&] { fixture.Release(); });
  auto join_cancel = fit::defer([&] {
    drain_wait->skip_or_done_drain.store(true);
    fixture.timer->set_callback_wait_handler(nullptr);
    sync_completion_signal(&state->release_reset0);
    if (t_cancel.joinable()) {
      t_cancel.join();
    }
  });

  kick.Queue(usb_proto);
  ASSERT_OK(sync_completion_wait(&drain_wait->callback_parked, kTestTimeout.get()));
  // Clear now so the restarted `CallbackThread()` after `UsbCancelAll()` uses the default wait.
  fixture.timer->set_callback_wait_handler(nullptr);

  t_cancel = std::thread([&] { cancel_status.store(usb_proto.CancelAll(0)); });
  const std::thread::id expected_tid = t_cancel.get_id();

  ASSERT_OK(sync_completion_wait(&state->reset0_entered, kTestTimeout.get()));

  // Verify `UsbCancelAll()` dropped `callback_lock_` before calling `CompleteCallbackRequest()`:
  // `Queue(usb_proto)` acquires `callback_lock_` via `RequestComplete()` -> `QueueCallback()`.
  extra_reset.Queue(usb_proto);

  ASSERT_NO_FATAL_FAILURE(AssertReset0ContenderBlocks(usb_proto, state));
  t_cancel.join();
  join_cancel.cancel();
  ASSERT_OK(sync_completion_wait(&drain_reset0_state->done, kTestTimeout.get()));
  ASSERT_OK(sync_completion_wait(&drain_reset1_state->done, kTestTimeout.get()));
  ASSERT_OK(sync_completion_wait(&extra_reset_state->done, kTestTimeout.get()));
  EXPECT_OK(cancel_status.load());
  EXPECT_OK(drain_reset0_state->status.load());
  EXPECT_OK(drain_reset1_state->status.load());
  EXPECT_EQ(extra_reset_state->status.load(), ZX_ERR_BAD_STATE);
  EXPECT_EQ(state->reset0_calls.load(), 2u);
  EXPECT_EQ(state->reset_nonzero_calls.load(), 1u);
  EXPECT_EQ(state->max_concurrent_ep0_ops.load(), 1u);

  {
    fbl::AutoLock lock(&state->thread_ids_lock);
    EXPECT_EQ(state->reset0_thread_id, expected_tid);
    EXPECT_EQ(state->reset1_thread_id, expected_tid);
  }
}

TEST_F(DeviceTest, GetStringDescriptorLanguageTableNullBufferBounds) {
  auto usb = get_usb_protocol();
  size_t actual = 99;
  EXPECT_OK(usb.GetStringDescriptor(0, 0, nullptr, nullptr, 0, &actual));
  EXPECT_EQ(actual, 0u);

  actual = 99;
  EXPECT_EQ(usb.GetStringDescriptor(0, 0, nullptr, nullptr, 1, &actual), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(actual, 99u);
  EXPECT_EQ(usb.GetStringDescriptor(0, 0, nullptr, nullptr, 4, &actual), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(actual, 99u);
}

}  // namespace
}  // namespace usb_bus
