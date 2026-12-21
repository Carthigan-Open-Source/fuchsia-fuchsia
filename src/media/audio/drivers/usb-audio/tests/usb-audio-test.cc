// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.midi/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fuchsia/hardware/usb/composite/cpp/banjo.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/default.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/inspect/testing/cpp/zxtest/inspect.h>
#include <lib/sync/cpp/completion.h>
#include <zircon/fidl.h>
#include <zircon/status.h>

#include <array>
#include <condition_variable>
#include <iterator>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <thread>
#include <vector>

#include <usb/descriptors.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"
#include "src/media/audio/drivers/usb-audio/usb-audio-device.h"
#include "src/media/audio/drivers/usb-audio/usb-audio-stream.h"
#include "src/media/audio/drivers/usb-audio/usb-midi-sink.h"
#include "src/media/audio/drivers/usb-audio/usb-midi-source.h"

namespace {
namespace audio_fidl = fuchsia_hardware_audio;

class TestFakeEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    fake_usb_endpoint::FakeEndpoint::QueueRequests(request, completer);
    {
      std::lock_guard<std::mutex> _(wait_lock_);
      ++queue_calls_;
    }
    wait_cv_.notify_all();
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    std::optional<zx_status_t> injected_error;
    {
      std::lock_guard<std::mutex> _(wait_lock_);
      injected_error = cancel_all_error_;
      ++cancel_all_calls_;
    }
    if (injected_error.has_value()) {
      {
        std::lock_guard<std::mutex> _(lock_);
        requests_.clear();
      }
      completer.Reply(fit::as_error(*injected_error));
    } else {
      fake_usb_endpoint::FakeEndpoint::CancelAll(completer);
    }
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    std::optional<size_t> max_vmos;
    {
      std::lock_guard<std::mutex> _(wait_lock_);
      max_vmos = max_register_vmos_;
    }
    if (max_vmos.has_value() && request.vmo_ids().size() > *max_vmos) {
      request.vmo_ids().resize(*max_vmos);
    }
    fake_usb_endpoint::FakeEndpoint::RegisterVmos(request, completer);
  }

  void WaitForPendingRequests(size_t min_count) {
    std::unique_lock<std::mutex> lock(wait_lock_);
    wait_cv_.wait(lock, [&] { return pending_request_count() >= min_count; });
  }

  void SetMaxRegisterVmos(size_t max_vmos) {
    std::lock_guard<std::mutex> _(wait_lock_);
    max_register_vmos_ = max_vmos;
  }

  void SetCancelAllError(zx_status_t status) {
    std::lock_guard<std::mutex> _(wait_lock_);
    cancel_all_error_ = status;
  }

  size_t cancel_all_calls() {
    std::lock_guard<std::mutex> _(wait_lock_);
    return cancel_all_calls_;
  }

  size_t queue_calls() {
    std::lock_guard<std::mutex> _(wait_lock_);
    return queue_calls_;
  }

 private:
  std::mutex wait_lock_;
  std::condition_variable wait_cv_;
  size_t queue_calls_ = 0;
  size_t cancel_all_calls_ = 0;
  std::optional<size_t> max_register_vmos_;
  std::optional<zx_status_t> cancel_all_error_;
};

constexpr uint32_t kTestFrameRate = 48'000;
constexpr uint32_t MAX_OUTSTANDING_REQ = 6;  // Matches usb-audio-stream.cc

audio_fidl::wire::PcmFormat GetDefaultPcmFormat() {
  audio_fidl::wire::PcmFormat format;
  format.number_of_channels = 2;
  format.sample_format = audio_fidl::wire::SampleFormat::kPcmSigned;
  format.frame_rate = kTestFrameRate;
  format.bytes_per_sample = 2;
  format.valid_bits_per_sample = 16;
  return format;
}

fidl::WireSyncClient<audio_fidl::StreamConfig> GetStreamClient(
    fidl::ClientEnd<audio_fidl::StreamConfigConnector> client) {
  fidl::WireSyncClient client_wrap{std::move(client)};
  if (!client_wrap.is_valid()) {
    return {};
  }
  auto [stream_channel_local, stream_channel_remote] =
      fidl::Endpoints<audio_fidl::StreamConfig>::Create();
  const fidl::OneWayStatus status = client_wrap->Connect(std::move(stream_channel_remote));
  EXPECT_OK(status);
  return fidl::WireSyncClient<audio_fidl::StreamConfig>(std::move(stream_channel_local));
}

class FakeDevice
    : public ddk::UsbCompositeProtocol<FakeDevice>,
      public fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb::Usb, TestFakeEndpoint> {
 public:
  FakeDevice()
      : fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb::Usb, TestFakeEndpoint>(
            fdf::Dispatcher::GetCurrent()->async_dispatcher()) {}
  virtual ~FakeDevice() = default;

  compat::DeviceServer::BanjoConfig GetBanjoConfig() {
    compat::DeviceServer::BanjoConfig config{ZX_PROTOCOL_USB_COMPOSITE};
    config.callbacks[ZX_PROTOCOL_USB_COMPOSITE] = usb_composite_banjo_server_.callback();
    return config;
  }

  void GetDeviceDescriptor(
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::GetDeviceDescriptor>::Sync&
          completer) override {
    fuchsia_hardware_usb_descriptor::UsbDeviceDescriptor desc;
    bool close_channel = false;
    {
      std::lock_guard<std::mutex> _(state_lock_);
      close_channel = close_on_get_device_descriptor_;
      desc = device_descriptor_;
    }
    if (close_channel) {
      completer.Close(ZX_ERR_PEER_CLOSED);
      return;
    }
    completer.Reply(desc);
  }

  void GetDescriptors(
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::GetDescriptors>::Sync& completer)
      override {
    zx_status_t status = ZX_OK;
    std::vector<uint8_t> out;
    {
      std::lock_guard<std::mutex> _(state_lock_);
      status = get_descriptors_status_;
      if (status == ZX_OK) {
        if (custom_descriptors_.has_value()) {
          out = *custom_descriptors_;
        } else {
          std::span<const uint8_t> base = descriptors();
          out.assign(base.begin(), base.end());
        }
        out.insert(out.end(), claimed_descriptors_.begin(), claimed_descriptors_.end());
      }
    }
    if (status != ZX_OK) {
      completer.Reply(fit::as_error(status));
      return;
    }
    completer.Reply(fit::ok(fuchsia_hardware_usb::UsbGetDescriptorsResponse{{
        .descriptors = std::move(out),
    }}));
  }

  void GetStringDescriptor(
      fidl::Request<fuchsia_hardware_usb::Usb::GetStringDescriptor>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::GetStringDescriptor>::Sync&
          completer) override {
    std::optional<std::string> found;
    {
      std::lock_guard<std::mutex> _(state_lock_);
      if (auto it = string_descriptors_.find(request.desc_id()); it != string_descriptors_.end()) {
        found = it->second;
      }
    }
    if (!found.has_value()) {
      completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
      return;
    }
    const uint16_t actual_lang = request.lang_id() == 0 ? 0x0409 : request.lang_id();
    completer.Reply(fit::ok(fuchsia_hardware_usb::UsbGetStringDescriptorResponse{{
        .descriptor = std::move(*found),
        .actual_lang_id = actual_lang,
    }}));
  }

  void SetInterface(fidl::Request<fuchsia_hardware_usb::Usb::SetInterface>& request,
                    fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::SetInterface>::Sync&
                        completer) override {
    zx_status_t status = ZX_OK;
    {
      std::lock_guard<std::mutex> _(state_lock_);
      set_interface_calls_.emplace_back(request.interface_number(), request.alt_setting());
      status = set_interface_status_;
    }
    if (status == ZX_OK) {
      completer.Reply(fit::ok());
    } else {
      completer.Reply(fit::as_error(status));
    }
  }

  void ResetEndpoint(
      fidl::Request<fuchsia_hardware_usb::Usb::ResetEndpoint>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::ResetEndpoint>::Sync& completer)
      override {
    zx_status_t status = ZX_OK;
    {
      std::lock_guard<std::mutex> _(state_lock_);
      reset_endpoint_calls_.push_back(request.ep_address());
      status = reset_endpoint_status_;
    }
    if (status == ZX_OK) {
      completer.Reply(fit::ok());
    } else {
      completer.Reply(fit::as_error(status));
    }
  }

  void ControlTransfer(
      fidl::Request<fuchsia_hardware_usb::Usb::ControlTransfer>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::ControlTransfer>::Sync& completer)
      override {
    const fuchsia_hardware_usb_descriptor::UsbSetup& setup = request.setup();
    if (usb_request_is_in(setup.bm_request_type())) {
      if (!request.write_data().empty()) {
        completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
        return;
      }
      struct {
        uint8_t request_type;
        uint8_t request;
        uint16_t value;
        uint16_t index;
        uint8_t data0;
        std::optional<uint8_t> data1;
      } canned_replies[] = {
          // clang-format off
          {.request_type=0xA1, .request=0x82, .value=0x201, .index=0x900, .data0=0x00, .data1=0xdb},
          {.request_type=0xA1, .request=0x83, .value=0x201, .index=0x900, .data0=0x00, .data1=0x00},
          {.request_type=0xA1, .request=0x84, .value=0x201, .index=0x900, .data0=0x00, .data1=0x01},
          {.request_type=0xA1, .request=0x82, .value=0x202, .index=0x900, .data0=0x00, .data1=0xdb},
          {.request_type=0xA1, .request=0x83, .value=0x202, .index=0x900, .data0=0x00, .data1=0x00},
          {.request_type=0xA1, .request=0x84, .value=0x202, .index=0x900, .data0=0x00, .data1=0x01},
          {.request_type=0xA1, .request=0x81, .value=0x201, .index=0x900, .data0=0x00, .data1=0xf6},
          {.request_type=0xA1, .request=0x81, .value=0x100, .index=0x900, .data0=0x00, .data1=std::nullopt},
          {.request_type=0xA1, .request=0x82, .value=0x200, .index=0xA00, .data0=0x00, .data1=0xf4},
          {.request_type=0xA1, .request=0x83, .value=0x200, .index=0xA00, .data0=0x00, .data1=0x17},
          {.request_type=0xA1, .request=0x84, .value=0x200, .index=0xA00, .data0=0x00, .data1=0x01},
          {.request_type=0xA1, .request=0x81, .value=0x200, .index=0xA00, .data0=0x00, .data1=0x08},
          {.request_type=0xA1, .request=0x81, .value=0x100, .index=0xA00, .data0=0x00, .data1=std::nullopt},
          {.request_type=0xA1, .request=0x81, .value=0x700, .index=0xA00, .data0=0x01, .data1=std::nullopt},
          {.request_type=0xA1, .request=0x82, .value=0x200, .index=0xD00, .data0=0x00, .data1=0xe9},
          {.request_type=0xA1, .request=0x83, .value=0x200, .index=0xD00, .data0=0x00, .data1=0x08},
          {.request_type=0xA1, .request=0x84, .value=0x200, .index=0xD00, .data0=0x00, .data1=0x01},
          {.request_type=0xA1, .request=0x81, .value=0x200, .index=0xD00, .data0=0x00, .data1=0xf9},
          {.request_type=0xA1, .request=0x81, .value=0x100, .index=0xD00, .data0=0x01, .data1=std::nullopt},
          // clang-format on
      };
      for (const auto& canned_reply : canned_replies) {
        if (setup.bm_request_type() == canned_reply.request_type &&
            setup.b_request() == canned_reply.request && setup.w_value() == canned_reply.value &&
            setup.w_index() == canned_reply.index) {
          std::vector<uint8_t> read_data{canned_reply.data0};
          if (canned_reply.data1.has_value()) {
            read_data.push_back(*canned_reply.data1);
          }
          if (setup.w_length() < read_data.size()) {
            completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
            return;
          }
          completer.Reply(fit::ok(fuchsia_hardware_usb::UsbControlTransferResponse{
              {.read_data = std::move(read_data)}}));
          return;
        }
      }
      completer.Reply(fit::as_error(ZX_ERR_INTERNAL));
      return;
    }

    if (request.write_data().size() != setup.w_length()) {
      completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
      return;
    }

    zx_status_t status = ZX_OK;
    {
      std::lock_guard<std::mutex> _(state_lock_);
      control_transfer_calls_.push_back(setup);
      status = control_transfer_status_;
    }
    if (status == ZX_OK) {
      completer.Reply(fit::ok(fuchsia_hardware_usb::UsbControlTransferResponse{{.read_data = {}}}));
    } else {
      completer.Reply(fit::as_error(status));
    }
  }

  void SetInterfaceStatus(zx_status_t status) {
    std::lock_guard<std::mutex> _(state_lock_);
    set_interface_status_ = status;
  }

  std::vector<std::pair<uint8_t, uint8_t>> set_interface_calls() {
    std::lock_guard<std::mutex> _(state_lock_);
    return set_interface_calls_;
  }

  void SetResetEndpointStatus(zx_status_t status) {
    std::lock_guard<std::mutex> _(state_lock_);
    reset_endpoint_status_ = status;
  }

  std::vector<uint8_t> reset_endpoint_calls() {
    std::lock_guard<std::mutex> _(state_lock_);
    return reset_endpoint_calls_;
  }

  void SetControlTransferStatus(zx_status_t status) {
    std::lock_guard<std::mutex> _(state_lock_);
    control_transfer_status_ = status;
  }

  std::vector<fuchsia_hardware_usb_descriptor::UsbSetup> control_transfer_calls() {
    std::lock_guard<std::mutex> _(state_lock_);
    return control_transfer_calls_;
  }

  void SetGetDescriptorsStatus(zx_status_t status) {
    std::lock_guard<std::mutex> _(state_lock_);
    get_descriptors_status_ = status;
  }

  void SetCloseOnGetDeviceDescriptor(bool close) {
    std::lock_guard<std::mutex> _(state_lock_);
    close_on_get_device_descriptor_ = close;
  }

  void SetDeviceDescriptor(fuchsia_hardware_usb_descriptor::UsbDeviceDescriptor desc) {
    std::lock_guard<std::mutex> _(state_lock_);
    device_descriptor_ = std::move(desc);
  }

  void SetStringDescriptor(uint8_t desc_id, std::string value) {
    std::lock_guard<std::mutex> _(state_lock_);
    string_descriptors_[desc_id] = std::move(value);
  }

  void SetCustomDescriptors(std::vector<uint8_t> descriptors) {
    std::lock_guard<std::mutex> _(state_lock_);
    custom_descriptors_ = std::move(descriptors);
  }

  void SetAdditionalDescriptors(std::vector<uint8_t> descriptors) {
    std::lock_guard<std::mutex> _(state_lock_);
    additional_descriptors_ = std::move(descriptors);
  }

  size_t claimed_interface_count() {
    std::lock_guard<std::mutex> _(state_lock_);
    return claimed_interface_count_;
  }

  static std::span<const uint8_t> DefaultAudioDescriptors() { return usb_descriptor_; }

  // USB composite protocol implementation.
  size_t UsbCompositeGetAdditionalDescriptorLength() {
    std::lock_guard<std::mutex> _(state_lock_);
    return additional_descriptors_.size();
  }
  zx_status_t UsbCompositeGetAdditionalDescriptorList(uint8_t* out_desc_list, size_t desc_count,
                                                      size_t* out_desc_actual) {
    std::lock_guard<std::mutex> _(state_lock_);
    if (desc_count < additional_descriptors_.size()) {
      return ZX_ERR_BUFFER_TOO_SMALL;
    }
    if (!additional_descriptors_.empty()) {
      memcpy(out_desc_list, additional_descriptors_.data(), additional_descriptors_.size());
    }
    *out_desc_actual = additional_descriptors_.size();
    return ZX_OK;
  }
  zx_status_t UsbCompositeClaimInterface(const usb_interface_descriptor_t* desc, uint32_t length) {
    std::lock_guard<std::mutex> _(state_lock_);
    claimed_interface_count_++;
    const auto* bytes = reinterpret_cast<const uint8_t*>(desc);
    claimed_descriptors_.insert(claimed_descriptors_.end(), bytes, bytes + length);
    return ZX_OK;
  }

 protected:
  virtual std::span<const uint8_t> descriptors() const { return usb_descriptor_; }

 private:
  std::mutex state_lock_;
  fuchsia_hardware_usb_descriptor::UsbDeviceDescriptor device_descriptor_{{
      .b_length = 0x12,
      .b_descriptor_type = 0x01,
      .bcd_usb = 0x0200,
      .b_device_class = 0xe0,
      .b_device_sub_class = 0x01,
      .b_device_protocol = 0x01,
      .b_max_packet_size0 = 0x40,
      .id_vendor = 0x8087,
      .id_product = 0x0aaa,
      .bcd_device = 0x0002,
      .i_manufacturer = 0x00,
      .i_product = 0x00,
      .i_serial_number = 0x00,
      .b_num_configurations = 0x01,
  }};
  bool close_on_get_device_descriptor_ = false;
  zx_status_t get_descriptors_status_ = ZX_OK;
  std::optional<std::vector<uint8_t>> custom_descriptors_;
  std::vector<uint8_t> additional_descriptors_;
  std::vector<uint8_t> claimed_descriptors_;
  size_t claimed_interface_count_ = 0;
  std::map<uint8_t, std::string> string_descriptors_;
  zx_status_t set_interface_status_ = ZX_OK;
  std::vector<std::pair<uint8_t, uint8_t>> set_interface_calls_;
  zx_status_t reset_endpoint_status_ = ZX_OK;
  std::vector<uint8_t> reset_endpoint_calls_;
  zx_status_t control_transfer_status_ = ZX_OK;
  std::vector<fuchsia_hardware_usb_descriptor::UsbSetup> control_transfer_calls_;
  compat::BanjoServer usb_composite_banjo_server_{ZX_PROTOCOL_USB_COMPOSITE, this,
                                                  &usb_composite_protocol_ops_};

  static constexpr uint8_t usb_descriptor_[] = {
      0x09, 0x04, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x0a, 0x24, 0x01, 0x00, 0x01, 0x64,
      0x00, 0x02, 0x01, 0x02, 0x0c, 0x24, 0x02, 0x01, 0x01, 0x01, 0x00, 0x02, 0x03, 0x00, 0x00,
      0x00, 0x0c, 0x24, 0x02, 0x02, 0x01, 0x02, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x09, 0x24,
      0x03, 0x06, 0x01, 0x03, 0x00, 0x09, 0x00, 0x09, 0x24, 0x03, 0x07, 0x01, 0x01, 0x00, 0x08,
      0x00, 0x07, 0x24, 0x05, 0x08, 0x01, 0x0a, 0x00, 0x0a, 0x24, 0x06, 0x09, 0x0f, 0x01, 0x01,
      0x02, 0x02, 0x00, 0x09, 0x24, 0x06, 0x0a, 0x02, 0x01, 0x43, 0x00, 0x00, 0x09, 0x24, 0x06,
      0x0d, 0x02, 0x01, 0x03, 0x00, 0x00, 0x0d, 0x24, 0x04, 0x0f, 0x02, 0x01, 0x0d, 0x02, 0x03,
      0x00, 0x00, 0x00, 0x00, 0x09, 0x04, 0x01, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x09, 0x04,
      0x01, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x07, 0x24, 0x01, 0x01, 0x01, 0x01, 0x00, 0x0e,
      0x24, 0x02, 0x01, 0x02, 0x02, 0x10, 0x02, 0x80, 0xbb, 0x00, 0x44, 0xac, 0x00, 0x09, 0x05,
      0x01, 0x09, 0xc8, 0x00, 0x01, 0x00, 0x00, 0x07, 0x25, 0x01, 0x01, 0x01, 0x01, 0x00, 0x09,
      0x04, 0x02, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x09, 0x04, 0x02, 0x01, 0x01, 0x01, 0x02,
      0x00, 0x00, 0x07, 0x24, 0x01, 0x07, 0x01, 0x01, 0x00, 0x0e, 0x24, 0x02, 0x01, 0x01, 0x02,
      0x10, 0x02, 0x80, 0xbb, 0x00, 0x44, 0xac, 0x00, 0x09, 0x05, 0x82, 0x0d, 0x64, 0x00, 0x01,
      0x00, 0x00, 0x07, 0x25, 0x01, 0x01, 0x00, 0x00, 0x00,
  };
};
}  // namespace

namespace audio::usb {

template <class FakeDevType>
class TestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    device_server_.Initialize(component::kDefaultInstance, std::nullopt, fake_dev.GetBanjoConfig());
    zx_status_t status = device_server_.Serve(dispatcher, &to_driver_vfs);
    if (status != ZX_OK) {
      return zx::error(status);
    }
    zx::result<> res = to_driver_vfs.AddService<fuchsia_hardware_usb::UsbService>(
        fuchsia_hardware_usb::UsbService::InstanceHandler({
            .device = fake_dev.bind_handler(dispatcher),
        }));
    if (res.is_error()) {
      return res;
    }
    return zx::ok();
  }

  FakeDevType fake_dev;

 private:
  compat::DeviceServer device_server_;
};

template <class FakeDevType>
struct TestConfig {
  using DriverType = UsbAudioDevice;
  using EnvironmentType = TestEnvironment<FakeDevType>;
};

template <class FakeDevType>
class BaseUsbAudioTest : public inspect::InspectTestHelper, public zxtest::Test {
 public:
  void TearDown() override {
    if (!driver_stopped_) {
      ASSERT_OK(driver_test_.StopDriver());
    }
  }

 protected:
  void StopDriverOnce() {
    ASSERT_FALSE(driver_stopped_);
    driver_stopped_ = true;
    ASSERT_OK(driver_test_.StopDriver());
  }

  void WaitForPendingRequests(uint8_t ep_addr, size_t min_count) {
    TestFakeEndpoint* ep = nullptr;
    driver_test_.RunInEnvironmentTypeContext(
        [&](TestEnvironment<FakeDevType>& env) { ep = &env.fake_dev.fake_endpoint(ep_addr); });
    ep->WaitForPendingRequests(min_count);
  }

  fdf_testing::BackgroundDriverTest<TestConfig<FakeDevType>> driver_test_;
  bool driver_stopped_ = false;
};

using UsbAudioTest = BaseUsbAudioTest<FakeDevice>;

TEST_F(UsbAudioTest, Inspect) {
  ASSERT_OK(driver_test_.StartDriver());
  driver_test_.RunInDriverContext([&](UsbAudioDevice& dev) {
    ASSERT_NO_FATAL_FAILURE(ReadInspect(dev.streams().front().inspect().DuplicateVmo()));
  });

  auto* inspect = hierarchy().GetByPath({"usb_audio_stream"});
  ASSERT_TRUE(inspect);
  ASSERT_NO_FATAL_FAILURE(
      CheckProperty(inspect->node(), "state", inspect::StringPropertyValue("created")));
  ASSERT_NO_FATAL_FAILURE(
      CheckProperty(inspect->node(), "start_time", inspect::IntPropertyValue(0)));

  ASSERT_NO_FATAL_FAILURE(
      CheckProperty(inspect->node(), "supported_min_number_of_channels",
                    inspect::UintArrayValue({2, 2}, inspect::ArrayDisplayFormat::kFlat)));
  ASSERT_NO_FATAL_FAILURE(
      CheckProperty(inspect->node(), "supported_max_number_of_channels",
                    inspect::UintArrayValue({2, 2}, inspect::ArrayDisplayFormat::kFlat)));
  ASSERT_NO_FATAL_FAILURE(
      CheckProperty(inspect->node(), "supported_min_frame_rates",
                    inspect::UintArrayValue({48'000, 44'100}, inspect::ArrayDisplayFormat::kFlat)));
  ASSERT_NO_FATAL_FAILURE(
      CheckProperty(inspect->node(), "supported_max_frame_rates",
                    inspect::UintArrayValue({48'000, 44'100}, inspect::ArrayDisplayFormat::kFlat)));
  ASSERT_NO_FATAL_FAILURE(
      CheckProperty(inspect->node(), "supported_bits_per_slot",
                    inspect::UintArrayValue({16, 16}, inspect::ArrayDisplayFormat::kFlat)));
  ASSERT_NO_FATAL_FAILURE(
      CheckProperty(inspect->node(), "supported_bits_per_sample",
                    inspect::UintArrayValue({16, 16}, inspect::ArrayDisplayFormat::kFlat)));
  ASSERT_NO_FATAL_FAILURE(CheckProperty(
      inspect->node(), "supported_sample_formats",
      inspect::StringArrayValue({"PCM_signed", "PCM_signed"}, inspect::ArrayDisplayFormat::kFlat)));
}

TEST_F(UsbAudioTest, GetStreamProperties) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));

  auto result = stream_client->GetProperties();
  ASSERT_OK(result.status());

  ASSERT_EQ(result.value().properties.clock_domain(), audio_fidl::wire::kClockDomainMonotonic);
  ASSERT_EQ(result.value().properties.min_gain_db(), -37.);
  ASSERT_EQ(result.value().properties.max_gain_db(), 0.);
  ASSERT_EQ(result.value().properties.gain_step_db(), 1.);
  ASSERT_EQ(result.value().properties.can_mute(), true);
  ASSERT_EQ(result.value().properties.can_agc(), false);
  ASSERT_EQ(result.value().properties.plug_detect_capabilities(),
            audio_fidl::wire::PlugDetectCapabilities::kHardwired);
}

TEST_F(UsbAudioTest, MultipleStreamConfigClients) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  fidl::WireSyncClient client_wrap{std::move(client.value())};
  {
    auto [stream_channel_local, stream_channel_remote] =
        fidl::Endpoints<audio_fidl::StreamConfig>::Create();
    ASSERT_OK(client_wrap->Connect(std::move(stream_channel_remote)));
    // To make sure the 1-way Connect call is completed in the StreamConfigConnector server,
    // make a 2-way call. Since StreamConfigConnector does not have a 2-way call, we use
    // StreamConfig synchronously.
    auto stream_client =
        fidl::WireSyncClient<audio_fidl::StreamConfig>(std::move(stream_channel_local));
    ASSERT_TRUE(stream_client.is_valid());
    auto result = stream_client->GetProperties();
    ASSERT_OK(result.status());
  }
  {
    auto [stream_channel_local, stream_channel_remote] =
        fidl::Endpoints<audio_fidl::StreamConfig>::Create();
    ASSERT_OK(client_wrap->Connect(std::move(stream_channel_remote)));
    // To make sure the 1-way Connect call is completed in the StreamConfigConnector server,
    // make a 2-way call. Since StreamConfigConnector does not have a 2-way call, we use
    // StreamConfig synchronously.
    auto stream_client =
        fidl::WireSyncClient<audio_fidl::StreamConfig>(std::move(stream_channel_local));
    ASSERT_TRUE(stream_client.is_valid());
    auto result = stream_client->GetProperties();
    ASSERT_OK(result.status());
  }
}

TEST_F(UsbAudioTest, SetAndGetGain) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  constexpr float kTestGain = -12.f;
  {
    fidl::Arena allocator;
    audio_fidl::wire::GainState gain_state(allocator);
    gain_state.set_gain_db(kTestGain);
    auto status = stream_client->SetGain(std::move(gain_state));
    ASSERT_OK(status.status());
  }

  auto gain_state = stream_client->WatchGainState();
  ASSERT_OK(gain_state.status());

  ASSERT_EQ(kTestGain, gain_state.value().gain_state.gain_db());

  // The output path's feature unit (ID 9 on interface 0) only has per-channel volume, so the
  // new gain must reach the device as one class SET_CUR per channel, for channels 1 and 2.
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
    const std::vector<fuchsia_hardware_usb_descriptor::UsbSetup> calls =
        env.fake_dev.control_transfer_calls();
    ASSERT_GE(calls.size(), 2u);
    for (size_t i = 0; i < 2; ++i) {
      const fuchsia_hardware_usb_descriptor::UsbSetup& setup = calls[calls.size() - 2 + i];
      EXPECT_EQ(setup.bm_request_type(), kClassInterfaceOut);
      EXPECT_EQ(setup.b_request(),
                fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::AudioRequest::kSetCur));
      EXPECT_EQ(setup.w_value(), 0x0201 + i);
      EXPECT_EQ(setup.w_index(), 0x0900);
      EXPECT_EQ(setup.w_length(), 2u);
    }
  });
}

TEST_F(UsbAudioTest, Enumerate) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  auto ret = stream_client->GetSupportedFormats();
  auto& supported_formats = ret.value().supported_formats;
  ASSERT_EQ(2, supported_formats.size());

  auto& formats1 = supported_formats[0].pcm_supported_formats();
  ASSERT_EQ(1, formats1.channel_sets().size());
  ASSERT_EQ(2, formats1.channel_sets()[0].attributes().size());
  ASSERT_EQ(1, formats1.sample_formats().size());
  ASSERT_EQ(audio_fidl::wire::SampleFormat::kPcmSigned, formats1.sample_formats()[0]);
  ASSERT_EQ(1, formats1.frame_rates().size());
  ASSERT_EQ(48'000, formats1.frame_rates()[0]);
  ASSERT_EQ(1, formats1.bytes_per_sample().size());
  ASSERT_EQ(2, formats1.bytes_per_sample()[0]);
  ASSERT_EQ(1, formats1.valid_bits_per_sample().size());
  ASSERT_EQ(16, formats1.valid_bits_per_sample()[0]);

  auto& formats2 = supported_formats[1].pcm_supported_formats();
  ASSERT_EQ(1, formats2.channel_sets().size());
  ASSERT_EQ(2, formats2.channel_sets()[0].attributes().size());
  ASSERT_EQ(1, formats2.sample_formats().size());
  ASSERT_EQ(audio_fidl::wire::SampleFormat::kPcmSigned, formats2.sample_formats()[0]);
  ASSERT_EQ(1, formats2.frame_rates().size());
  ASSERT_EQ(44'100, formats2.frame_rates()[0]);
  ASSERT_EQ(1, formats2.bytes_per_sample().size());
  ASSERT_EQ(2, formats2.bytes_per_sample()[0]);
  ASSERT_EQ(1, formats2.valid_bits_per_sample().size());
  ASSERT_EQ(16, formats2.valid_bits_per_sample()[0]);
}

class FakeDeviceContinuousFrameRatesRange : public FakeDevice {
 public:
  FakeDeviceContinuousFrameRatesRange() = default;

 protected:
  std::span<const uint8_t> descriptors() const override { return usb_descriptor2_; }

 private:
  static constexpr uint8_t usb_descriptor2_[] = {
      // clang-format off
      0x09, 0x04, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x0a, 0x24, 0x01, 0x00, 0x01, 0x64,
      0x00, 0x02, 0x01, 0x02, 0x0c, 0x24, 0x02, 0x01, 0x01, 0x01, 0x00, 0x02, 0x03, 0x00, 0x00,
      0x00, 0x0c, 0x24, 0x02, 0x02, 0x01, 0x02, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x09, 0x24,
      0x03, 0x06, 0x01, 0x03, 0x00, 0x09, 0x00, 0x09, 0x24, 0x03, 0x07, 0x01, 0x01, 0x00, 0x08,
      0x00, 0x07, 0x24, 0x05, 0x08, 0x01, 0x0a, 0x00, 0x0a, 0x24, 0x06, 0x09, 0x0f, 0x01, 0x01,
      0x02, 0x02, 0x00, 0x09, 0x24, 0x06, 0x0a, 0x02, 0x01, 0x43, 0x00, 0x00, 0x09, 0x24, 0x06,
      0x0d, 0x02, 0x01, 0x03, 0x00, 0x00, 0x0d, 0x24, 0x04, 0x0f, 0x02, 0x01, 0x0d, 0x02, 0x03,
      0x00, 0x00, 0x00, 0x00, 0x09, 0x04, 0x01, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x09, 0x04,
      0x01, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x07, 0x24, 0x01, 0x01, 0x01, 0x01, 0x00,
      // Type I Format Type Descriptor.
      0x0e,              // Length.
      0x24,              // Type CS_INTERFACE.
      0x02,              // Subtype FORMAT_TYPE.
      0x01,              // FormatType FORMAT_TYPE_I.
      0x02,              // 2 channels.
      0x02,              // SubFrameSize.
      0x10,              // 16 bits resolution.
      0x00,              // bSamFreqType = Continuous sampling frequency.
      0x40, 0x1F, 0x00,  // 8kHz.
      0x80, 0xbb, 0x00,  // 48kHz, this range specifies the valid 8, 16, 32 and 48kHz.
      // End of Type I Format Type Descriptor.
      0x09, 0x05, 0x01, 0x09, 0xc8, 0x00, 0x01, 0x00, 0x00, 0x07, 0x25, 0x01, 0x01, 0x01, 0x01,
      0x00, 0x09, 0x04, 0x02, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x09, 0x04, 0x02, 0x01, 0x01,
      0x01, 0x02, 0x00, 0x00, 0x07, 0x24, 0x01, 0x07, 0x01, 0x01, 0x00,
      0x0e,              // Length.
      0x24,              // Type CS_INTERFACE.
      0x02,              // Subtype FORMAT_TYPE.
      0x01,              // FormatType FORMAT_TYPE_I.
      0x01,              // 1 channel.
      0x02,              // SubFrameSize.
      0x10,              // 16 bits resolution.
      0x00,              // bSamFreqType = Continuous sampling frequency.
      0x44, 0xac, 0x00,  // 44.1kHz.
      0x88, 0x58, 0x01,  // 88.2kHz, this range specifies the valid 44.1 and 88.2kHz.
      // End of Type I Format Type Descriptor.
      0x09, 0x05, 0x82, 0x0d, 0x64, 0x00, 0x01, 0x00, 0x00, 0x07, 0x25, 0x01, 0x01, 0x00, 0x00,
      0x00,
      // clang-format on
  };
};

using UsbAudioContinuousFrameRatesTest = BaseUsbAudioTest<FakeDeviceContinuousFrameRatesRange>;

TEST_F(UsbAudioContinuousFrameRatesTest,
       EnumerateWithDescriptorIncludingContinuousFrameRatesRange) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  // We get the formats from the first interface in the descriptor.
  auto ret2 = stream_client->GetSupportedFormats();
  ASSERT_TRUE(ret2.ok());
  auto& supported_formats = ret2.value().supported_formats;
  ASSERT_EQ(4, supported_formats.size());

  ASSERT_EQ(1, supported_formats[0].pcm_supported_formats().frame_rates().size());
  ASSERT_EQ(1, supported_formats[1].pcm_supported_formats().frame_rates().size());
  ASSERT_EQ(1, supported_formats[2].pcm_supported_formats().frame_rates().size());
  ASSERT_EQ(1, supported_formats[3].pcm_supported_formats().frame_rates().size());

  ASSERT_EQ(8'000, supported_formats[0].pcm_supported_formats().frame_rates()[0]);
  ASSERT_EQ(16'000, supported_formats[1].pcm_supported_formats().frame_rates()[0]);
  ASSERT_EQ(32'000, supported_formats[2].pcm_supported_formats().frame_rates()[0]);
  ASSERT_EQ(48'000, supported_formats[3].pcm_supported_formats().frame_rates()[0]);
}

class FakeDeviceBadContinuousFrameRatesRange : public FakeDevice {
 public:
  FakeDeviceBadContinuousFrameRatesRange() = default;

 protected:
  std::span<const uint8_t> descriptors() const override { return usb_descriptor2_; }

 private:
  static inline constexpr uint8_t usb_descriptor2_[] = {
      // clang-format off
      0x09, 0x04, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x0a, 0x24, 0x01, 0x00, 0x01, 0x64,
      0x00, 0x02, 0x01, 0x02, 0x0c, 0x24, 0x02, 0x01, 0x01, 0x01, 0x00, 0x02, 0x03, 0x00, 0x00,
      0x00, 0x0c, 0x24, 0x02, 0x02, 0x01, 0x02, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x09, 0x24,
      0x03, 0x06, 0x01, 0x03, 0x00, 0x09, 0x00, 0x09, 0x24, 0x03, 0x07, 0x01, 0x01, 0x00, 0x08,
      0x00, 0x07, 0x24, 0x05, 0x08, 0x01, 0x0a, 0x00, 0x0a, 0x24, 0x06, 0x09, 0x0f, 0x01, 0x01,
      0x02, 0x02, 0x00, 0x09, 0x24, 0x06, 0x0a, 0x02, 0x01, 0x43, 0x00, 0x00, 0x09, 0x24, 0x06,
      0x0d, 0x02, 0x01, 0x03, 0x00, 0x00, 0x0d, 0x24, 0x04, 0x0f, 0x02, 0x01, 0x0d, 0x02, 0x03,
      0x00, 0x00, 0x00, 0x00, 0x09, 0x04, 0x01, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x09, 0x04,
      0x01, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x07, 0x24, 0x01, 0x01, 0x01, 0x01, 0x00,
      // Type I Format Type Descriptor.
      0x0e,              // Length.
      0x24,              // Type CS_INTERFACE.
      0x02,              // Subtype FORMAT_TYPE.
      0x01,              // FormatType FORMAT_TYPE_I.
      0x02,              // 2 channels.
      0x02,              // SubFrameSize.
      0x10,              // 16 bits resolution.
      0x00,              // bSamFreqType = Continuous sampling frequency.
      0x80, 0xbb, 0x00,  // 48kHz.
      0x40, 0x1F, 0x00,  // 8kHz this is incorrect, the max frequency in the range is lower.
      // End of Type I Format Type Descriptor.
      0x09, 0x05, 0x01, 0x09, 0xc8, 0x00, 0x01, 0x00, 0x00, 0x07, 0x25, 0x01, 0x01, 0x01, 0x01,
      0x00, 0x09, 0x04, 0x02, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x09, 0x04, 0x02, 0x01, 0x01,
      0x01, 0x02, 0x00, 0x00, 0x07, 0x24, 0x01, 0x07, 0x01, 0x01, 0x00,
      0x0e,              // Length.
      0x24,              // Type CS_INTERFACE.
      0x02,              // Subtype FORMAT_TYPE.
      0x01,              // FormatType FORMAT_TYPE_I.
      0x01,              // 1 channel.
      0x02,              // SubFrameSize.
      0x10,              // 16 bits resolution.
      0x00,              // bSamFreqType = Continuous sampling frequency.
      0xd2, 0x04, 0x00,  // 1234Hz.
      0xd3, 0x04, 0x00,  // 1235Hz incorrect continuous range, can't generate a family rate.
      // End of Type I Format Type Descriptor.
      0x09, 0x05, 0x82, 0x0d, 0x64, 0x00, 0x01, 0x00, 0x00, 0x07, 0x25, 0x01, 0x01, 0x00, 0x00,
      0x00,
      // clang-format on
  };
};

using UsbAudioBadContinuousFrameRatesTest =
    BaseUsbAudioTest<FakeDeviceBadContinuousFrameRatesRange>;

TEST_F(UsbAudioBadContinuousFrameRatesTest, EnumerateBadContinuousFrameRatesRange) {
  ASSERT_OK(driver_test_.StartDriver());
  driver_test_.RunInNodeContext([](fdf_testing::TestNode& node) {
    // No child nodes exist; both streaming interfaces failed to produce valid formats.
    ASSERT_EQ(node.children().size(), 0u);
  });
}

class FakeMidiDevice : public FakeDevice {
 public:
  static constexpr uint8_t kInEpAddr = 0x83;

  FakeMidiDevice() = default;

 protected:
  std::span<const uint8_t> descriptors() const override { return usb_descriptor_midi_; }

 private:
  static constexpr uint8_t usb_descriptor_midi_[] = {
      // clang-format off
      // Interface 0: MIDI Streaming
      0x09, 0x04, 0x00, 0x00, 0x01, 0x01, 0x03, 0x00, 0x00,
      // Bulk IN Endpoint (0x83), wMaxPacketSize = 2
      0x07, 0x05, kInEpAddr, 0x02, 0x02, 0x00, 0x00,
      // clang-format on
  };
};

using UsbMidiTest = BaseUsbAudioTest<FakeMidiDevice>;

TEST_F(UsbMidiTest, ReadClampsToCopied) {
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeMidiDevice>& env) {
    env.fake_dev.ExpectConnectToEndpoint(FakeMidiDevice::kInEpAddr);
  });
  ASSERT_OK(driver_test_.StartDriver());
  zx::result ctrl_local =
      driver_test_.ConnectThroughDevfs<fuchsia_hardware_midi::Controller>("usb-midi-source-0");
  ASSERT_OK(ctrl_local.status_value());

  auto [local, remote] = fidl::Endpoints<fuchsia_hardware_midi::Device>::Create();
  auto open_res = fidl::WireCall(ctrl_local.value())->OpenSession(std::move(remote));
  ASSERT_OK(open_res.status());

  // Wait for OpenSession to queue IN requests before completing one.
  WaitForPendingRequests(FakeMidiDevice::kInEpAddr, 1);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeMidiDevice::kInEpAddr)
        .RequestComplete(ZX_OK, std::vector<uint8_t>{0x00, 0x90});
  });

  auto read_res = fidl::WireCall(local)->Read();
  ASSERT_OK(read_res.status());
  ASSERT_TRUE(read_res->is_ok());
  ASSERT_EQ(read_res->value()->event.size(), 1u);
  ASSERT_EQ(read_res->value()->event[0], 0x90);
}

class FakeFullMidiDevice : public FakeDevice {
 public:
  static constexpr uint8_t kOutEpAddr = 0x02;
  static constexpr uint8_t kInEpAddr = 0x83;
  static constexpr uint16_t kMaxPacketSize = 64;

  FakeFullMidiDevice() = default;

 protected:
  std::span<const uint8_t> descriptors() const override { return usb_descriptor_midi_; }

 private:
  static constexpr uint8_t usb_descriptor_midi_[] = {
      // clang-format off
      // Interface 0: MIDI Streaming (2 bulk endpoints)
      0x09, 0x04, 0x00, 0x00, 0x02, 0x01, 0x03, 0x00, 0x00,
      // Bulk OUT Endpoint (0x02), wMaxPacketSize = 64
      0x07, 0x05, kOutEpAddr, 0x02, 0x40, 0x00, 0x00,
      // Bulk IN Endpoint (0x83), wMaxPacketSize = 64
      0x07, 0x05, kInEpAddr, 0x02, 0x40, 0x00, 0x00,
      // clang-format on
  };
};

class UsbMidiFullTest : public BaseUsbAudioTest<FakeFullMidiDevice> {
 protected:
  struct PendingCall {
    libsync::Completion done;
    zx_status_t fidl_status = ZX_OK;
    zx_status_t domain_status = ZX_OK;
    std::vector<uint8_t> event;

    template <typename Result>
    void Complete(Result& result) {
      fidl_status = result.status();
      if (result.ok()) {
        domain_status = result->is_error() ? result->error_value() : ZX_OK;
      }
      done.Signal();
    }

    zx_status_t combined_status() const {
      return fidl_status != ZX_OK ? fidl_status : domain_status;
    }
  };

  class AsyncMidiClient {
   public:
    AsyncMidiClient(fidl::ClientEnd<fuchsia_hardware_midi::Device> client_end,
                    const char* thread_name)
        : loop_(&kAsyncLoopConfigNeverAttachToThread),
          client_(std::move(client_end), loop_.dispatcher()) {
      ZX_ASSERT(loop_.StartThread(thread_name) == ZX_OK);
    }

    void StartRead(PendingCall& out) {
      client_->Read().ThenExactlyOnce(
          [&out](fidl::WireUnownedResult<fuchsia_hardware_midi::Device::Read>& result) {
            if (result.ok() && result->is_ok()) {
              out.event.assign(result->value()->event.begin(), result->value()->event.end());
            }
            out.Complete(result);
          });
    }

    void StartWrite(std::vector<uint8_t>& payload, PendingCall& out) {
      client_->Write(fidl::VectorView<uint8_t>::FromExternal(payload))
          .ThenExactlyOnce(
              [&out](fidl::WireUnownedResult<fuchsia_hardware_midi::Device::Write>& result) {
                out.Complete(result);
              });
    }

    fidl::WireSharedClient<fuchsia_hardware_midi::Device>& client() { return client_; }

   private:
    // client_ is destroyed before loop_ shuts down and joins its thread.
    async::Loop loop_;
    fidl::WireSharedClient<fuchsia_hardware_midi::Device> client_;
  };

  void StartWithBothEndpoints() {
    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
      env.fake_dev.ExpectConnectToEndpoint(FakeFullMidiDevice::kOutEpAddr);
      env.fake_dev.ExpectConnectToEndpoint(FakeFullMidiDevice::kInEpAddr);
    });
    ASSERT_OK(driver_test_.StartDriver());
  }

  fidl::ClientEnd<fuchsia_hardware_midi::Device> OpenDevice(
      const char* dev_name,
      fidl::ClientEnd<fuchsia_hardware_midi::Controller>* out_ctrl = nullptr) {
    zx::result ctrl = driver_test_.ConnectThroughDevfs<fuchsia_hardware_midi::Controller>(dev_name);
    EXPECT_OK(ctrl.status_value());
    if (ctrl.is_error()) {
      return {};
    }
    auto [local, remote] = fidl::Endpoints<fuchsia_hardware_midi::Device>::Create();
    EXPECT_OK(fidl::WireCall(ctrl.value())->OpenSession(std::move(remote)).status());
    if (out_ctrl != nullptr) {
      *out_ctrl = std::move(ctrl.value());
    }
    return std::move(local);
  }

  static std::optional<zx_status_t> ReadEpitaph(const zx::channel& channel) {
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

  static void ExpectClearEndpointHalt(const fuchsia_hardware_usb_descriptor::UsbSetup& setup,
                                      uint8_t ep_addr) {
    EXPECT_EQ(setup.bm_request_type(), kStandardEndpointOut);
    EXPECT_EQ(setup.b_request(),
              fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::StandardRequest::kClearFeature));
    EXPECT_EQ(setup.w_value(),
              fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::FeatureSelector::kEndpointHalt));
    EXPECT_EQ(setup.w_index(), ep_addr);
    EXPECT_EQ(setup.w_length(), 0u);
  }

  fidl::ClientEnd<fuchsia_hardware_midi::Device> ReopenDevice(
      fidl::ClientEnd<fuchsia_hardware_midi::Controller>& ctrl) {
    while (true) {
      zx_signals_t observed = 0;
      if (ctrl.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), &observed) ==
          ZX_OK) {
        ADD_FAILURE("MIDI controller channel closed while reopening session");
        return {};
      }

      auto [local, remote] = fidl::Endpoints<fuchsia_hardware_midi::Device>::Create();
      zx_status_t open_status = fidl::WireCall(ctrl)->OpenSession(std::move(remote)).status();
      EXPECT_OK(open_status);
      if (open_status != ZX_OK) {
        return {};
      }
      auto info = fidl::WireCall(local)->GetInfo();
      if (info.ok()) {
        return std::move(local);
      }
      EXPECT_STATUS(info.status(), ZX_ERR_PEER_CLOSED);
      if (info.status() != ZX_ERR_PEER_CLOSED) {
        return {};
      }
      const std::optional<zx_status_t> epitaph = ReadEpitaph(local.channel());
      if (epitaph != ZX_ERR_ALREADY_BOUND) {
        ADD_FAILURE("OpenSession rejected unexpectedly (epitaph=%s)",
                    epitaph.has_value() ? zx_status_get_string(*epitaph) : "none");
        return {};
      }
      std::this_thread::yield();
    }
  }

  void ExpectReadEvent(const fidl::ClientEnd<fuchsia_hardware_midi::Device>& dev,
                       const std::vector<uint8_t>& expected) {
    auto res = fidl::WireCall(dev)->Read();
    ASSERT_OK(res.status());
    ASSERT_TRUE(res->is_ok());
    const std::vector<uint8_t> actual(res->value()->event.begin(), res->value()->event.end());
    EXPECT_EQ(actual, expected);
  }

  size_t CompleteAllPending(uint8_t ep_addr, size_t count, zx_status_t status,
                            size_t transfer_size = 0) {
    WaitForPendingRequests(ep_addr, count);
    size_t queue_calls_before = 0;
    driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
      auto& ep = env.fake_dev.fake_endpoint(ep_addr);
      queue_calls_before = ep.queue_calls();
      for (size_t i = 0; i < count; ++i) {
        ep.RequestComplete(status, transfer_size);
      }
    });
    return queue_calls_before;
  }

  void ExpectNoRequeues(uint8_t ep_addr, size_t queue_calls_before) {
    driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
      auto& ep = env.fake_dev.fake_endpoint(ep_addr);
      EXPECT_EQ(ep.pending_request_count(), 0u);
      EXPECT_EQ(ep.queue_calls(), queue_calls_before);
    });
  }

  void ExpectSourceHaltsOnError(fidl::ClientEnd<fuchsia_hardware_midi::Device> source_end,
                                zx_status_t err, const char* thread_name) {
    PendingCall read;
    AsyncMidiClient source(std::move(source_end), thread_name);
    source.StartRead(read);
    ASSERT_OK(source.client().sync()->GetInfo().status());

    const size_t queue_calls_before =
        CompleteAllPending(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount, err);

    read.done.Wait();
    ASSERT_OK(read.fidl_status);
    EXPECT_STATUS(read.domain_status, err);
    ASSERT_NO_FATAL_FAILURE(ExpectNoRequeues(FakeFullMidiDevice::kInEpAddr, queue_calls_before));

    auto after = source.client().sync()->Read();
    ASSERT_OK(after.status());
    ASSERT_TRUE(after->is_error());
    EXPECT_STATUS(after->error_value(), err);
  }

  void ExpectSinkHaltsOnError(fidl::ClientEnd<fuchsia_hardware_midi::Device> sink_end,
                              zx_status_t err, const char* thread_name) {
    std::vector<uint8_t> payload1(UsbMidiSink::kWriteReqCount + 1, 0xF8);
    std::vector<uint8_t> payload2 = {0xF8};
    PendingCall write1;
    PendingCall write2;
    AsyncMidiClient sink(std::move(sink_end), thread_name);
    sink.StartWrite(payload1, write1);
    sink.StartWrite(payload2, write2);
    ASSERT_OK(sink.client().sync()->GetInfo().status());

    const size_t queue_calls_before =
        CompleteAllPending(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kWriteReqCount, err);

    write1.done.Wait();
    write2.done.Wait();
    ASSERT_OK(write1.fidl_status);
    EXPECT_STATUS(write1.domain_status, err);
    ASSERT_OK(write2.fidl_status);
    EXPECT_STATUS(write2.domain_status, err);
    ASSERT_NO_FATAL_FAILURE(ExpectNoRequeues(FakeFullMidiDevice::kOutEpAddr, queue_calls_before));

    std::vector<uint8_t> one = {0xF8};
    auto after = sink.client().sync()->Write(fidl::VectorView<uint8_t>::FromExternal(one));
    ASSERT_OK(after.status());
    ASSERT_TRUE(after->is_error());
    EXPECT_STATUS(after->error_value(), err);
  }
};

TEST_F(UsbMidiFullTest, SourceGetInfoAndWriteUnsupported) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto source = OpenDevice("usb-midi-source-0");
  ASSERT_TRUE(source.is_valid());

  auto info = fidl::WireCall(source)->GetInfo();
  ASSERT_OK(info.status());
  EXPECT_FALSE(info->info.is_sink);
  EXPECT_TRUE(info->info.is_source);

  std::vector<uint8_t> data = {0x90, 0x3C, 0x7F};
  auto write = fidl::WireCall(source)->Write(fidl::VectorView<uint8_t>::FromExternal(data));
  ASSERT_OK(write.status());
  ASSERT_TRUE(write->is_error());
  EXPECT_STATUS(write->error_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(UsbMidiFullTest, SourceReadsValidMidiEventsAndSkipsZlp) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto source = OpenDevice("usb-midi-source-0");
  ASSERT_TRUE(source.is_valid());

  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
    // ZLP must be skipped without delivering an event.
    ep.RequestComplete(ZX_OK, 0);
    // Transient non-halting read error must requeue without failing or halting the session.
    ep.RequestComplete(ZX_ERR_IO, 0);
    // 3-byte Note On.
    ep.RequestComplete(ZX_OK, std::vector<uint8_t>{0x09, 0x90, 0x3C, 0x7F});
    // 2-byte Program Change.
    ep.RequestComplete(ZX_OK, std::vector<uint8_t>{0x0C, 0xC0, 0x05, 0x00});
    // 1-byte Timing Clock.
    ep.RequestComplete(ZX_OK, std::vector<uint8_t>{0x0F, 0xF8, 0x00, 0x00});
    // 1-byte USB packet (only CIN header) -> 0-byte event.
    ep.RequestComplete(ZX_OK, std::vector<uint8_t>{0x09});
    // Data byte (< 0x80) in status position -> 0-byte event.
    ep.RequestComplete(ZX_OK, std::vector<uint8_t>{0x09, 0x40, 0x00, 0x00});
  });

  const std::vector<std::vector<uint8_t>> expected_events = {
      {0x90, 0x3C, 0x7F}, {0xC0, 0x05}, {0xF8}, {}, {},
  };
  for (const auto& expected : expected_events) {
    ASSERT_NO_FATAL_FAILURE(ExpectReadEvent(source, expected));
  }
  // Confirm ZLP, transient ZX_ERR_IO, and consumed event requests were all re-queued.
  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
}

TEST_F(UsbMidiFullTest, SourceSessionLifecycleDiscardsStaleReads) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> ctrl;
  auto session1 = OpenDevice("usb-midi-source-0", &ctrl);
  ASSERT_TRUE(session1.is_valid());
  // Sync barrier confirming session1 is bound.
  ASSERT_OK(fidl::WireCall(session1)->GetInfo().status());

  // Second concurrent session must be rejected with ZX_ERR_ALREADY_BOUND.
  {
    auto [dup_local, dup_remote] = fidl::Endpoints<fuchsia_hardware_midi::Device>::Create();
    ASSERT_OK(fidl::WireCall(ctrl)->OpenSession(std::move(dup_remote)).status());
    auto info = fidl::WireCall(dup_local)->GetInfo();
    EXPECT_STATUS(info.status(), ZX_ERR_PEER_CLOSED);
  }

  // Deliver a stale packet (20 -> 19) followed by a ZLP (19 -> 18) on the same
  // endpoint channel. Waiting for pending requests to return to 19 proves the
  // ZLP was re-queued, which causally guarantees the preceding stale packet is
  // already buffered in session1 before we close it.
  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
    ep.RequestComplete(ZX_OK, std::vector<uint8_t>{0x09, 0x90, 0x11, 0x22});
    ep.RequestComplete(ZX_OK, 0);
  });
  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount - 1);
  session1.reset();

  // Reopen a new session (retrying if server unbind is still in progress).
  auto session2 = ReopenDevice(ctrl);
  ASSERT_TRUE(session2.is_valid());

  // Deliver a fresh packet; session2 must receive the fresh packet, not the stale one.
  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr)
        .RequestComplete(ZX_OK, std::vector<uint8_t>{0x09, 0x90, 0x55, 0x66});
  });

  auto res = fidl::WireCall(session2)->Read();
  ASSERT_OK(res.status());
  ASSERT_TRUE(res->is_ok());
  ASSERT_EQ(res->value()->event.size(), 3u);
  EXPECT_EQ(res->value()->event[1], 0x55);
  EXPECT_EQ(res->value()->event[2], 0x66);
}

TEST_F(UsbMidiFullTest, SourceDisconnectUnblocksPendingRead) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto source_end = OpenDevice("usb-midi-source-0");
  ASSERT_TRUE(source_end.is_valid());

  PendingCall read;
  AsyncMidiClient source(std::move(source_end), "midi-source-client");
  source.StartRead(read);

  // FIFO causal barrier: GetInfo() on the same channel guarantees Read() is parked.
  ASSERT_OK(source.client().sync()->GetInfo().status());

  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr).Disconnect();
  });

  read.done.Wait();
  EXPECT_STATUS(read.combined_status(), ZX_ERR_IO_NOT_PRESENT);

  // Subsequent Read() also fails immediately without blocking.
  auto after = source.client().sync()->Read();
  ASSERT_OK(after.status());
  ASSERT_TRUE(after->is_error());
  EXPECT_STATUS(after->error_value(), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UsbMidiFullTest, SourceStopWhileReadPending) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto source_end = OpenDevice("usb-midi-source-0");
  ASSERT_TRUE(source_end.is_valid());

  PendingCall read;
  AsyncMidiClient source(std::move(source_end), "midi-source-stop-client");
  source.StartRead(read);

  ASSERT_OK(source.client().sync()->GetInfo().status());

  StopDriverOnce();
  read.done.Wait();
  const zx_status_t status = read.combined_status();
  EXPECT_TRUE(status == ZX_ERR_CANCELED || status == ZX_ERR_PEER_CLOSED);

  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_GE(env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr).cancel_all_calls(), 1u);
    EXPECT_GE(env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr).cancel_all_calls(), 1u);
  });
}

TEST_F(UsbMidiFullTest, SourceParksOnStallAndRejectsOversizedTransfer) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto source_end = OpenDevice("usb-midi-source-0");
  ASSERT_TRUE(source_end.is_valid());

  PendingCall overrun_read;
  PendingCall stall_read;
  AsyncMidiClient source(std::move(source_end), "midi-source-err-client");

  // 1. Oversized transfer_size > max_packet_size must fail cleanly without OOB read.
  source.StartRead(overrun_read);
  ASSERT_OK(source.client().sync()->GetInfo().status());

  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr)
        .RequestComplete(ZX_OK, FakeFullMidiDevice::kMaxPacketSize + 100);
  });
  overrun_read.done.Wait();
  ASSERT_OK(overrun_read.fidl_status);
  EXPECT_STATUS(overrun_read.domain_status, ZX_ERR_IO_OVERRUN);

  // 2. Completing all in-flight IN requests with ZX_ERR_IO_REFUSED must park them
  //    without re-queuing and fail a pending Read().
  source.StartRead(stall_read);
  ASSERT_OK(source.client().sync()->GetInfo().status());

  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  size_t queue_calls_before = 0;
  driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
    queue_calls_before = ep.queue_calls();
    for (size_t i = 0; i < UsbMidiSource::kReadReqCount; ++i) {
      ep.RequestComplete(ZX_ERR_IO_REFUSED, 0);
    }
  });
  stall_read.done.Wait();
  ASSERT_OK(stall_read.fidl_status);
  EXPECT_STATUS(stall_read.domain_status, ZX_ERR_IO_REFUSED);

  driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
    EXPECT_EQ(ep.pending_request_count(), 0u);
    EXPECT_EQ(ep.queue_calls(), queue_calls_before);
  });
}

TEST_F(UsbMidiFullTest, SourceHaltedAcrossBatchesUnblocksPendingRead) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto source_end = OpenDevice("usb-midi-source-0");
  ASSERT_TRUE(source_end.is_valid());

  PendingCall read;
  AsyncMidiClient source(std::move(source_end), "midi-source-halt-batch");
  source.StartRead(read);
  ASSERT_OK(source.client().sync()->GetInfo().status());

  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  size_t queue_calls_before = 0;
  driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
    queue_calls_before = ep.queue_calls();
    // Halt all but one in-flight request, then finish the final request with a
    // trailing ZLP in a separate completion event.
    for (size_t i = 0; i < UsbMidiSource::kReadReqCount - 1; ++i) {
      ep.RequestComplete(ZX_ERR_IO_REFUSED, 0);
    }
    ep.RequestComplete(ZX_OK, 0);
  });

  read.done.Wait();
  ASSERT_OK(read.fidl_status);
  EXPECT_STATUS(read.domain_status, ZX_ERR_IO_REFUSED);

  driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
    EXPECT_EQ(ep.pending_request_count(), 0u);
    EXPECT_EQ(ep.queue_calls(), queue_calls_before);
  });
}

TEST_F(UsbMidiFullTest, SinkGetInfoAndReadUnsupported) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto sink = OpenDevice("usb-midi-sink-0");
  ASSERT_TRUE(sink.is_valid());

  auto info = fidl::WireCall(sink)->GetInfo();
  ASSERT_OK(info.status());
  EXPECT_TRUE(info->info.is_sink);
  EXPECT_FALSE(info->info.is_source);

  auto read = fidl::WireCall(sink)->Read();
  ASSERT_OK(read.status());
  ASSERT_TRUE(read->is_error());
  EXPECT_STATUS(read->error_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(UsbMidiFullTest, SinkWritesEncodedPacketsAndValidatesInput) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto sink = OpenDevice("usb-midi-sink-0");
  ASSERT_TRUE(sink.is_valid());

  // Empty write succeeds without queuing USB requests.
  {
    std::vector<uint8_t> empty;
    auto res = fidl::WireCall(sink)->Write(fidl::VectorView<uint8_t>::FromExternal(empty));
    ASSERT_OK(res.status());
    ASSERT_TRUE(res->is_ok());
    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
      EXPECT_EQ(env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr).pending_request_count(),
                0u);
    });
  }

  // Invalid status byte and truncated messages fail with ZX_ERR_INVALID_ARGS and do not queue
  // or leak requests.
  for (std::vector<uint8_t> invalid : std::vector<std::vector<uint8_t>>{
           {0x40},                    // Data byte, not a status byte
           {0x90, 0x3C},              // Truncated 3-byte Note On
           {0x90, 0x3C, 0x7F, 0x00},  // Valid message followed by invalid byte
       }) {
    auto res = fidl::WireCall(sink)->Write(fidl::VectorView<uint8_t>::FromExternal(invalid));
    ASSERT_OK(res.status());
    ASSERT_TRUE(res->is_error());
    EXPECT_STATUS(res->error_value(), ZX_ERR_INVALID_ARGS);
  }
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_EQ(env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr).pending_request_count(),
              0u);
  });

  // Multi-message write: Channel Voice, System Common, and System Real-Time messages.
  std::vector<uint8_t> multi = {
      0x90, 0x3C, 0x7F,  // 3-byte Note On (CIN 0x9)
      0xC0, 0x05,        // 2-byte Program Change (CIN 0xC)
      0xF1, 0x12,        // 2-byte MTC Quarter Frame (CIN 0x2)
      0xF2, 0x01, 0x02,  // 3-byte Song Position Pointer (CIN 0x3)
      0xF3, 0x07,        // 2-byte Song Select (CIN 0x2)
      0xF6,              // 1-byte Tune Request (CIN 0x5)
      0xF8,              // 1-byte Timing Clock (CIN 0xF)
  };
  auto res = fidl::WireCall(sink)->Write(fidl::VectorView<uint8_t>::FromExternal(multi));
  ASSERT_OK(res.status());
  ASSERT_TRUE(res->is_ok());

  const std::vector<std::vector<uint8_t>> expected_packets = {
      {0x09, 0x90, 0x3C, 0x7F}, {0x0C, 0xC0, 0x05, 0x00}, {0x02, 0xF1, 0x12, 0x00},
      {0x03, 0xF2, 0x01, 0x02}, {0x02, 0xF3, 0x07, 0x00}, {0x05, 0xF6, 0x00, 0x00},
      {0x0F, 0xF8, 0x00, 0x00},
  };
  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, expected_packets.size());
  driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr);
    for (const auto& expected : expected_packets) {
      zx::result<std::vector<uint8_t>> actual = ep.ReadPendingRequestData();
      ASSERT_OK(actual.status_value());
      EXPECT_EQ(*actual, expected);
      ep.RequestComplete(ZX_OK, expected.size());
    }
  });
}

TEST_F(UsbMidiFullTest, SinkBackpressureDrainsAcrossPoolWrapAround) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto sink_end = OpenDevice("usb-midi-sink-0");
  ASSERT_TRUE(sink_end.is_valid());

  constexpr size_t kFirstWriteMessages = UsbMidiSink::kWriteReqCount + 5;
  std::vector<uint8_t> payload1;
  payload1.reserve(kFirstWriteMessages * 3);
  for (size_t i = 0; i < kFirstWriteMessages; ++i) {
    payload1.push_back(0x90);
    payload1.push_back(static_cast<uint8_t>(i));
    payload1.push_back(0x7F);
  }
  std::vector<uint8_t> payload2 = {0xC0, 0x07};

  PendingCall write1;
  PendingCall write2;
  AsyncMidiClient sink(std::move(sink_end), "midi-sink-bp-client");
  sink.StartWrite(payload1, write1);
  // Queue a second happy-path Write behind the parked overflow write.
  sink.StartWrite(payload2, write2);
  ASSERT_OK(sink.client().sync()->GetInfo().status());

  // First 20 requests fill the pool; both Write() calls stay pending until requests complete.
  std::vector<std::vector<uint8_t>> captured;
  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kWriteReqCount);
  driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr);
    for (size_t i = 0; i < UsbMidiSink::kWriteReqCount; ++i) {
      zx::result<std::vector<uint8_t>> data = ep.ReadPendingRequestData();
      ASSERT_OK(data.status_value());
      captured.push_back(std::move(*data));
      ep.RequestComplete(ZX_OK, 4);
    }
  });
  // Draining queues the remaining 5 messages of write1 followed by write2's Program Change.
  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, 6);
  driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr);
    for (size_t i = 0; i < 6; ++i) {
      zx::result<std::vector<uint8_t>> data = ep.ReadPendingRequestData();
      ASSERT_OK(data.status_value());
      captured.push_back(std::move(*data));
      ep.RequestComplete(ZX_OK, 4);
    }
  });

  write1.done.Wait();
  write2.done.Wait();
  ASSERT_OK(write1.fidl_status);
  EXPECT_OK(write1.domain_status);
  ASSERT_OK(write2.fidl_status);
  EXPECT_OK(write2.domain_status);
  ASSERT_EQ(captured.size(), kFirstWriteMessages + 1);
  for (size_t i = 0; i < kFirstWriteMessages; ++i) {
    EXPECT_EQ(captured[i], (std::vector<uint8_t>{0x09, 0x90, static_cast<uint8_t>(i), 0x7F}));
  }
  EXPECT_EQ(captured[kFirstWriteMessages], (std::vector<uint8_t>{0x0C, 0xC0, 0x07, 0x00}));
}

TEST_F(UsbMidiFullTest, SinkCapsPendingWritesWithShouldWait) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto sink_end = OpenDevice("usb-midi-sink-0");
  ASSERT_TRUE(sink_end.is_valid());

  // Declare payloads and PendingCall state before AsyncMidiClient so its destructor shuts down
  // callbacks before these locals are destroyed on early ASSERT exit.
  std::vector<uint8_t> overflow_payload(UsbMidiSink::kWriteReqCount + 1, 0xF8);
  std::vector<uint8_t> single_payload = {0xF8};
  std::array<PendingCall, UsbMidiSink::kMaxPendingWrites> queued;
  AsyncMidiClient sink(std::move(sink_end), "midi-sink-cap-client");
  // First write fills the USB pool (20) and parks 1 overflow entry in pending_writes_.
  sink.StartWrite(overflow_payload, queued[0]);
  for (size_t i = 1; i < queued.size(); ++i) {
    sink.StartWrite(single_payload, queued[i]);
  }
  ASSERT_OK(sink.client().sync()->GetInfo().status());

  // The (kMaxPendingWrites + 1)th write must be rejected with ZX_ERR_SHOULD_WAIT without
  // disturbing the already-queued writes.
  auto rejected =
      sink.client().sync()->Write(fidl::VectorView<uint8_t>::FromExternal(single_payload));
  ASSERT_OK(rejected.status());
  ASSERT_TRUE(rejected->is_error());
  EXPECT_STATUS(rejected->error_value(), ZX_ERR_SHOULD_WAIT);

  // Completing the initial 20 USB requests drains all kMaxPendingWrites queued entries (1 + 19).
  CompleteAllPending(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kWriteReqCount, ZX_OK, 4);
  CompleteAllPending(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kMaxPendingWrites, ZX_OK, 4);
  for (auto& call : queued) {
    call.done.Wait();
    ASSERT_OK(call.fidl_status);
    EXPECT_OK(call.domain_status);
  }

  // Once drained, writes succeed again.
  auto after = sink.client().sync()->Write(fidl::VectorView<uint8_t>::FromExternal(single_payload));
  ASSERT_OK(after.status());
  ASSERT_TRUE(after->is_ok());
  CompleteAllPending(FakeFullMidiDevice::kOutEpAddr, 1, ZX_OK, 4);
}

TEST_F(UsbMidiFullTest, SourceCapsPendingReadsWithShouldWait) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto source_end = OpenDevice("usb-midi-source-0");
  ASSERT_TRUE(source_end.is_valid());

  std::array<PendingCall, UsbMidiSource::kMaxPendingReads> parked;
  PendingCall extra;
  AsyncMidiClient source(std::move(source_end), "midi-source-cap-client");
  for (auto& call : parked) {
    source.StartRead(call);
  }
  ASSERT_OK(source.client().sync()->GetInfo().status());

  // The (kMaxPendingReads + 1)th concurrent Read() fails immediately with ZX_ERR_SHOULD_WAIT.
  auto rejected = source.client().sync()->Read();
  ASSERT_OK(rejected.status());
  ASSERT_TRUE(rejected->is_error());
  EXPECT_STATUS(rejected->error_value(), ZX_ERR_SHOULD_WAIT);

  // Completing one IN packet drains the oldest parked Read(), freeing a slot for another Read().
  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr)
        .RequestComplete(ZX_OK, std::vector<uint8_t>{0x09, 0x90, 0x3C, 0x7F});
  });
  parked[0].done.Wait();
  ASSERT_OK(parked[0].fidl_status);
  EXPECT_OK(parked[0].domain_status);
  EXPECT_EQ(parked[0].event, (std::vector<uint8_t>{0x90, 0x3C, 0x7F}));

  // Queue one more Read() into the freed slot, then satisfy all remaining kMaxPendingReads reads.
  source.StartRead(extra);
  ASSERT_OK(source.client().sync()->GetInfo().status());
  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
    for (size_t i = 0; i < UsbMidiSource::kMaxPendingReads; ++i) {
      ep.RequestComplete(ZX_OK, std::vector<uint8_t>{0x0F, 0xF8, 0x00, 0x00});
    }
  });
  for (size_t i = 1; i < parked.size(); ++i) {
    parked[i].done.Wait();
    ASSERT_OK(parked[i].fidl_status);
    EXPECT_OK(parked[i].domain_status);
    EXPECT_EQ(parked[i].event, (std::vector<uint8_t>{0xF8}));
  }
  extra.done.Wait();
  ASSERT_OK(extra.fidl_status);
  EXPECT_OK(extra.domain_status);
  EXPECT_EQ(extra.event, (std::vector<uint8_t>{0xF8}));
}

TEST_F(UsbMidiFullTest, SinkFailsPendingWritesOnEndpointError) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> ctrl;
  auto sink_end = OpenDevice("usb-midi-sink-0", &ctrl);
  ASSERT_TRUE(sink_end.is_valid());
  ASSERT_NO_FATAL_FAILURE(
      ExpectSinkHaltsOnError(std::move(sink_end), ZX_ERR_IO_REFUSED, "midi-sink-halt-client"));

  // Reopening the session clears the halted state.
  auto session2 = ReopenDevice(ctrl);
  ASSERT_TRUE(session2.is_valid());
  std::vector<uint8_t> one = {0xF8};
  auto res = fidl::WireCall(session2)->Write(fidl::VectorView<uint8_t>::FromExternal(one));
  ASSERT_OK(res.status());
  ASSERT_TRUE(res->is_ok());

  CompleteAllPending(FakeFullMidiDevice::kOutEpAddr, 1, ZX_OK, 4);
}

TEST_F(UsbMidiFullTest, SinkDisconnectUnblocksPendingWrite) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto sink_end = OpenDevice("usb-midi-sink-0");
  ASSERT_TRUE(sink_end.is_valid());

  // 21 messages: 20 fill the endpoint, 1 parks the Write() completer.
  std::vector<uint8_t> payload(UsbMidiSink::kWriteReqCount + 1, 0xF8);
  PendingCall write;
  AsyncMidiClient sink(std::move(sink_end), "midi-sink-disc-client");
  sink.StartWrite(payload, write);

  ASSERT_OK(sink.client().sync()->GetInfo().status());

  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kWriteReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr).Disconnect();
  });

  write.done.Wait();
  EXPECT_STATUS(write.combined_status(), ZX_ERR_IO_NOT_PRESENT);

  // Subsequent Write() fails immediately.
  std::vector<uint8_t> one = {0xF8};
  auto after = sink.client().sync()->Write(fidl::VectorView<uint8_t>::FromExternal(one));
  ASSERT_OK(after.status());
  ASSERT_TRUE(after->is_error());
  EXPECT_STATUS(after->error_value(), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UsbMidiFullTest, SinkStopWhileWritePending) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto sink_end = OpenDevice("usb-midi-sink-0");
  ASSERT_TRUE(sink_end.is_valid());

  std::vector<uint8_t> payload(UsbMidiSink::kWriteReqCount + 1, 0xF8);
  PendingCall write;
  AsyncMidiClient sink(std::move(sink_end), "midi-sink-stop-client");
  sink.StartWrite(payload, write);

  ASSERT_OK(sink.client().sync()->GetInfo().status());
  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kWriteReqCount);

  StopDriverOnce();
  write.done.Wait();
  const zx_status_t status = write.combined_status();
  EXPECT_TRUE(status == ZX_ERR_CANCELED || status == ZX_ERR_PEER_CLOSED);
}

TEST_F(UsbMidiFullTest, StopSucceedsWhenCancelAllFails) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto sink = OpenDevice("usb-midi-sink-0");
  auto source = OpenDevice("usb-midi-source-0");
  ASSERT_TRUE(sink.is_valid());
  ASSERT_TRUE(source.is_valid());

  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr)
        .SetCancelAllError(ZX_ERR_IO_NOT_PRESENT);
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr)
        .SetCancelAllError(ZX_ERR_IO_NOT_PRESENT);
  });

  StopDriverOnce();
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_GE(env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr).cancel_all_calls(), 1u);
    EXPECT_GE(env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr).cancel_all_calls(), 1u);
  });
}

TEST_F(UsbMidiFullTest, RegisterVmosFailureRollsBackCleanly) {
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.ExpectConnectToEndpoint(FakeFullMidiDevice::kOutEpAddr);
    env.fake_dev.ExpectConnectToEndpoint(FakeFullMidiDevice::kInEpAddr);
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr).SetMaxRegisterVmos(2);
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr).SetMaxRegisterVmos(2);
  });
  ASSERT_OK(driver_test_.StartDriver());

  driver_test_.RunInNodeContext(
      [](fdf_testing::TestNode& node) { EXPECT_EQ(node.children().size(), 0u); });
}

TEST_F(UsbMidiFullTest, SourceHaltsOnPermanentHciErrorsWithoutSpinning) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> ctrl;
  auto source_end = OpenDevice("usb-midi-source-0", &ctrl);
  ASSERT_TRUE(source_end.is_valid());

  for (zx_status_t err : {ZX_ERR_INTERNAL, ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_SUPPORTED}) {
    if (!source_end.is_valid()) {
      source_end = ReopenDevice(ctrl);
      ASSERT_TRUE(source_end.is_valid());
      driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
        EXPECT_TRUE(env.fake_dev.reset_endpoint_calls().empty());
        EXPECT_TRUE(env.fake_dev.control_transfer_calls().empty());
      });
    }
    ASSERT_NO_FATAL_FAILURE(
        ExpectSourceHaltsOnError(std::move(source_end), err, "midi-source-perm-err"));
  }

  // Reopening after the final non-stall error must also skip ResetEndpoint and ControlTransfer.
  auto final_session = ReopenDevice(ctrl);
  ASSERT_TRUE(final_session.is_valid());
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_TRUE(env.fake_dev.reset_endpoint_calls().empty());
    EXPECT_TRUE(env.fake_dev.control_transfer_calls().empty());
  });
}

TEST_F(UsbMidiFullTest, SinkHaltsOnPermanentHciErrors) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto sink_end = OpenDevice("usb-midi-sink-0");
  ASSERT_TRUE(sink_end.is_valid());
  ASSERT_NO_FATAL_FAILURE(
      ExpectSinkHaltsOnError(std::move(sink_end), ZX_ERR_INTERNAL, "midi-sink-perm-err"));
}

TEST_F(UsbMidiFullTest, SourceDisconnectTransferCompletionIsSticky) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> ctrl;
  auto source_end = OpenDevice("usb-midi-source-0", &ctrl);
  ASSERT_TRUE(source_end.is_valid());
  ASSERT_NO_FATAL_FAILURE(ExpectSourceHaltsOnError(std::move(source_end), ZX_ERR_IO_NOT_PRESENT,
                                                   "midi-source-not-present"));

  // Reopening after ZX_ERR_IO_NOT_PRESENT keeps the disconnected state sticky.
  auto session2 = ReopenDevice(ctrl);
  ASSERT_TRUE(session2.is_valid());
  auto after = fidl::WireCall(session2)->Read();
  ASSERT_OK(after.status());
  ASSERT_TRUE(after->is_error());
  EXPECT_STATUS(after->error_value(), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UsbMidiFullTest, SinkDisconnectTransferCompletionIsSticky) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> ctrl;
  auto sink_end = OpenDevice("usb-midi-sink-0", &ctrl);
  ASSERT_TRUE(sink_end.is_valid());
  ASSERT_NO_FATAL_FAILURE(
      ExpectSinkHaltsOnError(std::move(sink_end), ZX_ERR_IO_NOT_PRESENT, "midi-sink-not-present"));

  // Reopening after ZX_ERR_IO_NOT_PRESENT keeps the disconnected state sticky.
  auto session2 = ReopenDevice(ctrl);
  ASSERT_TRUE(session2.is_valid());
  std::vector<uint8_t> one = {0xF8};
  auto after = fidl::WireCall(session2)->Write(fidl::VectorView<uint8_t>::FromExternal(one));
  ASSERT_OK(after.status());
  ASSERT_TRUE(after->is_error());
  EXPECT_STATUS(after->error_value(), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UsbMidiFullTest, SinkIgnoresStalePriorSessionWriteError) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> ctrl;
  auto session1 = OpenDevice("usb-midi-sink-0", &ctrl);
  ASSERT_TRUE(session1.is_valid());

  // 1. Fill the OUT request pool in session 1 and leave all requests in flight across reopen.
  std::vector<uint8_t> fill(UsbMidiSink::kWriteReqCount, 0xF8);
  auto res1 = fidl::WireCall(session1)->Write(fidl::VectorView<uint8_t>::FromExternal(fill));
  ASSERT_OK(res1.status());
  ASSERT_TRUE(res1->is_ok());
  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kWriteReqCount);

  session1.reset();
  auto session2 = ReopenDevice(ctrl);
  ASSERT_TRUE(session2.is_valid());

  // Complete all stale session-1 requests with a non-stall error (ZX_ERR_CANCELED); session 2
  // must ignore them and remain healthy.
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr);
    for (size_t i = 0; i < UsbMidiSink::kWriteReqCount; ++i) {
      ep.RequestComplete(ZX_ERR_CANCELED, 0);
    }
  });

  // Sending kWriteReqCount messages in session 2 cannot finish until every stale session-1
  // completion has been processed and returned to the pool.
  std::vector<uint8_t> fresh = {0x90, 0x40, 0x7F};
  fresh.insert(fresh.end(), UsbMidiSink::kWriteReqCount - 1, 0xF8);
  auto res2 = fidl::WireCall(session2)->Write(fidl::VectorView<uint8_t>::FromExternal(fresh));
  ASSERT_OK(res2.status());
  ASSERT_TRUE(res2->is_ok());

  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kWriteReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr);
    zx::result<std::vector<uint8_t>> first = ep.ReadPendingRequestData();
    ASSERT_OK(first.status_value());
    EXPECT_EQ(*first, (std::vector<uint8_t>{0x09, 0x90, 0x40, 0x7F}));
    // 2. Stall request 1 in session 2 while leaving the remaining 19 requests in flight.
    ep.RequestComplete(ZX_ERR_IO_REFUSED, 0);
  });

  // Wait until session 2 observes the stall, then close and reopen to trigger stall recovery.
  while (true) {
    std::optional<zx_status_t> halted;
    driver_test_.RunInDriverContext([&](UsbAudioDevice& dev) {
      ASSERT_EQ(dev.midi_sinks().size(), 1u);
      halted = dev.midi_sinks()[0]->halted_status();
    });
    if (halted == ZX_ERR_IO_REFUSED) {
      break;
    }
    std::this_thread::yield();
  }

  session2.reset();
  auto session3 = ReopenDevice(ctrl);
  ASSERT_TRUE(session3.is_valid());

  // Complete the remaining 19 pre-reset requests with ZX_ERR_IO_REFUSED; because OpenSession
  // already reset the endpoint and sent CLEAR_FEATURE(ENDPOINT_HALT), session 3 ignores them.
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_EQ(env.fake_dev.reset_endpoint_calls(),
              (std::vector<uint8_t>{FakeFullMidiDevice::kOutEpAddr}));
    auto ctrl_calls = env.fake_dev.control_transfer_calls();
    ASSERT_EQ(ctrl_calls.size(), 1u);
    ExpectClearEndpointHalt(ctrl_calls[0], FakeFullMidiDevice::kOutEpAddr);

    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr);
    for (size_t i = 0; i < UsbMidiSink::kWriteReqCount - 1; ++i) {
      ep.RequestComplete(ZX_ERR_IO_REFUSED, 0);
    }
  });

  std::vector<uint8_t> recovered(UsbMidiSink::kWriteReqCount, 0xF8);
  auto res3 = fidl::WireCall(session3)->Write(fidl::VectorView<uint8_t>::FromExternal(recovered));
  ASSERT_OK(res3.status());
  ASSERT_TRUE(res3->is_ok());

  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kWriteReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr);
    for (size_t i = 0; i < UsbMidiSink::kWriteReqCount; ++i) {
      ep.RequestComplete(ZX_OK, 4);
    }
  });
}

TEST_F(UsbMidiFullTest, SinkMarksClosedAndUnresetStallForRecovery) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> ctrl;
  auto session1 = OpenDevice("usb-midi-sink-0", &ctrl);
  ASSERT_TRUE(session1.is_valid());

  // 1. Queue one OUT request in session 1 and close the session before it completes.
  std::vector<uint8_t> one = {0xF8};
  auto res1 = fidl::WireCall(session1)->Write(fidl::VectorView<uint8_t>::FromExternal(one));
  ASSERT_OK(res1.status());
  ASSERT_TRUE(res1->is_ok());
  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, 1);

  session1.reset();
  while (true) {
    bool has_session = true;
    driver_test_.RunInDriverContext([&](UsbAudioDevice& dev) {
      ASSERT_EQ(dev.midi_sinks().size(), 1u);
      has_session = dev.midi_sinks()[0]->has_session();
    });
    if (!has_session) {
      break;
    }
    std::this_thread::yield();
  }

  // Complete the closed-session OUT request with ZX_ERR_IO_REFUSED; UsbMidiSink must still record
  // the hardware STALL so the next OpenSession resets the endpoint.
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr)
        .RequestComplete(ZX_ERR_IO_REFUSED, 0);
  });
  while (true) {
    std::optional<zx_status_t> halted;
    driver_test_.RunInDriverContext([&](UsbAudioDevice& dev) {
      ASSERT_EQ(dev.midi_sinks().size(), 1u);
      halted = dev.midi_sinks()[0]->halted_status();
    });
    if (halted == ZX_ERR_IO_REFUSED) {
      break;
    }
    std::this_thread::yield();
  }

  auto session2 = ReopenDevice(ctrl);
  ASSERT_TRUE(session2.is_valid());
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_EQ(env.fake_dev.reset_endpoint_calls(),
              (std::vector<uint8_t>{FakeFullMidiDevice::kOutEpAddr}));
    auto ctrl_calls = env.fake_dev.control_transfer_calls();
    ASSERT_EQ(ctrl_calls.size(), 1u);
    ExpectClearEndpointHalt(ctrl_calls[0], FakeFullMidiDevice::kOutEpAddr);
  });

  // 2. Queue an OUT request in session 2, close and reopen session 3 while the endpoint is still
  // active (no reset performed), then complete that stale session-2 request with ZX_ERR_IO_REFUSED.
  // Because no reset ran, the unreset STALL must halt session 3 and trigger recovery on session 4.
  auto res2 = fidl::WireCall(session2)->Write(fidl::VectorView<uint8_t>::FromExternal(one));
  ASSERT_OK(res2.status());
  ASSERT_TRUE(res2->is_ok());
  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, 1);

  session2.reset();
  auto session3 = ReopenDevice(ctrl);
  ASSERT_TRUE(session3.is_valid());
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_EQ(env.fake_dev.reset_endpoint_calls().size(), 1u);
    EXPECT_EQ(env.fake_dev.control_transfer_calls().size(), 1u);
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr)
        .RequestComplete(ZX_ERR_IO_REFUSED, 0);
  });
  while (true) {
    std::optional<zx_status_t> halted;
    driver_test_.RunInDriverContext([&](UsbAudioDevice& dev) {
      ASSERT_EQ(dev.midi_sinks().size(), 1u);
      halted = dev.midi_sinks()[0]->halted_status();
    });
    if (halted == ZX_ERR_IO_REFUSED) {
      break;
    }
    std::this_thread::yield();
  }

  auto res3 = fidl::WireCall(session3)->Write(fidl::VectorView<uint8_t>::FromExternal(one));
  ASSERT_OK(res3.status());
  ASSERT_TRUE(res3->is_error());
  EXPECT_STATUS(res3->error_value(), ZX_ERR_IO_REFUSED);

  session3.reset();
  auto session4 = ReopenDevice(ctrl);
  ASSERT_TRUE(session4.is_valid());
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_EQ(
        env.fake_dev.reset_endpoint_calls(),
        (std::vector<uint8_t>{FakeFullMidiDevice::kOutEpAddr, FakeFullMidiDevice::kOutEpAddr}));
    auto ctrl_calls = env.fake_dev.control_transfer_calls();
    ASSERT_EQ(ctrl_calls.size(), 2u);
    ExpectClearEndpointHalt(ctrl_calls[1], FakeFullMidiDevice::kOutEpAddr);
  });

  auto res4 = fidl::WireCall(session4)->Write(fidl::VectorView<uint8_t>::FromExternal(one));
  ASSERT_OK(res4.status());
  ASSERT_TRUE(res4->is_ok());
  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, 1);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr).RequestComplete(ZX_OK, 4);
  });
}

TEST_F(UsbMidiFullTest, StallRecoveryResetsEndpointOnSessionReopen) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> sink_ctrl;
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> source_ctrl;
  auto sink1_end = OpenDevice("usb-midi-sink-0", &sink_ctrl);
  auto source1_end = OpenDevice("usb-midi-source-0", &source_ctrl);
  ASSERT_TRUE(sink1_end.is_valid());
  ASSERT_TRUE(source1_end.is_valid());

  // Stall both endpoints while a Write and a Read are parked, using their completions as
  // causal barriers proving both devices entered the halted state.
  {
    std::vector<uint8_t> sink_payload(UsbMidiSink::kWriteReqCount + 1, 0xF8);
    PendingCall write1;
    PendingCall read1;
    AsyncMidiClient sink1(std::move(sink1_end), "midi-sink-stall1");
    AsyncMidiClient source1(std::move(source1_end), "midi-source-stall1");
    sink1.StartWrite(sink_payload, write1);
    source1.StartRead(read1);
    ASSERT_OK(sink1.client().sync()->GetInfo().status());
    ASSERT_OK(source1.client().sync()->GetInfo().status());

    WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kWriteReqCount);
    WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
      auto& out_ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr);
      auto& in_ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
      for (size_t i = 0; i < UsbMidiSink::kWriteReqCount; ++i) {
        out_ep.RequestComplete(ZX_ERR_IO_REFUSED, 0);
      }
      for (size_t i = 0; i < UsbMidiSource::kReadReqCount; ++i) {
        in_ep.RequestComplete(ZX_ERR_IO_REFUSED, 0);
      }
    });

    write1.done.Wait();
    read1.done.Wait();
    ASSERT_OK(write1.fidl_status);
    EXPECT_STATUS(write1.domain_status, ZX_ERR_IO_REFUSED);
    ASSERT_OK(read1.fidl_status);
    EXPECT_STATUS(read1.domain_status, ZX_ERR_IO_REFUSED);
  }

  // Reopening clears both hardware stalls via FIDL ResetEndpoint + CLEAR_FEATURE(ENDPOINT_HALT).
  auto sink2_end = ReopenDevice(sink_ctrl);
  auto source2_end = ReopenDevice(source_ctrl);
  ASSERT_TRUE(sink2_end.is_valid());
  ASSERT_TRUE(source2_end.is_valid());

  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_EQ(
        env.fake_dev.reset_endpoint_calls(),
        (std::vector<uint8_t>{FakeFullMidiDevice::kOutEpAddr, FakeFullMidiDevice::kInEpAddr}));
    auto ctrl_calls = env.fake_dev.control_transfer_calls();
    ASSERT_EQ(ctrl_calls.size(), 2u);
    ExpectClearEndpointHalt(ctrl_calls[0], FakeFullMidiDevice::kOutEpAddr);
    ExpectClearEndpointHalt(ctrl_calls[1], FakeFullMidiDevice::kInEpAddr);
  });

  // Stall sink again and fail ResetEndpoint; reopened session must stay halted.
  {
    std::vector<uint8_t> sink_payload(UsbMidiSink::kWriteReqCount + 1, 0xF8);
    PendingCall write2;
    AsyncMidiClient sink2(std::move(sink2_end), "midi-sink-stall2");
    sink2.StartWrite(sink_payload, write2);
    ASSERT_OK(sink2.client().sync()->GetInfo().status());

    WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, UsbMidiSink::kWriteReqCount);
    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
      env.fake_dev.SetResetEndpointStatus(ZX_ERR_IO);
      auto& out_ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr);
      for (size_t i = 0; i < UsbMidiSink::kWriteReqCount; ++i) {
        out_ep.RequestComplete(ZX_ERR_IO_REFUSED, 0);
      }
    });

    write2.done.Wait();
    ASSERT_OK(write2.fidl_status);
    EXPECT_STATUS(write2.domain_status, ZX_ERR_IO_REFUSED);
  }

  auto sink3 = ReopenDevice(sink_ctrl);
  ASSERT_TRUE(sink3.is_valid());
  std::vector<uint8_t> one = {0xF8};
  auto sink3_err = fidl::WireCall(sink3)->Write(fidl::VectorView<uint8_t>::FromExternal(one));
  ASSERT_OK(sink3_err.status());
  ASSERT_TRUE(sink3_err->is_error());
  EXPECT_STATUS(sink3_err->error_value(), ZX_ERR_IO_REFUSED);

  // Allow ResetEndpoint to succeed while failing CLEAR_FEATURE(ENDPOINT_HALT); session must stay
  // halted until the device-side control transfer succeeds.
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.SetResetEndpointStatus(ZX_OK);
    env.fake_dev.SetControlTransferStatus(ZX_ERR_IO);
  });
  sink3.reset();
  auto sink4 = ReopenDevice(sink_ctrl);
  ASSERT_TRUE(sink4.is_valid());
  auto sink4_err = fidl::WireCall(sink4)->Write(fidl::VectorView<uint8_t>::FromExternal(one));
  ASSERT_OK(sink4_err.status());
  ASSERT_TRUE(sink4_err->is_error());
  EXPECT_STATUS(sink4_err->error_value(), ZX_ERR_IO_REFUSED);

  // On retry, ResetEndpoint may return ZX_ERR_INVALID_ARGS (already un-stalled on the HCI); once
  // CLEAR_FEATURE(ENDPOINT_HALT) succeeds, the sink recovers.
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.SetResetEndpointStatus(ZX_ERR_INVALID_ARGS);
    env.fake_dev.SetControlTransferStatus(ZX_OK);
  });
  sink4.reset();
  auto sink5 = ReopenDevice(sink_ctrl);
  ASSERT_TRUE(sink5.is_valid());
  auto sink5_ok = fidl::WireCall(sink5)->Write(fidl::VectorView<uint8_t>::FromExternal(one));
  ASSERT_OK(sink5_ok.status());
  ASSERT_TRUE(sink5_ok->is_ok());
  WaitForPendingRequests(FakeFullMidiDevice::kOutEpAddr, 1);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kOutEpAddr).RequestComplete(ZX_OK, 4);
  });
}

TEST_F(UsbMidiFullTest, SourceReportsSingleRequestErrorAndPreservesLiveSessionReads) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> ctrl;
  auto session1_end = OpenDevice("usb-midi-source-0", &ctrl);
  ASSERT_TRUE(session1_end.is_valid());

  // 1. Complete only 1 of 20 IN requests with a single-request error (ZX_ERR_INTERNAL), leaving
  // 19 requests queued. Both the parked Read() and a subsequent Read() must return immediately
  // without waiting for the remaining 19 requests to drain.
  {
    PendingCall read1;
    AsyncMidiClient session1(std::move(session1_end), "midi-source-single-err");
    session1.StartRead(read1);
    ASSERT_OK(session1.client().sync()->GetInfo().status());

    WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
    size_t queue_calls_before = 0;
    driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
      auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
      queue_calls_before = ep.queue_calls();
      ep.RequestComplete(ZX_ERR_INTERNAL, 0);
    });

    read1.done.Wait();
    ASSERT_OK(read1.fidl_status);
    EXPECT_STATUS(read1.domain_status, ZX_ERR_INTERNAL);

    auto read2 = session1.client().sync()->Read();
    ASSERT_OK(read2.status());
    ASSERT_TRUE(read2->is_error());
    EXPECT_STATUS(read2->error_value(), ZX_ERR_INTERNAL);

    driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeFullMidiDevice>& env) {
      auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
      EXPECT_EQ(ep.pending_request_count(), UsbMidiSource::kReadReqCount - 1);
      EXPECT_EQ(ep.queue_calls(), queue_calls_before);
    });
  }

  // 2. Reopen session 2 without hardware stall reset; 19 prior requests remain active on the
  // endpoint and OpenSession re-queues the 1 free request back to 20.
  auto session2_end = ReopenDevice(ctrl);
  ASSERT_TRUE(session2_end.is_valid());
  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_TRUE(env.fake_dev.reset_endpoint_calls().empty());
    EXPECT_TRUE(env.fake_dev.control_transfer_calls().empty());
  });

  // Valid ZX_OK MIDI completions from the 19 still-active IN requests must be delivered to
  // session 2.
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
    ep.RequestComplete(ZX_OK, std::vector<uint8_t>{0x09, 0x90, 0x48, 0x7F});
    // A matching stale ZX_ERR_INTERNAL from a sibling prior-session request is ignored.
    ep.RequestComplete(ZX_ERR_INTERNAL, 0);
    ep.RequestComplete(ZX_OK, std::vector<uint8_t>{0x09, 0x90, 0x4C, 0x7F});
  });

  auto ok1 = fidl::WireCall(session2_end)->Read();
  ASSERT_OK(ok1.status());
  ASSERT_TRUE(ok1->is_ok());
  EXPECT_EQ((std::vector<uint8_t>(ok1->value()->event.begin(), ok1->value()->event.end())),
            (std::vector<uint8_t>{0x90, 0x48, 0x7F}));

  auto ok2 = fidl::WireCall(session2_end)->Read();
  ASSERT_OK(ok2.status());
  ASSERT_TRUE(ok2->is_ok());
  EXPECT_EQ((std::vector<uint8_t>(ok2->value()->event.begin(), ok2->value()->event.end())),
            (std::vector<uint8_t>{0x90, 0x4C, 0x7F}));

  // 3. A distinct hardware STALL (ZX_ERR_IO_REFUSED) on one of the remaining active requests
  // must halt session 2 and trigger stall recovery on session 3.
  {
    PendingCall read_stall;
    AsyncMidiClient session2(std::move(session2_end), "midi-source-new-stall");
    session2.StartRead(read_stall);
    ASSERT_OK(session2.client().sync()->GetInfo().status());

    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
      env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr)
          .RequestComplete(ZX_ERR_IO_REFUSED, 0);
    });
    read_stall.done.Wait();
    ASSERT_OK(read_stall.fidl_status);
    EXPECT_STATUS(read_stall.domain_status, ZX_ERR_IO_REFUSED);
  }

  auto session3 = ReopenDevice(ctrl);
  ASSERT_TRUE(session3.is_valid());
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_EQ(env.fake_dev.reset_endpoint_calls(),
              (std::vector<uint8_t>{FakeFullMidiDevice::kInEpAddr}));
    auto ctrl_calls = env.fake_dev.control_transfer_calls();
    ASSERT_EQ(ctrl_calls.size(), 1u);
    ExpectClearEndpointHalt(ctrl_calls[0], FakeFullMidiDevice::kInEpAddr);
  });
}

TEST_F(UsbMidiFullTest, SourceReopenIgnoresStaleHaltedCompletionsAfterReset) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  fidl::ClientEnd<fuchsia_hardware_midi::Controller> ctrl;
  auto session1_end = OpenDevice("usb-midi-source-0", &ctrl);
  ASSERT_TRUE(session1_end.is_valid());

  // Complete 1 of 20 IN requests with ZX_ERR_IO_REFUSED while a Read() is parked. The parked
  // Read() failing with ZX_ERR_IO_REFUSED causally proves UsbMidiSource entered kHalted and
  // parked the failed request without re-queuing, leaving 19 pre-reset IN requests in flight.
  {
    PendingCall pre_read;
    AsyncMidiClient session1(std::move(session1_end), "midi-source-stale-reset");
    session1.StartRead(pre_read);
    ASSERT_OK(session1.client().sync()->GetInfo().status());

    WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
      env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr)
          .RequestComplete(ZX_ERR_IO_REFUSED, 0);
    });
    pre_read.done.Wait();
    ASSERT_OK(pre_read.fidl_status);
    EXPECT_STATUS(pre_read.domain_status, ZX_ERR_IO_REFUSED);
  }

  // Reopen session while 19 pre-reset IN requests are still in flight.
  auto session2 = ReopenDevice(ctrl);
  ASSERT_TRUE(session2.is_valid());

  // OpenSession must call ResetEndpoint + CLEAR_FEATURE(ENDPOINT_HALT) and re-queue the 1 free
  // request (19 -> 20).
  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    EXPECT_EQ(env.fake_dev.reset_endpoint_calls(),
              (std::vector<uint8_t>{FakeFullMidiDevice::kInEpAddr}));
    auto ctrl_calls = env.fake_dev.control_transfer_calls();
    ASSERT_EQ(ctrl_calls.size(), 1u);
    ExpectClearEndpointHalt(ctrl_calls[0], FakeFullMidiDevice::kInEpAddr);
    auto& ep = env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr);
    // Complete the 19 remaining pre-reset requests with ZX_ERR_IO_REFUSED; session 2 must ignore
    // them, re-queue all 19 back to 20, and deliver fresh MIDI data from the new requests.
    for (size_t i = 0; i < UsbMidiSource::kReadReqCount - 1; ++i) {
      ep.RequestComplete(ZX_ERR_IO_REFUSED, 0);
    }
  });

  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr)
        .RequestComplete(ZX_OK, std::vector<uint8_t>{0x09, 0x90, 0x60, 0x7F});
  });

  ASSERT_NO_FATAL_FAILURE(ExpectReadEvent(session2, {0x90, 0x60, 0x7F}));
}

TEST_F(UsbMidiFullTest, SourceDecodesPackedMultiEventAndSysExTransfers) {
  ASSERT_NO_FATAL_FAILURE(StartWithBothEndpoints());
  auto source_end = OpenDevice("usb-midi-source-0");
  ASSERT_TRUE(source_end.is_valid());

  // 1. One 12-byte bulk IN transfer carrying three packed 4-byte Note-On events.
  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr)
        .RequestComplete(ZX_OK, std::vector<uint8_t>{
                                    0x09,
                                    0x90,
                                    0x3C,
                                    0x7F,  // Event 1
                                    0x09,
                                    0x90,
                                    0x40,
                                    0x7F,  // Event 2
                                    0x09,
                                    0x90,
                                    0x43,
                                    0x7F,  // Event 3
                                });
  });

  // 2. SysEx start (0x4), data-only continuation (0x4), and 2-byte end (0x6) in one transfer.
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr)
        .RequestComplete(ZX_OK, std::vector<uint8_t>{
                                    0x04,
                                    0xF0,
                                    0x7E,
                                    0x7F,  // SysEx start
                                    0x04,
                                    0x06,
                                    0x01,
                                    0x02,  // SysEx continuation (data byte 0x06)
                                    0x06,
                                    0x03,
                                    0xF7,
                                    0x00,  // SysEx ends with 2 bytes
                                });
  });

  const std::vector<std::vector<uint8_t>> expected_events = {
      {0x90, 0x3C, 0x7F}, {0x90, 0x40, 0x7F}, {0x90, 0x43, 0x7F},
      {0xF0, 0x7E, 0x7F}, {0x06, 0x01, 0x02}, {0x03, 0xF7},
  };
  for (const auto& expected : expected_events) {
    auto res = fidl::WireCall(source_end)->Read();
    ASSERT_OK(res.status());
    ASSERT_TRUE(res->is_ok());
    const std::vector<uint8_t> actual(res->value()->event.begin(), res->value()->event.end());
    EXPECT_EQ(actual, expected);
  }

  // 3. Packed 8-byte transfer arriving while one Read() is already parked serves the
  //    parked reader first and buffers the remaining packet for the next Read().
  PendingCall parked_read;
  AsyncMidiClient source(std::move(source_end), "midi-source-packed-parked");
  source.StartRead(parked_read);
  ASSERT_OK(source.client().sync()->GetInfo().status());

  WaitForPendingRequests(FakeFullMidiDevice::kInEpAddr, UsbMidiSource::kReadReqCount);
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeFullMidiDevice>& env) {
    env.fake_dev.fake_endpoint(FakeFullMidiDevice::kInEpAddr)
        .RequestComplete(ZX_OK, std::vector<uint8_t>{
                                    0x05,
                                    0xF6,
                                    0x00,
                                    0x00,  // Single-byte Tune Request
                                    0x07,
                                    0x01,
                                    0x02,
                                    0xF7,  // SysEx ends with 3 bytes
                                });
  });

  parked_read.done.Wait();
  ASSERT_OK(parked_read.fidl_status);
  EXPECT_OK(parked_read.domain_status);
  EXPECT_EQ(parked_read.event, (std::vector<uint8_t>{0xF6}));

  auto second = source.client().sync()->Read();
  ASSERT_OK(second.status());
  ASSERT_TRUE(second->is_ok());
  const std::vector<uint8_t> second_actual(second->value()->event.begin(),
                                           second->value()->event.end());
  EXPECT_EQ(second_actual, (std::vector<uint8_t>{0x01, 0x02, 0xF7}));
}

class FakeMidiAltSettingDevice : public FakeDevice {
 public:
  static constexpr uint8_t kInterfaceNumber = 2;
  static constexpr uint8_t kAltSetting = 1;
  static constexpr uint8_t kOutEpAddr = 0x02;
  static constexpr uint8_t kInEpAddr = 0x83;

  FakeMidiAltSettingDevice() = default;

 protected:
  std::span<const uint8_t> descriptors() const override { return usb_descriptor_midi_; }

 private:
  static constexpr uint8_t usb_descriptor_midi_[] = {
      // clang-format off
      // Interface 2, alt setting 1: MIDI Streaming (2 bulk endpoints)
      0x09, 0x04, kInterfaceNumber, kAltSetting, 0x02, 0x01, 0x03, 0x00, 0x00,
      // Bulk OUT Endpoint (0x02), wMaxPacketSize = 64
      0x07, 0x05, kOutEpAddr, 0x02, 0x40, 0x00, 0x00,
      // Bulk IN Endpoint (0x83), wMaxPacketSize = 64
      0x07, 0x05, kInEpAddr, 0x02, 0x40, 0x00, 0x00,
      // clang-format on
  };
};

using UsbMidiAltSettingTest = BaseUsbAudioTest<FakeMidiAltSettingDevice>;

TEST_F(UsbMidiAltSettingTest, SelectsNonZeroAlternateSettingAndPublishesChildren) {
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeMidiAltSettingDevice>& env) {
    env.fake_dev.ExpectConnectToEndpoint(FakeMidiAltSettingDevice::kOutEpAddr);
    env.fake_dev.ExpectConnectToEndpoint(FakeMidiAltSettingDevice::kInEpAddr);
  });
  ASSERT_OK(driver_test_.StartDriver());

  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeMidiAltSettingDevice>& env) {
    EXPECT_EQ(env.fake_dev.set_interface_calls(),
              (std::vector<std::pair<uint8_t, uint8_t>>{{FakeMidiAltSettingDevice::kInterfaceNumber,
                                                         FakeMidiAltSettingDevice::kAltSetting}}));
  });
  driver_test_.RunInNodeContext([](fdf_testing::TestNode& node) {
    EXPECT_EQ(node.children().size(), 2u);
    EXPECT_TRUE(node.children().contains("usb-midi-sink-0"));
    EXPECT_TRUE(node.children().contains("usb-midi-source-0"));
  });
}

TEST_F(UsbMidiAltSettingTest, SkipsMidiChildrenWhenAlternateSettingFails) {
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeMidiAltSettingDevice>& env) {
    env.fake_dev.SetInterfaceStatus(ZX_ERR_IO);
  });
  ASSERT_OK(driver_test_.StartDriver());

  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeMidiAltSettingDevice>& env) {
    EXPECT_EQ(env.fake_dev.set_interface_calls(),
              (std::vector<std::pair<uint8_t, uint8_t>>{{FakeMidiAltSettingDevice::kInterfaceNumber,
                                                         FakeMidiAltSettingDevice::kAltSetting}}));
  });
  driver_test_.RunInNodeContext(
      [](fdf_testing::TestNode& node) { EXPECT_EQ(node.children().size(), 0u); });
}

TEST_F(UsbAudioTest, CreateRingBuffer) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  {
    auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

    fidl::Arena allocator;
    audio_fidl::wire::Format format(allocator);
    format.set_pcm_format(allocator, GetDefaultPcmFormat());
    auto result1 = stream_client->CreateRingBuffer(format, std::move(remote));
    ASSERT_OK(result1.status());

    // To make sure the 1-way Connect call is completed in the StreamConfigConnector server,
    // make a 2-way call. Since StreamConfigConnector does not have a 2-way call, we use
    // StreamConfig synchronously.
    auto result2 = stream_client->GetProperties();
    ASSERT_OK(result2.status());
  }
}

TEST_F(UsbAudioTest, DelayInfo) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  {
    auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

    fidl::Arena allocator;
    audio_fidl::wire::Format format(allocator);
    format.set_pcm_format(allocator, GetDefaultPcmFormat());
    auto result = stream_client->CreateRingBuffer(format, std::move(remote));
    ASSERT_OK(result.status());

    auto delay_info = fidl::WireCall<audio_fidl::RingBuffer>(local)->WatchDelayInfo();
    ASSERT_OK(delay_info.status());
    ASSERT_EQ(delay_info.value().delay_info.internal_delay(), 0);
    ASSERT_FALSE(delay_info.value().delay_info.has_external_delay());
  }
}

// TODO(https://fxbug.dev/42165345): Fix flakes caused by this test.
TEST_F(UsbAudioTest, DISABLED_RingBufferPropertiesAndStartOk) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  format.set_pcm_format(allocator, GetDefaultPcmFormat());
  auto rb = stream_client->CreateRingBuffer(format, std::move(remote));
  ASSERT_OK(rb.status());

  auto result = fidl::WireCall<audio_fidl::RingBuffer>(local)->GetProperties();
  ASSERT_OK(result.status());
  // We don't know what the reported driver_transfer_bytes (the minimum required lead time)
  // is going to be as it will depend on hardware details, but we do know that
  // it will need to be greater than 0.
  ASSERT_GT(result.value().properties.driver_transfer_bytes(), 0);
  ASSERT_EQ(result.value().properties.needs_cache_flush_or_invalidate(), true);

  constexpr uint32_t kNumberOfPositionNotifications = 5;
  constexpr uint32_t kMinFrames = 10;
  auto vmo = fidl::WireCall<audio_fidl::RingBuffer>(local)->GetVmo(kMinFrames,
                                                                   kNumberOfPositionNotifications);
  ASSERT_OK(vmo.status());

  std::atomic<bool> done = {};
  auto& ring_buffer = local;
  driver_test_.RunInEnvironmentTypeContext(
      [](TestEnvironment<FakeDevice>& env) { env.fake_dev.ExpectConnectToEndpoint(1); });
  auto th = std::thread([&ring_buffer, &done] {
    auto start = fidl::WireCall<audio_fidl::RingBuffer>(ring_buffer)->Start();
    ASSERT_OK(start.status());
    auto stop = fidl::WireCall<audio_fidl::RingBuffer>(ring_buffer)->Stop();
    ASSERT_OK(stop.status());
    done.store(true);
  });

  // Reply until done.
  while (!done.load()) {
    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
      env.fake_dev.fake_endpoint(1).RequestComplete(ZX_OK, 0);
    });
    // Delay a bit, so there is time for non-data handling, e.g. Stop().
    zx::nanosleep(zx::deadline_after(zx::msec(10)));
  }
  th.join();
}

// TODO(https://fxbug.dev/42166029): Disabled until flakes are fixed.
TEST_F(UsbAudioTest, DISABLED_RingBufferStartBeforeGetVmo) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  format.set_pcm_format(allocator, GetDefaultPcmFormat());
  auto rb = stream_client->CreateRingBuffer(format, std::move(remote));
  ASSERT_OK(rb.status());

  // Start() before GetVmo() must result in channel closure
  auto start = fidl::WireCall<audio_fidl::RingBuffer>(local)->Start();
  ASSERT_EQ(ZX_ERR_PEER_CLOSED, start.status());  // We get a channel close.
}

//// TODO(https://fxbug.dev/42166029): Disabled until flakes are fixed.
TEST_F(UsbAudioTest, DISABLED_RingBufferStartWhileStarted) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  format.set_pcm_format(allocator, GetDefaultPcmFormat());
  auto rb = stream_client->CreateRingBuffer(format, std::move(remote));
  ASSERT_OK(rb.status());

  auto vmo = fidl::WireCall<audio_fidl::RingBuffer>(local)->GetVmo(kTestFrameRate, 0);
  ASSERT_OK(vmo.status());

  std::atomic<bool> done = {};
  auto& ring_buffer = local;
  driver_test_.RunInEnvironmentTypeContext(
      [](TestEnvironment<FakeDevice>& env) { env.fake_dev.ExpectConnectToEndpoint(1); });
  auto th = std::thread([&ring_buffer, &done] {
    auto start = fidl::WireCall<audio_fidl::RingBuffer>(ring_buffer)->Start();
    ASSERT_OK(start.status());
    auto restart = fidl::WireCall<audio_fidl::RingBuffer>(ring_buffer)->Start();
    ASSERT_EQ(ZX_ERR_PEER_CLOSED, restart.status());  // We get a channel close.
    auto stop = fidl::WireCall<audio_fidl::RingBuffer>(ring_buffer)->Stop();
    ASSERT_EQ(ZX_ERR_PEER_CLOSED, stop.status());  // We already got a channel closed.
    done.store(true);
  });

  // Reply until done.
  while (!done.load()) {
    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
      env.fake_dev.fake_endpoint(1).RequestComplete(ZX_OK, 0);
    });
    // Delay a bit, so there is time for non-data handling, e.g. Stop().
    zx::nanosleep(zx::deadline_after(zx::msec(10)));
  }
  th.join();
  // Drain until no more requests are pending.
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
    for (size_t i = 0; i < MAX_OUTSTANDING_REQ; i++) {
      env.fake_dev.fake_endpoint(1).RequestComplete(ZX_OK, 0);
    }
  });
}

// TODO(https://fxbug.dev/42166029): Disabled until flakes are fixed.
TEST_F(UsbAudioTest, DISABLED_RingBufferStopBeforeGetVmo) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  format.set_pcm_format(allocator, GetDefaultPcmFormat());
  auto rb = stream_client->CreateRingBuffer(format, std::move(remote));
  ASSERT_OK(rb.status());

  // Stop() before GetVmo() must result in channel closure
  auto stop = fidl::WireCall<audio_fidl::RingBuffer>(local)->Stop();
  ASSERT_EQ(ZX_ERR_PEER_CLOSED, stop.status());  // We get a channel close.
}

TEST_F(UsbAudioTest, RingBufferStopWhileStopped) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  format.set_pcm_format(allocator, GetDefaultPcmFormat());
  auto rb = stream_client->CreateRingBuffer(format, std::move(remote));
  ASSERT_OK(rb.status());

  auto vmo = fidl::WireCall<audio_fidl::RingBuffer>(local)->GetVmo(kTestFrameRate, 0);
  ASSERT_OK(vmo.status());

  // We are already stopped, but this should be harmless
  auto stop = fidl::WireCall<audio_fidl::RingBuffer>(local)->Stop();
  ASSERT_OK(stop.status());
  // Another stop immediately afterward should also be harmless
  auto restop = fidl::WireCall<audio_fidl::RingBuffer>(local)->Stop();
  ASSERT_OK(restop.status());
}

TEST_F(UsbAudioTest, Unplug) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  format.set_pcm_format(allocator, GetDefaultPcmFormat());
  auto rb = stream_client->CreateRingBuffer(format, std::move(remote));
  ASSERT_OK(rb.status());

  auto result = fidl::WireCall<audio_fidl::RingBuffer>(local)->GetProperties();
  ASSERT_OK(result.status());
  // We don't know what the reported driver_transfer_bytes (the minimum required lead time)
  // is going to be as it will depend on hardware details, but we do know that
  // it will need to be greater than 0.
  ASSERT_GT(result.value().properties.driver_transfer_bytes(), 0);
  ASSERT_EQ(result.value().properties.needs_cache_flush_or_invalidate(), true);

  constexpr uint32_t kNumberOfPositionNotifications = 5;
  constexpr uint32_t kMinFrames = 10;
  auto vmo = fidl::WireCall<audio_fidl::RingBuffer>(local)->GetVmo(kMinFrames,
                                                                   kNumberOfPositionNotifications);
  ASSERT_OK(vmo.status());

  auto& ring_buffer = local;
  driver_test_.RunInEnvironmentTypeContext(
      [](TestEnvironment<FakeDevice>& env) { env.fake_dev.ExpectConnectToEndpoint(1); });
  auto th = std::thread([&ring_buffer] {
    auto start = fidl::WireCall<audio_fidl::RingBuffer>(ring_buffer)->Start();
    ASSERT_EQ(ZX_ERR_PEER_CLOSED, start.status());
  });

  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
    for (size_t i = 0; i < MAX_OUTSTANDING_REQ; i++) {
      env.fake_dev.fake_endpoint(1).RequestComplete(ZX_ERR_IO_NOT_PRESENT, 0);
    }
  });
  th.join();

  auto properties = stream_client->GetProperties();
  ASSERT_EQ(ZX_ERR_PEER_CLOSED, properties.status());
}

TEST_F(UsbAudioTest, GetDriverTransferBytes) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  format.set_pcm_format(allocator, GetDefaultPcmFormat());
  auto rb = stream_client->CreateRingBuffer(format, std::move(remote));
  ASSERT_OK(rb.status());

  auto result = fidl::WireCall(local)->GetProperties();
  ASSERT_OK(result.status());
  // transfer bytes is 1152 = 6 ms x 48'000 Hz x 4 frame size.
  ASSERT_EQ(result.value().properties.driver_transfer_bytes(), 1'152);
}

TEST_F(UsbAudioTest, VmoSize) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  auto default_format = GetDefaultPcmFormat();
  format.set_pcm_format(allocator, default_format);
  uint32_t frame_size = default_format.number_of_channels * default_format.bytes_per_sample;
  auto rb = stream_client->CreateRingBuffer(format, std::move(remote));
  ASSERT_OK(rb.status());

  constexpr uint32_t kNumberOfPositionNotifications = 5;
  constexpr uint32_t kMinFrames = 10;
  auto vmo = fidl::WireCall<audio_fidl::RingBuffer>(local)->GetVmo(kMinFrames,
                                                                   kNumberOfPositionNotifications);
  ASSERT_OK(vmo.status());
  // transfer bytes is 6 ms x frame rate x frame size.
  static_assert(kTestFrameRate % 1'000 == 0);
  uint32_t transfer_bytes = 6 * kTestFrameRate * frame_size / 1'000;
  uint32_t frames_expected = kMinFrames + ((transfer_bytes + frame_size - 1) / frame_size);
  ASSERT_EQ(vmo->value()->num_frames, frames_expected);
}

TEST_F(UsbAudioTest, VmoSizeOverflow) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  auto default_format = GetDefaultPcmFormat();
  format.set_pcm_format(allocator, default_format);
  auto rb = stream_client->CreateRingBuffer(format, std::move(remote));
  ASSERT_OK(rb.status());

  constexpr uint32_t kNumberOfPositionNotifications = 5;
  constexpr uint32_t kMinFrames = 0x3FFFFFA1;
  auto vmo = fidl::WireCall<audio_fidl::RingBuffer>(local)->GetVmo(kMinFrames,
                                                                   kNumberOfPositionNotifications);
  ASSERT_OK(vmo.status());
  ASSERT_TRUE(vmo->is_error());
  ASSERT_EQ(vmo->error_value(), audio_fidl::wire::GetVmoError::kInternalError);
}

TEST_F(UsbAudioTest, LargeTransferSizeOob) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  format.set_pcm_format(allocator, GetDefaultPcmFormat());
  auto rb = stream_client->CreateRingBuffer(format, std::move(remote));
  ASSERT_OK(rb.status());

  constexpr uint32_t kNumberOfPositionNotifications = 5;
  constexpr uint32_t kMinFrames = 10;
  auto vmo = fidl::WireCall<audio_fidl::RingBuffer>(local)->GetVmo(kMinFrames,
                                                                   kNumberOfPositionNotifications);
  ASSERT_OK(vmo.status());

  std::atomic<bool> done = {};
  auto& ring_buffer = local;
  driver_test_.RunInEnvironmentTypeContext(
      [](TestEnvironment<FakeDevice>& env) { env.fake_dev.ExpectConnectToEndpoint(1); });
  auto th = std::thread([&ring_buffer, &done] {
    auto start = fidl::WireCall<audio_fidl::RingBuffer>(ring_buffer)->Start();
    ASSERT_OK(start.status());
    auto stop = fidl::WireCall<audio_fidl::RingBuffer>(ring_buffer)->Stop();
    ASSERT_OK(stop.status());
    done.store(true);
  });

  while (!done.load()) {
    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
      if (env.fake_dev.fake_endpoint(1).pending_request_count() > 0) {
        env.fake_dev.fake_endpoint(1).RequestComplete(ZX_OK, 100000);
      }
    });
    zx::nanosleep(zx::deadline_after(zx::msec(10)));
  }
  th.join();
}

// A Start() that fails while activating the format must restore the idle alt setting without
// resetting the isochronous endpoint and close the ring buffer channel so later attempts work.
TEST_F(UsbAudioTest, RingBufferStartActivateFormatFailureClosesChannel) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  format.set_pcm_format(allocator, GetDefaultPcmFormat());

  {
    auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();
    ASSERT_OK(stream_client->CreateRingBuffer(format, std::move(remote)).status());
    ASSERT_OK(fidl::WireCall(local)->GetVmo(kTestFrameRate, 0).status());

    // Fail the sampling frequency SET_CUR control transfer after SetInterface selects alt 1.
    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
      env.fake_dev.SetControlTransferStatus(ZX_ERR_IO_REFUSED);
    });
    auto start = fidl::WireCall(local)->Start();
    ASSERT_EQ(ZX_ERR_PEER_CLOSED, start.status());
  }

  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
    EXPECT_EQ(env.fake_dev.set_interface_calls(),
              (std::vector<std::pair<uint8_t, uint8_t>>{{1, 1}, {1, 0}}));
    EXPECT_TRUE(env.fake_dev.reset_endpoint_calls().empty());
    env.fake_dev.SetControlTransferStatus(ZX_OK);
  });

  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();
  ASSERT_OK(stream_client->CreateRingBuffer(format, std::move(remote)).status());
  auto vmo = fidl::WireCall(local)->GetVmo(kTestFrameRate, 0);
  ASSERT_OK(vmo.status());
  EXPECT_TRUE(vmo->is_ok());
}

// A Start() that fails after the stream entered the starting state must put the interface back on
// its idle alt setting and leave the stream stopped, so a new ring buffer can be set up.
TEST_F(UsbAudioTest, RingBufferStartFailureLeavesStreamStopped) {
  ASSERT_OK(driver_test_.StartDriver());
  zx::result client =
      driver_test_.ConnectThroughDevfs<audio_fidl::StreamConfigConnector>("usb-audio-output-001");
  ASSERT_OK(client.status_value());
  auto stream_client = GetStreamClient(std::move(client.value()));
  ASSERT_TRUE(stream_client.is_valid());

  fidl::Arena allocator;
  audio_fidl::wire::Format format(allocator);
  format.set_pcm_format(allocator, GetDefaultPcmFormat());

  {
    auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();
    ASSERT_OK(stream_client->CreateRingBuffer(format, std::move(remote)).status());
    ASSERT_OK(fidl::WireCall(local)->GetVmo(kTestFrameRate, 0).status());

    // Registering no VMOs makes AddRequests() return 0, so StartRequests() fails.
    driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
      env.fake_dev.ExpectConnectToEndpoint(1);
      env.fake_dev.fake_endpoint(1).SetMaxRegisterVmos(0);
    });
    auto start = fidl::WireCall(local)->Start();
    ASSERT_EQ(ZX_ERR_PEER_CLOSED, start.status());
  }

  // Interface 1 went to its streaming alt setting 1 and then back to its idle alt setting 0.
  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
    EXPECT_EQ(env.fake_dev.set_interface_calls(),
              (std::vector<std::pair<uint8_t, uint8_t>>{{1, 1}, {1, 0}}));
  });

  // A stream left in the starting state would reject the new ring buffer and close both channels.
  auto [local, remote] = fidl::Endpoints<audio_fidl::RingBuffer>::Create();
  ASSERT_OK(stream_client->CreateRingBuffer(format, std::move(remote)).status());
  auto vmo = fidl::WireCall(local)->GetVmo(kTestFrameRate, 0);
  ASSERT_OK(vmo.status());
  EXPECT_TRUE(vmo->is_ok());
}

TEST_F(UsbAudioTest, StartFailsWhenGetDescriptorsReturnsError) {
  driver_test_.RunInEnvironmentTypeContext(
      [](TestEnvironment<FakeDevice>& env) { env.fake_dev.SetGetDescriptorsStatus(ZX_ERR_IO); });
  EXPECT_STATUS(driver_test_.StartDriver().status_value(), ZX_ERR_IO);
}

TEST_F(UsbAudioTest, StartFailsWhenGetDeviceDescriptorChannelCloses) {
  driver_test_.RunInEnvironmentTypeContext(
      [](TestEnvironment<FakeDevice>& env) { env.fake_dev.SetCloseOnGetDeviceDescriptor(true); });
  EXPECT_STATUS(driver_test_.StartDriver().status_value(), ZX_ERR_PEER_CLOSED);
}

TEST_F(UsbAudioTest, StartFetchesStringDescriptorsAndClaimsAdditionalAudioInterfaces) {
  // Split the default audio descriptors at the first streaming interface (offset 109:
  // 9-byte control interface + 100 bytes of AC class-specific descriptors) and append a
  // trailing vendor-specific interface to verify ClaimAudioInterfaces stops at non-audio
  // interfaces.
  constexpr size_t kControlInterfaceLen = 109;
  const std::span<const uint8_t> full = FakeDevice::DefaultAudioDescriptors();
  ASSERT_GT(full.size(), kControlInterfaceLen);
  std::vector<uint8_t> control_only(full.begin(), full.begin() + kControlInterfaceLen);
  std::vector<uint8_t> additional(full.begin() + kControlInterfaceLen, full.end());
  const usb_interface_info_descriptor_t trailing_vendor_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type =
          fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::DescriptorType::kInterface),
      .b_interface_number = 3,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::UsbClass::kVendor),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  const auto* vendor_bytes = reinterpret_cast<const uint8_t*>(&trailing_vendor_ifc);
  additional.insert(additional.end(), vendor_bytes, vendor_bytes + sizeof(trailing_vendor_ifc));

  // An audio streaming interface after the vendor interface must stay unclaimed, which only
  // holds if ClaimAudioInterfaces stops at the vendor interface instead of skipping it.
  const usb_interface_info_descriptor_t audio_after_vendor_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type =
          fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::DescriptorType::kInterface),
      .b_interface_number = 4,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::UsbClass::kAudio),
      .b_interface_sub_class =
          fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::AudioSubclass::kStreaming),
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  const auto* audio_bytes = reinterpret_cast<const uint8_t*>(&audio_after_vendor_ifc);
  additional.insert(additional.end(), audio_bytes, audio_bytes + sizeof(audio_after_vendor_ifc));

  driver_test_.RunInEnvironmentTypeContext([&](TestEnvironment<FakeDevice>& env) {
    env.fake_dev.SetDeviceDescriptor(fuchsia_hardware_usb_descriptor::UsbDeviceDescriptor{{
        .b_length = 0x12,
        .b_descriptor_type = 0x01,
        .bcd_usb = 0x0200,
        .b_device_class = 0xe0,
        .b_device_sub_class = 0x01,
        .b_device_protocol = 0x01,
        .b_max_packet_size0 = 0x40,
        .id_vendor = 0x8087,
        .id_product = 0x0aaa,
        .bcd_device = 0x0002,
        .i_manufacturer = 1,
        .i_product = 2,
        .i_serial_number = 3,
        .b_num_configurations = 0x01,
    }});
    env.fake_dev.SetStringDescriptor(1, "TestMfr");
    env.fake_dev.SetStringDescriptor(2, "TestProd");
    env.fake_dev.SetStringDescriptor(3, "SN12345");
    env.fake_dev.SetCustomDescriptors(std::move(control_only));
    env.fake_dev.SetAdditionalDescriptors(std::move(additional));
  });

  ASSERT_OK(driver_test_.StartDriver());

  driver_test_.RunInEnvironmentTypeContext([](TestEnvironment<FakeDevice>& env) {
    EXPECT_EQ(env.fake_dev.claimed_interface_count(), 2u);
  });
  driver_test_.RunInDriverContext([](UsbAudioDevice& driver) {
    EXPECT_EQ(std::string(reinterpret_cast<const char*>(driver.mfr_name().data()),
                          driver.mfr_name().size()),
              "TestMfr");
    EXPECT_EQ(std::string(reinterpret_cast<const char*>(driver.prod_name().data()),
                          driver.prod_name().size()),
              "TestProd");
    EXPECT_EQ(std::string(reinterpret_cast<const char*>(driver.serial_num().data()),
                          driver.serial_num().size()),
              "SN12345");
  });
  driver_test_.RunInNodeContext([](fdf_testing::TestNode& node) {
    EXPECT_EQ(node.children().size(), 2u);
    EXPECT_TRUE(node.children().contains("usb-audio-output-001"));
    EXPECT_TRUE(node.children().contains("usb-audio-input-007"));
  });
}

}  // namespace audio::usb
