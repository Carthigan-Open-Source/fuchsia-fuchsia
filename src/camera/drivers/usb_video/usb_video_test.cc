// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/compat/cpp/compat.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/channel.h>
#include <lib/zx/clock.h>
#include <lib/zx/eventpair.h>
#include <lib/zx/time.h>
#include <lib/zx/vmo.h>

#include <algorithm>
#include <condition_variable>
#include <cstring>
#include <mutex>
#include <vector>

#include <gtest/gtest.h>
#include <usb/video.h>

#include "src/camera/drivers/usb_video/usb_video_stream.h"
#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"

namespace camera::usb_video {

struct UsbVideoTestPeer {
  static void SetOnStreamingStarted(UsbVideoStream& driver, fit::closure cb) {
    driver.set_on_streaming_started_for_test(std::move(cb));
  }
  static void SetOnInFlightZero(UsbVideoStream& driver, fit::closure cb) {
    driver.set_on_in_flight_zero_for_test(std::move(cb));
  }
  static size_t InFlightRequests(const UsbVideoStream& driver) {
    ZX_ASSERT(driver.usb_state_.has_value());
    return driver.usb_state_->in_flight_requests_for_test();
  }
};

namespace {

// Streaming configuration reported by the fake device.  These values are what the
// descriptor blob below advertises, and what the probe/commit control exchange
// negotiates.
constexpr uint8_t kVsInterfaceNumber = 1;
constexpr uint8_t kVsAltSetting = 1;
constexpr uint8_t kEndpointAddress = 0x81;
constexpr uint32_t kClockFrequency = 1000000;
constexpr uint16_t kWidth = 640;
constexpr uint16_t kHeight = 480;
constexpr uint32_t kStride = 640;
constexpr uint32_t kFrameInterval = 333333;
constexpr uint16_t kIsocBandwidth = 1024;
constexpr uint16_t kBulkMaxPacketSize = 512;
constexpr uint64_t kDefaultMaxTransferSize = 4096;
// Negotiated max frame size (10KB).
constexpr uint32_t kMaxVideoFrameSize = 10240;

template <typename T>
void AppendDescriptor(std::vector<uint8_t>& blob, const T& descriptor) {
  const auto* bytes = reinterpret_cast<const uint8_t*>(&descriptor);
  blob.insert(blob.end(), bytes, bytes + sizeof(T));
}

// Builds the descriptor blob that `LoadStreamingSettings` parses. It describes an
// uncompressed NV12 format with `num_frames` frame descriptors served over an
// isochronous or bulk endpoint.
std::vector<uint8_t> BuildDescriptors(uint8_t num_frames = 1, bool is_bulk = false) {
  std::vector<uint8_t> blob;

  // Standard VideoControl interface.  Only its presence matters; it marks the start
  // of the class specific control descriptors.
  AppendDescriptor(
      blob, usb_interface_descriptor_t{
                .b_length = sizeof(usb_interface_descriptor_t),
                .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
                .b_interface_number = 0,
                .b_alternate_setting = 0,
                .b_num_endpoints = 0,
                .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVideo),
                .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::VideoSubclass::kControl),
                .b_interface_protocol = 0,
                .i_interface = 0,
            });

  // Class specific VideoControl header.  The driver only reads the clock frequency.
  AppendDescriptor(
      blob,
      usb_video_vc_header_desc{
          .bLength = sizeof(usb_video_vc_header_desc),
          .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
          .bDescriptorSubtype = fidl::ToUnderlying(fdescriptor::VideoVcDescriptorSubtype::kHeader),
          .bcdUVC = 0x0150,
          .wTotalLength = sizeof(usb_video_vc_header_desc),
          .dwClockFrequency = kClockFrequency,
          .bInCollection = 0,
      });

  // Standard VideoStreaming interface, alternate setting 0 (no bandwidth).
  AppendDescriptor(
      blob, usb_interface_descriptor_t{
                .b_length = sizeof(usb_interface_descriptor_t),
                .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
                .b_interface_number = kVsInterfaceNumber,
                .b_alternate_setting = 0,
                .b_num_endpoints = 0,
                .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVideo),
                .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::VideoSubclass::kStreaming),
                .b_interface_protocol = 0,
                .i_interface = 0,
            });

  // Class specific VideoStreaming input header, advertising a single format.
  AppendDescriptor(
      blob, usb_video_vs_input_header_desc_short{
                .bLength = sizeof(usb_video_vs_input_header_desc_short),
                .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
                .bDescriptorSubtype =
                    fidl::ToUnderlying(fdescriptor::VideoVsDescriptorSubtype::kInputHeader),
                .bNumFormats = 1,
                .wTotalLength = sizeof(usb_video_vs_input_header_desc_short),
                .bEndpointAddress = kEndpointAddress,
                .bmInfo = 0,
                .bTerminalLink = 0,
                .bStillCaptureMethod = 0,
                .bTriggerSupport = 0,
                .bTriggerUsage = 0,
                .bControlSize = 0,
            });

  // Uncompressed NV12 format with `num_frames` frame descriptors.
  usb_video_vs_uncompressed_format_desc format_desc{
      .bLength = sizeof(usb_video_vs_uncompressed_format_desc),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType =
          fidl::ToUnderlying(fdescriptor::VideoVsDescriptorSubtype::kFormatUncompressed),
      .bFormatIndex = 1,
      .bNumFrameDescriptors = num_frames,
      .guidFormat = {},
      .bBitsPerPixel = 12,
      .bDefaultFrameIndex = 1,
      .bAspectRatioX = 0,
      .bAspectRatioY = 0,
      .bmInterfaceFlags = 0,
      .bCopyProtect = 0,
  };
  memcpy(format_desc.guidFormat, kUsbVideoGuidNv12Value, sizeof(format_desc.guidFormat));
  AppendDescriptor(blob, format_desc);

  // The driver derives the stride from dwMaxVideoFrameBufferSize / wHeight.
  for (uint8_t i = 0; i < num_frames; ++i) {
    const uint16_t width = static_cast<uint16_t>(kWidth + (2u * i));
    const uint32_t stride = width;
    AppendDescriptor(
        blob, usb_video_vs_frame_desc{
                  .bLength = sizeof(usb_video_vs_frame_desc),
                  .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
                  .bDescriptorSubType =
                      fidl::ToUnderlying(fdescriptor::VideoVsDescriptorSubtype::kFrameUncompressed),
                  .bFrameIndex = static_cast<uint8_t>(i + 1),
                  .bmCapabilities = 0,
                  .wWidth = width,
                  .wHeight = kHeight,
                  .dwMinBitRate = 0,
                  .dwMaxBitRate = 0,
                  .dwMaxVideoFrameBufferSize = stride * kHeight,
                  .dwDefaultFrameInterval = kFrameInterval,
                  .bFrameIntervalType = 0,
              });
  }

  // Standard VideoStreaming interface and its streaming endpoint. Bulk
  // endpoints must use alternate setting 0 per descriptors.cc.
  AppendDescriptor(
      blob, usb_interface_descriptor_t{
                .b_length = sizeof(usb_interface_descriptor_t),
                .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
                .b_interface_number = kVsInterfaceNumber,
                .b_alternate_setting = static_cast<uint8_t>(is_bulk ? 0 : kVsAltSetting),
                .b_num_endpoints = 1,
                .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVideo),
                .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::VideoSubclass::kStreaming),
                .b_interface_protocol = 0,
                .i_interface = 0,
            });
  AppendDescriptor(
      blob,
      usb_endpoint_descriptor_t{
          .b_length = sizeof(usb_endpoint_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = kEndpointAddress,
          .bm_attributes = fidl::ToUnderlying(is_bulk ? fdescriptor::EndpointType::kBulk
                                                      : fdescriptor::EndpointType::kIsochronous),
          .w_max_packet_size = is_bulk ? kBulkMaxPacketSize : kIsocBandwidth,
          .b_interval = static_cast<uint8_t>(is_bulk ? 0 : 1),
      });

  return blob;
}

class FakeVideoEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  void SetCancelAllReplyError(zx_status_t error) {
    std::scoped_lock _(lock_);
    cancel_all_reply_error_ = error;
  }

  void SetRegisterVmosLimit(std::optional<size_t> limit) {
    std::scoped_lock _(lock_);
    register_vmos_limit_ = limit;
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    std::optional<size_t> limit;
    {
      std::scoped_lock _(lock_);
      limit = register_vmos_limit_;
      register_vmos_limit_.reset();
    }
    if (limit.has_value() && request.vmo_ids().size() > *limit) {
      request.vmo_ids().resize(*limit);
    }
    fake_usb_endpoint::FakeEndpoint::RegisterVmos(request, completer);
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    fake_usb_endpoint::FakeEndpoint::QueueRequests(request, completer);
    NotifyPendingChanged();
  }

  void Disconnect() override {
    fake_usb_endpoint::FakeEndpoint::Disconnect();
    NotifyPendingChanged();
  }

  void CompleteRequest(zx_status_t status, size_t actual) {
    RequestComplete(status, actual);
    NotifyPendingChanged();
  }

  void CompleteRequest(zx_status_t status, std::vector<uint8_t> data) {
    RequestComplete(status, std::move(data));
    NotifyPendingChanged();
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    std::optional<zx_status_t> err;
    {
      std::scoped_lock _(lock_);
      err = cancel_all_reply_error_;
      cancel_all_reply_error_.reset();
      if (err.has_value() && *err == ZX_ERR_IO_NOT_PRESENT) {
        CancelAllLocked(/*is_disable=*/true);
      }
    }
    if (err.has_value()) {
      completer.Reply(fit::as_error(*err));
      NotifyPendingChanged();
      return;
    }
    fake_usb_endpoint::FakeEndpoint::CancelAll(completer);
    NotifyPendingChanged();
  }

  void WaitForPendingRequests(size_t expected_count) {
    std::unique_lock<std::mutex> cv_lock(cv_mutex_);
    cv_.wait(cv_lock, [&] { return pending_request_count() == expected_count; });
  }

 private:
  void NotifyPendingChanged() {
    std::scoped_lock _(cv_mutex_);
    cv_.notify_all();
  }

  std::optional<zx_status_t> cancel_all_reply_error_ __TA_GUARDED(lock_);
  std::optional<size_t> register_vmos_limit_ __TA_GUARDED(lock_);
  std::mutex cv_mutex_;
  std::condition_variable cv_;
};

// Fake USB parent implementing both Banjo (control/descriptors) and FIDL
// endpoint streaming via FakeUsbFidlProvider.
class FakeUsbServer
    : public ddk::UsbProtocol<FakeUsbServer, ddk::internal::base_protocol>,
      public fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb::Usb, FakeVideoEndpoint> {
 public:
  FakeUsbServer()
      : fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb::Usb, FakeVideoEndpoint>(
            fdf::Dispatcher::GetCurrent()->async_dispatcher()) {}

  compat::DeviceServer::BanjoConfig GetBanjoConfig() {
    compat::DeviceServer::BanjoConfig config{ZX_PROTOCOL_USB};
    config.callbacks[ZX_PROTOCOL_USB] = banjo_server_.callback();
    return config;
  }

  void ConfigureDescriptors(uint8_t num_frames, bool is_bulk) {
    std::scoped_lock guard(lock_);
    descriptors_ = BuildDescriptors(num_frames, is_bulk);
  }

  void SetMaxTransferSize(uint64_t size) {
    std::scoped_lock guard(lock_);
    max_transfer_size_ = size;
  }

  void SetMaxPayloadTransferSize(uint32_t size) {
    std::scoped_lock guard(lock_);
    max_payload_transfer_size_ = size;
  }

  uint64_t UsbGetDescriptorsLength() {
    std::scoped_lock guard(lock_);
    return descriptors_.size();
  }

  void UsbGetDescriptors(uint8_t* out_descs_buffer, size_t descs_size, size_t* out_descs_actual) {
    std::scoped_lock guard(lock_);
    size_t copied = std::min(descs_size, descriptors_.size());
    memcpy(out_descs_buffer, descriptors_.data(), copied);
    *out_descs_actual = copied;
  }

  // Accepts both the PROBE and COMMIT SET_CUR requests of the format negotiation.
  zx_status_t UsbControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                            zx_time_t timeout, const uint8_t* write_buffer, size_t write_size) {
    return ZX_OK;
  }

  // Answers the PROBE GET_CUR request with the negotiated frame and payload sizes.
  zx_status_t UsbControlIn(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                           zx_time_t timeout, uint8_t* out_read_buffer, size_t read_size,
                           size_t* out_read_actual) {
    std::scoped_lock guard(lock_);
    usb_video_vc_probe_and_commit_controls result;
    memset(&result, 0, sizeof(result));
    result.bmHint = fdescriptor::kVideoBmHintFrameInterval;
    result.bFormatIndex = 1;
    result.bFrameIndex = 1;
    result.dwFrameInterval = kFrameInterval;
    result.dwMaxVideoFrameSize = kMaxVideoFrameSize;
    result.dwMaxPayloadTransferSize = max_payload_transfer_size_;

    size_t copied = std::min({read_size, sizeof(result), probe_len_});
    memcpy(out_read_buffer, &result, copied);
    *out_read_actual = copied;
    return ZX_OK;
  }

  void SetProbeLen(size_t len) {
    std::scoped_lock guard(lock_);
    probe_len_ = len;
  }

  zx_status_t UsbSetInterface(uint8_t interface_number, uint8_t alt_setting) { return ZX_OK; }

  uint64_t UsbGetMaxTransferSize(uint8_t ep_address) {
    std::scoped_lock guard(lock_);
    return max_transfer_size_;
  }

  // Unused by the driver under test.
  uint64_t UsbGetRequestSize() { return 0; }
  void UsbRequestQueue(usb_request_t* usb_request,
                       const usb_request_complete_callback_t* complete_cb) {}
  zx_status_t UsbCancelAll(uint8_t ep_address) { return ZX_OK; }
  usb_speed_t UsbGetSpeed() { return 0; }
  uint8_t UsbGetConfiguration() { return 0; }
  zx_status_t UsbSetConfiguration(uint8_t configuration) { return ZX_ERR_NOT_SUPPORTED; }
  zx_status_t UsbEnableEndpoint(const usb_endpoint_descriptor_t* ep_desc,
                                const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable) {
    return ZX_ERR_NOT_SUPPORTED;
  }
  zx_status_t UsbResetEndpoint(uint8_t ep_address) { return ZX_ERR_NOT_SUPPORTED; }
  zx_status_t UsbResetDevice() { return ZX_ERR_NOT_SUPPORTED; }
  uint32_t UsbGetDeviceId() { return 0; }
  void UsbGetDeviceDescriptor(usb_device_descriptor_t* out_desc) {
    memset(out_desc, 0, sizeof(*out_desc));
  }
  zx_status_t UsbGetConfigurationDescriptorLength(uint8_t configuration, uint64_t* out_length) {
    return ZX_ERR_NOT_SUPPORTED;
  }
  zx_status_t UsbGetConfigurationDescriptor(uint8_t configuration, uint8_t* out_desc_buffer,
                                            size_t desc_size, size_t* out_desc_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }
  zx_status_t UsbGetStringDescriptor(uint8_t desc_id, uint16_t lang_id, uint16_t* out_lang_id,
                                     uint8_t* out_string_buffer, size_t string_size,
                                     size_t* out_string_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }
  uint64_t UsbGetCurrentFrame() { return 0; }

 private:
  std::mutex lock_;
  std::vector<uint8_t> descriptors_ __TA_GUARDED(lock_) = BuildDescriptors();
  size_t probe_len_ __TA_GUARDED(lock_) = sizeof(usb_video_vc_probe_and_commit_controls);
  uint64_t max_transfer_size_ __TA_GUARDED(lock_) = kDefaultMaxTransferSize;
  uint32_t max_payload_transfer_size_ __TA_GUARDED(lock_) = kIsocBandwidth;
  compat::BanjoServer banjo_server_{ZX_PROTOCOL_USB, this, &usb_protocol_ops_};
};

// Serves `fuchsia.driver.compat.Service` and `fuchsia.hardware.usb.UsbService`
// backed by `FakeUsbServer`.
class UsbVideoTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    device_server_.Initialize(component::kDefaultInstance, std::nullopt,
                              usb_server_.GetBanjoConfig());
    zx_status_t status = device_server_.Serve(dispatcher, &to_driver_vfs);
    if (status != ZX_OK) {
      return zx::error(status);
    }
    return to_driver_vfs.AddService<fuchsia_hardware_usb::UsbService>(
        fuchsia_hardware_usb::UsbService::InstanceHandler({
            .device = usb_server_.bind_handler(dispatcher),
        }));
  }

  FakeUsbServer& fake_usb() { return usb_server_; }

 private:
  compat::DeviceServer device_server_;
  FakeUsbServer usb_server_;
};

class FixtureConfig final {
 public:
  using DriverType = UsbVideoStream;
  using EnvironmentType = UsbVideoTestEnvironment;
};

// Creates a `BufferCollectionInfo` with `buffer_count` VMOs of size
// `actual_vmo_size`. `BufferCollectionInfo::vmo_size` is set to
// `declared_vmo_size`. If `out_vmos` is non-null, duplicated handles are
// stored there.
fuchsia::sysmem::BufferCollectionInfo CreateBufferCollection(
    uint64_t declared_vmo_size, uint64_t actual_vmo_size, uint32_t buffer_count = 1,
    std::vector<zx::vmo>* out_vmos = nullptr) {
  fuchsia::sysmem::BufferCollectionInfo buffer_collection;
  buffer_collection.buffer_count = buffer_count;
  buffer_collection.vmo_size = declared_vmo_size;
  buffer_collection.format.image.width = kWidth;
  buffer_collection.format.image.height = kHeight;
  buffer_collection.format.image.layers = 2;
  buffer_collection.format.image.pixel_format.type = fuchsia::sysmem::PixelFormatType::NV12;
  buffer_collection.format.image.planes[0].bytes_per_row = kStride;
  buffer_collection.format.image.planes[1].bytes_per_row = kStride;

  for (uint32_t i = 0; i < buffer_count; ++i) {
    zx::vmo vmo;
    ZX_ASSERT(zx::vmo::create(actual_vmo_size, 0, &vmo) == ZX_OK);
    if (out_vmos != nullptr) {
      zx::vmo dup;
      ZX_ASSERT(vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup) == ZX_OK);
      out_vmos->push_back(std::move(dup));
    }
    buffer_collection.vmos[i] = std::move(vmo);
  }
  return buffer_collection;
}

// Builds a UVC packet with a 2-byte payload header followed by `payload`.
inline std::vector<uint8_t> BuildUvcPacket(uint8_t header_flags, std::vector<uint8_t> payload) {
  std::vector<uint8_t> packet;
  packet.reserve(2 + payload.size());
  packet.push_back(2);
  packet.push_back(header_flags);
  packet.insert(packet.end(), payload.begin(), payload.end());
  return packet;
}

// The driver runs on a background dispatcher so the test thread can drive it with
// synchronous FIDL clients.
class UsbVideoTest : public ::testing::Test {
 public:
  void SetUp() override {
    const uint8_t num_frames = NumFrames();
    const bool is_bulk = IsBulk();
    const uint64_t max_transfer = MaxTransferSize();
    const uint32_t max_payload = MaxPayloadTransferSize();
    driver_test_.RunInEnvironmentTypeContext(
        [num_frames, is_bulk, max_transfer, max_payload](UsbVideoTestEnvironment& env) {
          if (num_frames != 1 || is_bulk) {
            env.fake_usb().ConfigureDescriptors(num_frames, is_bulk);
          }
          if (max_transfer != kDefaultMaxTransferSize) {
            env.fake_usb().SetMaxTransferSize(max_transfer);
          }
          if (max_payload != kIsocBandwidth) {
            env.fake_usb().SetMaxPayloadTransferSize(max_payload);
          }
          env.fake_usb().ExpectConnectToEndpoint(kEndpointAddress);
        });
    ASSERT_EQ(driver_test_.StartDriver().status_value(), ZX_OK);
    // Obtain a control channel from the camera device the driver advertises.
    zx::result device = driver_test_.Connect<fuchsia_hardware_camera::Service::Device>();
    ASSERT_EQ(device.status_value(), ZX_OK);

    fidl::InterfaceHandle<fuchsia::camera::Control> control_handle;
    fidl::InterfaceRequest<fuchsia::camera::Control> control_request = control_handle.NewRequest();
    ASSERT_TRUE(fidl::WireCall(*device)->GetChannel(control_request.TakeChannel()).ok());
    control_ = control_handle.BindSync();
  }

  void TearDown() override { StopDriverIfNeeded(); }

 protected:
  virtual uint8_t NumFrames() const { return 1; }
  virtual bool IsBulk() const { return false; }
  virtual uint64_t MaxTransferSize() const { return kDefaultMaxTransferSize; }
  virtual uint32_t MaxPayloadTransferSize() const { return kIsocBandwidth; }

  void StopDriverIfNeeded() {
    if (!driver_stopped_) {
      driver_stopped_ = true;
      ASSERT_EQ(driver_test_.StopDriver().status_value(), ZX_OK);
    }
  }

  // Returns whether or not `channel` is closed. If wait is true, wait for async channel closure.
  static bool IsChannelClosed(const zx::channel& channel, bool wait = false) {
    zx_signals_t observed = 0;

    zx::time deadline = wait ? zx::time::infinite() : zx::time{0};

    zx_status_t status = channel.wait_one(ZX_CHANNEL_PEER_CLOSED, deadline, &observed);
    return status == ZX_OK && (observed & ZX_CHANNEL_PEER_CLOSED);
  }

  // Sends a CreateStream FIDL request containing `buffer_collection`.
  fidl::InterfaceHandle<fuchsia::camera::Stream> CallCreateStream(
      fuchsia::sysmem::BufferCollectionInfo buffer_collection, zx::eventpair stream_token) {
    fuchsia::camera::FrameRate frame_rate{
        .frames_per_sec_numerator = 10000000,
        .frames_per_sec_denominator = kFrameInterval,
    };
    fidl::InterfaceHandle<fuchsia::camera::Stream> stream_handle;
    fidl::InterfaceRequest<fuchsia::camera::Stream> stream_request = stream_handle.NewRequest();

    EXPECT_EQ(control_->CreateStream(std::move(buffer_collection), frame_rate,
                                     std::move(stream_request), std::move(stream_token)),
              ZX_OK);
    return stream_handle;
  }

  void SetProbeLen(size_t len) {
    driver_test_.RunInEnvironmentTypeContext(
        [len](UsbVideoTestEnvironment& env) { env.fake_usb().SetProbeLen(len); });
  }

  void ReconnectControl() {
    control_.Unbind();
    zx::result device = driver_test_.Connect<fuchsia_hardware_camera::Service::Device>();
    ASSERT_EQ(device.status_value(), ZX_OK);
    fidl::InterfaceHandle<fuchsia::camera::Control> control_handle;
    fidl::InterfaceRequest<fuchsia::camera::Control> control_request = control_handle.NewRequest();
    ASSERT_TRUE(fidl::WireCall(*device)->GetChannel(control_request.TakeChannel()).ok());
    control_ = control_handle.BindSync();
  }

  void WaitForPendingRequests(size_t expected_count) {
    FakeVideoEndpoint* ep = nullptr;
    driver_test_.RunInEnvironmentTypeContext([&](UsbVideoTestEnvironment& env) {
      ep = &env.fake_usb().fake_endpoint(kEndpointAddress);
    });
    ep->WaitForPendingRequests(expected_count);
  }

  void ExpectInFlightRequests(size_t expected_count) {
    driver_test_.RunInDriverContext([&](UsbVideoStream& driver) {
      EXPECT_EQ(UsbVideoTestPeer::InFlightRequests(driver), expected_count);
    });
  }

  void SetOnInFlightZero(fit::closure cb) {
    driver_test_.RunInDriverContext([cb = std::move(cb)](UsbVideoStream& driver) mutable {
      UsbVideoTestPeer::SetOnInFlightZero(driver, std::move(cb));
    });
  }

  template <typename StreamClient>
  void StartStream(StreamClient& stream) {
    libsync::Completion started;
    driver_test_.RunInDriverContext([&](UsbVideoStream& driver) {
      UsbVideoTestPeer::SetOnStreamingStarted(driver, [&] { started.Signal(); });
    });
    stream.Start();
    started.Wait();
  }

  void CompleteEndpointRequest(zx_status_t status, std::vector<uint8_t> data) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbVideoTestEnvironment& env) {
      env.fake_usb().fake_endpoint(kEndpointAddress).CompleteRequest(status, std::move(data));
    });
  }

  void CompleteEndpointRequest(zx_status_t status, size_t actual) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbVideoTestEnvironment& env) {
      env.fake_usb().fake_endpoint(kEndpointAddress).CompleteRequest(status, actual);
    });
  }

  fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test_;
  fuchsia::camera::ControlSyncPtr control_;

 private:
  bool driver_stopped_ = false;
};

// Verifies that a stream is successfully created and initialized when a valid buffer collection is
// provided.
TEST_F(UsbVideoTest, CreateStream_Success) {
  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  // Verify the channel is operational.
  EXPECT_FALSE(IsChannelClosed(stream_handle.channel(), false));

  // Explicitly close the channel to trigger shutdown.
  stream_handle = {};

  // Wait for the stream to be fully stopped. The driver will close its end of the stream_token
  // eventpair when shutdown is complete.
  zx_signals_t observed = 0;
  zx_status_t status =
      client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed);
  EXPECT_EQ(status, ZX_OK);
  EXPECT_TRUE(observed & ZX_EVENTPAIR_PEER_CLOSED);
}

// Verifies that stream creation fails if the physical size of the VMOs in the buffer collection is
// less than the negotiated max frame size.
TEST_F(UsbVideoTest, CreateStream_FailPhysicalSizeTooSmall) {
  const uint64_t kVmoSize = kMaxVideoFrameSize;
  const uint64_t kPhysicalSize = 4096;
  ASSERT_LT(kPhysicalSize, kVmoSize);

  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);

  // VMO size is declared as 10KB, but physical VMO size is only 4KB. This should fail during
  // physical size check.
  auto buffer_collection = CreateBufferCollection(kVmoSize, kPhysicalSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  // Verify the channel failed to be created.
  EXPECT_TRUE(IsChannelClosed(stream_handle.channel(), true));
}

// Verifies that stream creation fails if the device returns a short read on the control transfer.
TEST_F(UsbVideoTest, ShortControlReadRejection) {
  SetProbeLen(10);

  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  EXPECT_TRUE(IsChannelClosed(stream_handle.channel(), true));
}

TEST_F(UsbVideoTest, CreateStream_Success26ByteProbe) {
  SetProbeLen(26);

  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  EXPECT_FALSE(IsChannelClosed(stream_handle.channel(), false));
  stream_handle = {};

  zx_signals_t observed = 0;
  zx_status_t status =
      client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed);
  EXPECT_EQ(status, ZX_OK);
  EXPECT_TRUE(observed & ZX_EVENTPAIR_PEER_CLOSED);
}

TEST_F(UsbVideoTest, CreateStream_Success34ByteProbe) {
  SetProbeLen(34);

  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  EXPECT_FALSE(IsChannelClosed(stream_handle.channel(), false));
  stream_handle = {};

  zx_signals_t observed = 0;
  zx_status_t status =
      client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed);
  EXPECT_EQ(status, ZX_OK);
  EXPECT_TRUE(observed & ZX_EVENTPAIR_PEER_CLOSED);
}

TEST_F(UsbVideoTest, GetFormats) {
  std::vector<fuchsia::camera::VideoFormat> formats;
  uint32_t total_format_count = 0;
  zx_status_t out_status = ZX_ERR_INTERNAL;
  ASSERT_EQ(control_->GetFormats(0, &formats, &total_format_count, &out_status), ZX_OK);
  ASSERT_EQ(out_status, ZX_OK);
  EXPECT_EQ(total_format_count, 1u);
  ASSERT_EQ(formats.size(), 1u);
  EXPECT_EQ(formats[0].format.width, kWidth);
  EXPECT_EQ(formats[0].format.height, kHeight);
  EXPECT_EQ(formats[0].format.pixel_format.type, fuchsia::sysmem::PixelFormatType::NV12);
}

class UsbVideoMultiFormatTest : public UsbVideoTest {
 protected:
  static constexpr uint8_t kNumFormats =
      static_cast<uint8_t>(fuchsia::camera::MAX_FORMATS_PER_RESPONSE + 2);

  uint8_t NumFrames() const override { return kNumFormats; }
};

TEST_F(UsbVideoMultiFormatTest, GetFormatsPaginated) {
  std::vector<fuchsia::camera::VideoFormat> first_page;
  uint32_t total_format_count = 0;
  zx_status_t out_status = ZX_ERR_INTERNAL;
  ASSERT_EQ(control_->GetFormats(0, &first_page, &total_format_count, &out_status), ZX_OK);
  ASSERT_EQ(out_status, ZX_OK);
  EXPECT_EQ(total_format_count, kNumFormats);
  ASSERT_EQ(first_page.size(), fuchsia::camera::MAX_FORMATS_PER_RESPONSE);
  EXPECT_EQ(first_page.front().format.width, kWidth);
  EXPECT_EQ(first_page.back().format.width,
            kWidth + (2u * (fuchsia::camera::MAX_FORMATS_PER_RESPONSE - 1)));

  std::vector<fuchsia::camera::VideoFormat> second_page;
  total_format_count = 0;
  out_status = ZX_ERR_INTERNAL;
  ASSERT_EQ(control_->GetFormats(fuchsia::camera::MAX_FORMATS_PER_RESPONSE, &second_page,
                                 &total_format_count, &out_status),
            ZX_OK);
  ASSERT_EQ(out_status, ZX_OK);
  EXPECT_EQ(total_format_count, kNumFormats);
  ASSERT_EQ(second_page.size(), 2u);
  EXPECT_EQ(second_page[0].format.width, kWidth + (2u * fuchsia::camera::MAX_FORMATS_PER_RESPONSE));
  EXPECT_EQ(second_page[1].format.width,
            kWidth + (2u * (fuchsia::camera::MAX_FORMATS_PER_RESPONSE + 1)));

  std::vector<fuchsia::camera::VideoFormat> empty_page;
  total_format_count = 0;
  out_status = ZX_ERR_INTERNAL;
  ASSERT_EQ(control_->GetFormats(kNumFormats, &empty_page, &total_format_count, &out_status),
            ZX_OK);
  ASSERT_EQ(out_status, ZX_OK);
  EXPECT_EQ(total_format_count, kNumFormats);
  EXPECT_TRUE(empty_page.empty());
}

// Helper managing an async `fuchsia::camera::StreamPtr` and collecting
// `OnFrameAvailable` events on a dedicated loop.
class StreamClientHelper {
 public:
  explicit StreamClientHelper(fidl::InterfaceHandle<fuchsia::camera::Stream> handle)
      : loop_(&kAsyncLoopConfigNoAttachToCurrentThread) {
    ZX_ASSERT(loop_.StartThread("stream-client") == ZX_OK);
    libsync::Completion bound;
    async::PostTask(loop_.dispatcher(), [&] {
      stream_.Bind(std::move(handle), loop_.dispatcher());
      stream_.set_error_handler([this](zx_status_t status) {
        std::scoped_lock lock(mutex_);
        stream_error_ = (status == ZX_OK) ? ZX_ERR_PEER_CLOSED : status;
        event_ready_.Signal();
      });
      stream_.events().OnFrameAvailable = [this](fuchsia::camera::FrameAvailableEvent event) {
        std::scoped_lock lock(mutex_);
        events_.push_back(event);
        event_ready_.Signal();
      };
      bound.Signal();
    });
    bound.Wait();
  }

  ~StreamClientHelper() { UnbindAndShutdown(); }

  void Start() {
    libsync::Completion done;
    async::PostTask(loop_.dispatcher(), [&] {
      stream_->Start();
      done.Signal();
    });
    done.Wait();
  }

  void ReleaseFrame(uint32_t buffer_id) {
    libsync::Completion done;
    async::PostTask(loop_.dispatcher(), [&] {
      stream_->ReleaseFrame(buffer_id);
      done.Signal();
    });
    done.Wait();
  }

  zx::result<fuchsia::camera::FrameAvailableEvent> WaitForFrame() {
    while (true) {
      {
        std::scoped_lock lock(mutex_);
        if (!events_.empty()) {
          auto ev = events_.front();
          events_.erase(events_.begin());
          return zx::ok(ev);
        }
        if (stream_error_ != ZX_OK) {
          return zx::error(stream_error_);
        }
        event_ready_.Reset();
      }
      event_ready_.Wait();
    }
  }

  void UnbindAndShutdown() {
    if (shutdown_) {
      return;
    }
    shutdown_ = true;
    libsync::Completion done;
    async::PostTask(loop_.dispatcher(), [&] {
      stream_.Unbind();
      done.Signal();
    });
    done.Wait();
    loop_.Shutdown();
  }

 private:
  std::mutex mutex_;
  libsync::Completion event_ready_;
  std::vector<fuchsia::camera::FrameAvailableEvent> events_ __TA_GUARDED(mutex_);
  zx_status_t stream_error_ __TA_GUARDED(mutex_) = ZX_OK;
  async::Loop loop_;
  fuchsia::camera::StreamPtr stream_;
  bool shutdown_ = false;
};

TEST_F(UsbVideoTest, IsochronousStreamingTransfers) {
  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  std::vector<zx::vmo> vmos;
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize, 2, &vmos);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  WaitForPendingRequests(8);
  StreamClientHelper stream(std::move(stream_handle));
  ASSERT_NO_FATAL_FAILURE(StartStream(stream));

  const std::vector<uint8_t> frame1_payload = {0xAA, 0xBB, 0xCC, 0xDD};
  CompleteEndpointRequest(ZX_OK,
                          BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderEof, frame1_payload));
  auto event1 = stream.WaitForFrame();
  ASSERT_TRUE(event1.is_ok()) << event1.status_string();
  EXPECT_EQ(event1->frame_status, fuchsia::camera::FrameStatus::OK);
  ASSERT_LT(event1->buffer_id, vmos.size());
  std::vector<uint8_t> read_buf(frame1_payload.size());
  ASSERT_EQ(vmos[event1->buffer_id].read(read_buf.data(), 0, read_buf.size()), ZX_OK);
  EXPECT_EQ(read_buf, frame1_payload);
  stream.ReleaseFrame(event1->buffer_id);

  // Toggle FID for frame 2 and verify all 8 requests remain queued.
  WaitForPendingRequests(8);
  const std::vector<uint8_t> frame2_payload = {0x11, 0x22, 0x33};
  CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderFid |
                                                    fdescriptor::kVideoVsPayloadHeaderEof,
                                                frame2_payload));
  auto event2 = stream.WaitForFrame();
  ASSERT_TRUE(event2.is_ok()) << event2.status_string();
  EXPECT_EQ(event2->frame_status, fuchsia::camera::FrameStatus::OK);
  ASSERT_LT(event2->buffer_id, vmos.size());
  read_buf.resize(frame2_payload.size());
  ASSERT_EQ(vmos[event2->buffer_id].read(read_buf.data(), 0, read_buf.size()), ZX_OK);
  EXPECT_EQ(read_buf, frame2_payload);
  stream.ReleaseFrame(event2->buffer_id);

  WaitForPendingRequests(8);
  stream.UnbindAndShutdown();
  zx_signals_t observed = 0;
  EXPECT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
}

class UsbVideoBulkTest : public UsbVideoTest {
 protected:
  bool IsBulk() const override { return true; }
  uint64_t MaxTransferSize() const override { return kBulkMaxPacketSize; }
  uint32_t MaxPayloadTransferSize() const override { return kBulkMaxPacketSize * 2; }
};

TEST_F(UsbVideoBulkTest, BulkMultiPacketStreaming) {
  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  std::vector<zx::vmo> vmos;
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize, 2, &vmos);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  WaitForPendingRequests(8);
  StreamClientHelper stream(std::move(stream_handle));
  ASSERT_NO_FATAL_FAILURE(StartStream(stream));

  // First packet equals RequestSize() (512) and is < MaxPayloadTransferSize()
  // (1024), so the payload stays open until the short continuation packet.
  const std::vector<uint8_t> part1(kBulkMaxPacketSize - 2, 0x5A);
  const std::vector<uint8_t> part2(128, 0x3C);
  CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderEof, part1));
  CompleteEndpointRequest(ZX_OK, part2);

  auto event = stream.WaitForFrame();
  ASSERT_TRUE(event.is_ok()) << event.status_string();
  EXPECT_EQ(event->frame_status, fuchsia::camera::FrameStatus::OK);
  ASSERT_LT(event->buffer_id, vmos.size());
  std::vector<uint8_t> expected;
  expected.insert(expected.end(), part1.begin(), part1.end());
  expected.insert(expected.end(), part2.begin(), part2.end());
  std::vector<uint8_t> actual(expected.size());
  ASSERT_EQ(vmos[event->buffer_id].read(actual.data(), 0, actual.size()), ZX_OK);
  EXPECT_EQ(actual, expected);
  stream.ReleaseFrame(event->buffer_id);

  WaitForPendingRequests(8);
  stream.UnbindAndShutdown();
  zx_signals_t observed = 0;
  EXPECT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
}

TEST_F(UsbVideoBulkTest, BulkResizeAndReuse) {
  // Stream 1: initial 512B allocation.
  {
    zx::eventpair client_token, server_token;
    ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
    auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
    auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));
    WaitForPendingRequests(8);
    stream_handle = {};
    zx_signals_t observed = 0;
    ASSERT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
              ZX_OK);
    WaitForPendingRequests(0);
    ExpectInFlightRequests(0);
  }

  // Stream 2: grow from 512B to 1024B (DeleteFreeRequests + AddRequests).
  driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
    env.fake_usb().SetMaxTransferSize(1024);
    env.fake_usb().SetMaxPayloadTransferSize(1024);
  });
  {
    zx::eventpair client_token, server_token;
    ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
    std::vector<zx::vmo> vmos;
    auto buffer_collection =
        CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize, 1, &vmos);
    auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));
    WaitForPendingRequests(8);
    // Verify the 8 old VMOs (0..7) were deleted and 8 new VMOs (8..15) exist.
    driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
      auto& ep = env.fake_usb().fake_endpoint(kEndpointAddress);
      for (uint64_t id = 0; id < 8; ++id) {
        EXPECT_EQ(ep.GetVmo(id).status_value(), ZX_ERR_NOT_FOUND);
      }
      for (uint64_t id = 8; id < 16; ++id) {
        EXPECT_EQ(ep.GetVmo(id).status_value(), ZX_OK);
      }
    });
    StreamClientHelper stream(std::move(stream_handle));
    ASSERT_NO_FATAL_FAILURE(StartStream(stream));

    const std::vector<uint8_t> payload(600, 0x7E);
    CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderEof, payload));
    auto event = stream.WaitForFrame();
    ASSERT_TRUE(event.is_ok()) << event.status_string();
    EXPECT_EQ(event->frame_status, fuchsia::camera::FrameStatus::OK);
    std::vector<uint8_t> actual(payload.size());
    ASSERT_EQ(vmos[event->buffer_id].read(actual.data(), 0, actual.size()), ZX_OK);
    EXPECT_EQ(actual, payload);
    stream.ReleaseFrame(event->buffer_id);
    stream.UnbindAndShutdown();
    zx_signals_t observed = 0;
    ASSERT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
              ZX_OK);
    WaitForPendingRequests(0);
    ExpectInFlightRequests(0);
  }

  // Stream 3: shrink from 1024B to 256B (reuse path with smaller send size).
  driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
    env.fake_usb().SetMaxTransferSize(256);
    env.fake_usb().SetMaxPayloadTransferSize(256);
  });
  {
    zx::eventpair client_token, server_token;
    ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
    std::vector<zx::vmo> vmos;
    auto buffer_collection =
        CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize, 1, &vmos);
    auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));
    WaitForPendingRequests(8);
    // Verify the 8 VMOs (8..15) were reused without allocating new ones.
    driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
      auto& ep = env.fake_usb().fake_endpoint(kEndpointAddress);
      for (uint64_t id = 8; id < 16; ++id) {
        EXPECT_EQ(ep.GetVmo(id).status_value(), ZX_OK);
      }
      EXPECT_EQ(ep.GetVmo(16).status_value(), ZX_ERR_NOT_FOUND);
    });
    StreamClientHelper stream(std::move(stream_handle));
    ASSERT_NO_FATAL_FAILURE(StartStream(stream));

    const std::vector<uint8_t> payload(64, 0xA5);
    CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderEof, payload));
    auto event = stream.WaitForFrame();
    ASSERT_TRUE(event.is_ok()) << event.status_string();
    EXPECT_EQ(event->frame_status, fuchsia::camera::FrameStatus::OK);
    std::vector<uint8_t> actual(payload.size());
    ASSERT_EQ(vmos[event->buffer_id].read(actual.data(), 0, actual.size()), ZX_OK);
    EXPECT_EQ(actual, payload);
    stream.ReleaseFrame(event->buffer_id);
    stream.UnbindAndShutdown();
    zx_signals_t observed = 0;
    ASSERT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
              ZX_OK);
    WaitForPendingRequests(0);
  }
}

TEST_F(UsbVideoTest, CancelAllOnCloseAndRestartStream) {
  zx::eventpair client_token1, server_token1;
  ASSERT_EQ(zx::eventpair::create(0, &client_token1, &server_token1), ZX_OK);
  auto buffer_collection1 = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle1 = CallCreateStream(std::move(buffer_collection1), std::move(server_token1));

  WaitForPendingRequests(8);
  stream_handle1 = {};

  zx_signals_t observed = 0;
  ASSERT_EQ(client_token1.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
  WaitForPendingRequests(0);
  ExpectInFlightRequests(0);

  // Restart streaming with a second CreateStream call.
  zx::eventpair client_token2, server_token2;
  ASSERT_EQ(zx::eventpair::create(0, &client_token2, &server_token2), ZX_OK);
  std::vector<zx::vmo> vmos2;
  auto buffer_collection2 =
      CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize, 1, &vmos2);
  auto stream_handle2 = CallCreateStream(std::move(buffer_collection2), std::move(server_token2));

  WaitForPendingRequests(8);
  StreamClientHelper stream2(std::move(stream_handle2));
  ASSERT_NO_FATAL_FAILURE(StartStream(stream2));

  const std::vector<uint8_t> payload = {0xDE, 0xAD, 0xBE, 0xEF};
  CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderEof, payload));
  auto event = stream2.WaitForFrame();
  ASSERT_TRUE(event.is_ok()) << event.status_string();
  EXPECT_EQ(event->frame_status, fuchsia::camera::FrameStatus::OK);
  std::vector<uint8_t> actual(payload.size());
  ASSERT_EQ(vmos2[event->buffer_id].read(actual.data(), 0, actual.size()), ZX_OK);
  EXPECT_EQ(actual, payload);
  stream2.ReleaseFrame(event->buffer_id);

  stream2.UnbindAndShutdown();
  EXPECT_EQ(client_token2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
}

TEST_F(UsbVideoTest, IoErrorRequeuesAndRecovers) {
  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  std::vector<zx::vmo> vmos;
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize, 1, &vmos);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  WaitForPendingRequests(8);
  StreamClientHelper stream(std::move(stream_handle));
  ASSERT_NO_FATAL_FAILURE(StartStream(stream));

  CompleteEndpointRequest(ZX_ERR_IO, size_t{0});
  WaitForPendingRequests(8);
  ExpectInFlightRequests(8);

  const std::vector<uint8_t> payload = {0x42, 0x43, 0x44};
  CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderEof, payload));
  auto event = stream.WaitForFrame();
  ASSERT_TRUE(event.is_ok()) << event.status_string();
  EXPECT_EQ(event->frame_status, fuchsia::camera::FrameStatus::OK);
  std::vector<uint8_t> actual(payload.size());
  ASSERT_EQ(vmos[event->buffer_id].read(actual.data(), 0, actual.size()), ZX_OK);
  EXPECT_EQ(actual, payload);
  stream.ReleaseFrame(event->buffer_id);

  stream.UnbindAndShutdown();
  zx_signals_t observed = 0;
  EXPECT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
}

TEST_F(UsbVideoTest, PayloadHeaderErrorBitSetsErrorFrame) {
  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  WaitForPendingRequests(8);
  StreamClientHelper stream(std::move(stream_handle));
  ASSERT_NO_FATAL_FAILURE(StartStream(stream));

  // Send a valid first payload (bytes_ > 0) followed by an erroneous EOF
  // payload for the same frame so VideoFrame::Release emits ERROR_FRAME.
  CompleteEndpointRequest(ZX_OK, BuildUvcPacket(0, {0x01, 0x02}));
  CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderErr |
                                                    fdescriptor::kVideoVsPayloadHeaderEof,
                                                {0x03, 0x04}));
  auto err_event = stream.WaitForFrame();
  ASSERT_TRUE(err_event.is_ok()) << err_event.status_string();
  EXPECT_EQ(err_event->frame_status, fuchsia::camera::FrameStatus::ERROR_FRAME);
  stream.ReleaseFrame(err_event->buffer_id);

  // Subsequent frame recovers cleanly.
  CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderFid |
                                                    fdescriptor::kVideoVsPayloadHeaderEof,
                                                {0x09, 0x08}));
  auto ok_event = stream.WaitForFrame();
  ASSERT_TRUE(ok_event.is_ok()) << ok_event.status_string();
  EXPECT_EQ(ok_event->frame_status, fuchsia::camera::FrameStatus::OK);
  stream.ReleaseFrame(ok_event->buffer_id);

  stream.UnbindAndShutdown();
  zx_signals_t observed = 0;
  EXPECT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
}

TEST_F(UsbVideoTest, IoNotPresentStopsRequeuingAndShutsDown) {
  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  WaitForPendingRequests(8);
  StreamClientHelper stream(std::move(stream_handle));
  ASSERT_NO_FATAL_FAILURE(StartStream(stream));

  // Complete 1 request with ZX_ERR_IO_NOT_PRESENT (not re-queued) and 1
  // request with a valid EOF frame (re-queued), leaving 7 pending requests.
  CompleteEndpointRequest(ZX_ERR_IO_NOT_PRESENT, size_t{0});
  CompleteEndpointRequest(ZX_OK,
                          BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderEof, {0x55, 0x66}));
  auto event = stream.WaitForFrame();
  ASSERT_TRUE(event.is_ok()) << event.status_string();
  EXPECT_EQ(event->frame_status, fuchsia::camera::FrameStatus::OK);
  stream.ReleaseFrame(event->buffer_id);
  WaitForPendingRequests(7);
  ExpectInFlightRequests(7);

  stream.UnbindAndShutdown();
  zx_signals_t observed = 0;
  EXPECT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
  WaitForPendingRequests(0);
  ExpectInFlightRequests(0);
}

TEST_F(UsbVideoTest, PartialAddRequestsRollsBackVmos) {
  driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
    env.fake_usb().fake_endpoint(kEndpointAddress).SetRegisterVmosLimit(3);
  });

  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  EXPECT_TRUE(IsChannelClosed(stream_handle.channel(), true));
  driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
    auto& ep = env.fake_usb().fake_endpoint(kEndpointAddress);
    for (uint64_t id = 0; id < 8; ++id) {
      EXPECT_EQ(ep.GetVmo(id).status_value(), ZX_ERR_NOT_FOUND);
    }
  });
}

TEST_F(UsbVideoTest, TransferSizeOverrunDropsPayloadAndRequeues) {
  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  std::vector<zx::vmo> vmos;
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize, 1, &vmos);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  WaitForPendingRequests(8);
  StreamClientHelper stream(std::move(stream_handle));
  ASSERT_NO_FATAL_FAILURE(StartStream(stream));

  // Send an oversized completion; UsbState::OnCompletion should drop it
  // and re-queue the request cleanly.
  CompleteEndpointRequest(ZX_OK, kIsocBandwidth + 1);
  WaitForPendingRequests(8);

  const std::vector<uint8_t> payload = {0x77, 0x88};
  CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderEof, payload));
  auto event = stream.WaitForFrame();
  ASSERT_TRUE(event.is_ok()) << event.status_string();
  EXPECT_EQ(event->frame_status, fuchsia::camera::FrameStatus::OK);
  std::vector<uint8_t> actual(payload.size());
  ASSERT_EQ(vmos[event->buffer_id].read(actual.data(), 0, actual.size()), ZX_OK);
  EXPECT_EQ(actual, payload);
  stream.ReleaseFrame(event->buffer_id);
  WaitForPendingRequests(8);

  stream.UnbindAndShutdown();
  zx_signals_t observed = 0;
  EXPECT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
}

TEST_F(UsbVideoTest, StopStreamingCancelAllIoErrorTransitionsToReadyAndSelfHeals) {
  zx::eventpair client_token1, server_token1;
  ASSERT_EQ(zx::eventpair::create(0, &client_token1, &server_token1), ZX_OK);
  auto buffer_collection1 = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle1 = CallCreateStream(std::move(buffer_collection1), std::move(server_token1));
  WaitForPendingRequests(8);

  driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
    env.fake_usb().fake_endpoint(kEndpointAddress).SetCancelAllReplyError(ZX_ERR_IO);
  });

  // Closing the stream calls StopStreaming(), which must transition to READY
  // without wedging even when CancelAll fails with ZX_ERR_IO.
  stream_handle1 = {};
  zx_signals_t observed = 0;
  ASSERT_EQ(client_token1.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);

  // Drain the 8 late completions using the driver's event-driven hook.
  WaitForPendingRequests(8);
  libsync::Completion drained;
  SetOnInFlightZero([&] { drained.Signal(); });
  for (int i = 0; i < 8; ++i) {
    CompleteEndpointRequest(ZX_ERR_CANCELED, size_t{0});
  }
  WaitForPendingRequests(0);
  drained.Wait();
  ExpectInFlightRequests(0);

  // Verify a subsequent CreateStream succeeds and delivers frames cleanly.
  zx::eventpair client_token2, server_token2;
  ASSERT_EQ(zx::eventpair::create(0, &client_token2, &server_token2), ZX_OK);
  std::vector<zx::vmo> vmos2;
  auto buffer_collection2 =
      CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize, 1, &vmos2);
  auto stream_handle2 = CallCreateStream(std::move(buffer_collection2), std::move(server_token2));
  WaitForPendingRequests(8);
  StreamClientHelper stream2(std::move(stream_handle2));
  ASSERT_NO_FATAL_FAILURE(StartStream(stream2));

  const std::vector<uint8_t> payload = {0x9A, 0xBC, 0xDE};
  CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderEof, payload));
  auto event = stream2.WaitForFrame();
  ASSERT_TRUE(event.is_ok()) << event.status_string();
  EXPECT_EQ(event->frame_status, fuchsia::camera::FrameStatus::OK);
  std::vector<uint8_t> actual(payload.size());
  ASSERT_EQ(vmos2[event->buffer_id].read(actual.data(), 0, actual.size()), ZX_OK);
  EXPECT_EQ(actual, payload);
  stream2.ReleaseFrame(event->buffer_id);

  stream2.UnbindAndShutdown();
  EXPECT_EQ(client_token2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
}

TEST_F(UsbVideoTest, CreateStreamRejectedWhileLateCompletionsDrain) {
  zx::eventpair client_token1, server_token1;
  ASSERT_EQ(zx::eventpair::create(0, &client_token1, &server_token1), ZX_OK);
  auto buffer_collection1 = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle1 = CallCreateStream(std::move(buffer_collection1), std::move(server_token1));
  WaitForPendingRequests(8);

  driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
    env.fake_usb().fake_endpoint(kEndpointAddress).SetCancelAllReplyError(ZX_ERR_IO);
  });

  stream_handle1 = {};
  zx_signals_t observed = 0;
  ASSERT_EQ(client_token1.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
  ExpectInFlightRequests(8);

  // Calling CreateStream while 8 completions remain in flight must fail
  // cleanly and close the stream/control channels without allocating new VMOs.
  zx::eventpair client_token2, server_token2;
  ASSERT_EQ(zx::eventpair::create(0, &client_token2, &server_token2), ZX_OK);
  auto buffer_collection2 = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle2 = CallCreateStream(std::move(buffer_collection2), std::move(server_token2));
  EXPECT_TRUE(IsChannelClosed(stream_handle2.channel(), true));
  EXPECT_EQ(client_token2.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
  driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
    EXPECT_EQ(env.fake_usb().fake_endpoint(kEndpointAddress).GetVmo(8).status_value(),
              ZX_ERR_NOT_FOUND);
  });

  // Drain the late completions, reconnect Control, and verify a new stream
  // works.
  ReconnectControl();
  libsync::Completion drained;
  SetOnInFlightZero([&] { drained.Signal(); });
  for (int i = 0; i < 8; ++i) {
    CompleteEndpointRequest(ZX_ERR_CANCELED, size_t{0});
  }
  WaitForPendingRequests(0);
  drained.Wait();
  ExpectInFlightRequests(0);

  zx::eventpair client_token3, server_token3;
  ASSERT_EQ(zx::eventpair::create(0, &client_token3, &server_token3), ZX_OK);
  std::vector<zx::vmo> vmos3;
  auto buffer_collection3 =
      CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize, 1, &vmos3);
  auto stream_handle3 = CallCreateStream(std::move(buffer_collection3), std::move(server_token3));
  WaitForPendingRequests(8);
  StreamClientHelper stream3(std::move(stream_handle3));
  ASSERT_NO_FATAL_FAILURE(StartStream(stream3));

  const std::vector<uint8_t> payload = {0x31, 0x41, 0x59};
  CompleteEndpointRequest(ZX_OK, BuildUvcPacket(fdescriptor::kVideoVsPayloadHeaderEof, payload));
  auto event = stream3.WaitForFrame();
  ASSERT_TRUE(event.is_ok()) << event.status_string();
  EXPECT_EQ(event->frame_status, fuchsia::camera::FrameStatus::OK);
  std::vector<uint8_t> actual(payload.size());
  ASSERT_EQ(vmos3[event->buffer_id].read(actual.data(), 0, actual.size()), ZX_OK);
  EXPECT_EQ(actual, payload);
  stream3.ReleaseFrame(event->buffer_id);

  stream3.UnbindAndShutdown();
  EXPECT_EQ(client_token3.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
}

TEST_F(UsbVideoTest, StopStreamingCancelAllIoNotPresentCleansUp) {
  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));
  WaitForPendingRequests(8);

  driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
    env.fake_usb().fake_endpoint(kEndpointAddress).SetCancelAllReplyError(ZX_ERR_IO_NOT_PRESENT);
  });

  stream_handle = {};
  zx_signals_t observed = 0;
  EXPECT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
  WaitForPendingRequests(0);
  ExpectInFlightRequests(0);
  StopDriverIfNeeded();
}

TEST_F(UsbVideoTest, EndpointDisconnectDuringStreamingDoesNotHang) {
  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  WaitForPendingRequests(8);
  driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
    env.fake_usb().fake_endpoint(kEndpointAddress).Disconnect();
  });

  stream_handle = {};
  zx_signals_t observed = 0;
  EXPECT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
  ExpectInFlightRequests(0);
  StopDriverIfNeeded();
}

TEST_F(UsbVideoTest, StopDriverWithInFlightRequests) {
  zx::eventpair client_token, server_token;
  ASSERT_EQ(zx::eventpair::create(0, &client_token, &server_token), ZX_OK);
  auto buffer_collection = CreateBufferCollection(kMaxVideoFrameSize, kMaxVideoFrameSize);
  auto stream_handle = CallCreateStream(std::move(buffer_collection), std::move(server_token));

  WaitForPendingRequests(8);
  StopDriverIfNeeded();

  driver_test_.RunInEnvironmentTypeContext([](UsbVideoTestEnvironment& env) {
    EXPECT_EQ(env.fake_usb().fake_endpoint(kEndpointAddress).pending_request_count(), 0u);
  });
  zx_signals_t observed = 0;
  EXPECT_EQ(client_token.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);
}

}  // namespace

}  // namespace camera::usb_video
