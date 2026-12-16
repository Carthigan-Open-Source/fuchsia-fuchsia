// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/camera/drivers/usb_video/tests/fake_uvc_function.h"

#include <endian.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/zx/time.h>

#include <algorithm>
#include <array>
#include <cstring>

#include <usb/descriptors.h>
#include <usb/usb.h>

namespace camera::usb_video::test {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace ffunction = fuchsia_hardware_usb_function;

namespace {

template <typename T>
void AppendBytes(std::vector<uint8_t>& out, const T& value) {
  const auto* bytes = reinterpret_cast<const uint8_t*>(&value);
  out.insert(out.end(), bytes, bytes + sizeof(T));
}

zx_status_t FidlStatus(const auto& error) {
  return error.is_framework_error() ? error.framework_error().status() : error.domain_error();
}

bool IsExpectedTeardownError(zx_status_t status) {
  return status == ZX_ERR_PEER_CLOSED || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_IO_NOT_PRESENT;
}

}  // namespace

void FakeUvcFunction::BuildDescriptors() {
  descriptors_.clear();

  // Interface Association Descriptor grouping VC and VS interfaces.
  AppendBytes(descriptors_,
              usb_interface_assoc_descriptor_t{
                  .b_length = sizeof(usb_interface_assoc_descriptor_t),
                  .b_descriptor_type =
                      fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
                  .b_first_interface = vc_iface_,
                  .b_interface_count = 2,
                  .b_function_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVideo),
                  .b_function_sub_class =
                      fidl::ToUnderlying(fdescriptor::VideoSubclass::kInterfaceCollection),
                  .b_function_protocol = 0,
                  .i_function = 0,
              });

  // VideoControl standard interface (alt 0, 0 endpoints).
  AppendBytes(descriptors_,
              usb_interface_descriptor_t{
                  .b_length = sizeof(usb_interface_descriptor_t),
                  .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
                  .b_interface_number = vc_iface_,
                  .b_alternate_setting = 0,
                  .b_num_endpoints = 0,
                  .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVideo),
                  .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::VideoSubclass::kControl),
                  .b_interface_protocol = 0,
                  .i_interface = 0,
              });

  // Class-specific VideoControl header referencing `vs_iface_`.
  const uint16_t vc_header_len = static_cast<uint16_t>(sizeof(usb_video_vc_header_desc) + 1);
  AppendBytes(
      descriptors_,
      usb_video_vc_header_desc{
          .bLength = static_cast<uint8_t>(vc_header_len),
          .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
          .bDescriptorSubtype = fidl::ToUnderlying(fdescriptor::VideoVcDescriptorSubtype::kHeader),
          .bcdUVC = htole16(0x0150),
          .wTotalLength = htole16(vc_header_len),
          .dwClockFrequency = htole32(kClockFrequency),
          .bInCollection = 1,
      });
  descriptors_.push_back(vs_iface_);

  // VideoStreaming standard interface (alt 0, 0 endpoints).
  AppendBytes(
      descriptors_,
      usb_interface_descriptor_t{
          .b_length = sizeof(usb_interface_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = vs_iface_,
          .b_alternate_setting = 0,
          .b_num_endpoints = 0,
          .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVideo),
          .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::VideoSubclass::kStreaming),
          .b_interface_protocol = 0,
          .i_interface = 0,
      });

  const uint16_t vs_total_len = static_cast<uint16_t>(
      sizeof(usb_video_vs_input_header_desc_short) + sizeof(usb_video_vs_uncompressed_format_desc) +
      sizeof(usb_video_vs_frame_desc));
  AppendBytes(descriptors_,
              usb_video_vs_input_header_desc_short{
                  .bLength = sizeof(usb_video_vs_input_header_desc_short),
                  .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
                  .bDescriptorSubtype =
                      fidl::ToUnderlying(fdescriptor::VideoVsDescriptorSubtype::kInputHeader),
                  .bNumFormats = 1,
                  .wTotalLength = htole16(vs_total_len),
                  .bEndpointAddress = ep_in_addr_,
                  .bmInfo = 0,
                  .bTerminalLink = 0,
                  .bStillCaptureMethod = 0,
                  .bTriggerSupport = 0,
                  .bTriggerUsage = 0,
                  .bControlSize = 0,
              });

  usb_video_vs_uncompressed_format_desc format_desc{
      .bLength = sizeof(usb_video_vs_uncompressed_format_desc),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType =
          fidl::ToUnderlying(fdescriptor::VideoVsDescriptorSubtype::kFormatUncompressed),
      .bFormatIndex = 1,
      .bNumFrameDescriptors = 1,
      .guidFormat = {},
      .bBitsPerPixel = 12,
      .bDefaultFrameIndex = 1,
      .bAspectRatioX = 0,
      .bAspectRatioY = 0,
      .bmInterfaceFlags = 0,
      .bCopyProtect = 0,
  };
  memcpy(format_desc.guidFormat, kUsbVideoGuidNv12Value, sizeof(format_desc.guidFormat));
  AppendBytes(descriptors_, format_desc);

  AppendBytes(descriptors_,
              usb_video_vs_frame_desc{
                  .bLength = sizeof(usb_video_vs_frame_desc),
                  .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
                  .bDescriptorSubType =
                      fidl::ToUnderlying(fdescriptor::VideoVsDescriptorSubtype::kFrameUncompressed),
                  .bFrameIndex = 1,
                  .bmCapabilities = 0,
                  .wWidth = htole16(kWidth),
                  .wHeight = htole16(kHeight),
                  .dwMinBitRate = 0,
                  .dwMaxBitRate = 0,
                  .dwMaxVideoFrameBufferSize = htole32(kMaxVideoFrameSize),
                  .dwDefaultFrameInterval = htole32(kFrameInterval),
                  .bFrameIntervalType = 0,
              });

  // VideoStreaming alternate setting 1 with isochronous IN endpoint.
  AppendBytes(
      descriptors_,
      usb_interface_descriptor_t{
          .b_length = sizeof(usb_interface_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = vs_iface_,
          .b_alternate_setting = 1,
          .b_num_endpoints = 1,
          .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVideo),
          .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::VideoSubclass::kStreaming),
          .b_interface_protocol = 0,
          .i_interface = 0,
      });

  AppendBytes(descriptors_,
              usb_endpoint_descriptor_t{
                  .b_length = sizeof(usb_endpoint_descriptor_t),
                  .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
                  .b_endpoint_address = ep_in_addr_,
                  .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous),
                  .w_max_packet_size = htole16(kMaxPacketSize),
                  .b_interval = 1,
              });
}

zx::result<> FakeUvcFunction::Start(fdf::DriverContext context) {
  zx::result client = context.incoming().Connect<ffunction::UsbFunctionService::Device>();
  if (client.is_error()) {
    fdf::error("Failed to connect to UsbFunctionService: {}", client);
    return client.take_error();
  }
  function_ = fidl::SyncClient(std::move(*client));

  zx::result ep_in = fidl::CreateEndpoints<fendpoint::Endpoint>();
  if (ep_in.is_error()) {
    return ep_in.take_error();
  }

  std::vector<ffunction::EndpointResource> endpoints;
  endpoints.emplace_back(fdescriptor::EndpointDirection::kIn, std::move(ep_in->server),
                         fendpoint::EndpointInfo::WithIsochronous({}), kMaxPacketSize);

  ffunction::UsbFunctionAllocResourcesRequest alloc_req;
  alloc_req.interface_count(2);
  alloc_req.endpoints(std::move(endpoints));

  fidl::Result alloc_result = function_->AllocResources(std::move(alloc_req));
  if (alloc_result.is_error()) {
    fdf::error("AllocResources failed: {}", alloc_result.error_value().FormatDescription());
    return zx::error(FidlStatus(alloc_result.error_value()));
  }

  const auto& resp = alloc_result.value();
  if (resp.interface_nums().size() != 2 || resp.endpoint_addrs().size() != 1) {
    fdf::error("Unexpected AllocResources counts: {} ifaces, {} eps", resp.interface_nums().size(),
               resp.endpoint_addrs().size());
    return zx::error(ZX_ERR_INTERNAL);
  }
  vc_iface_ = resp.interface_nums()[0];
  vs_iface_ = resp.interface_nums()[1];
  ep_in_addr_ = resp.endpoint_addrs()[0];

  BuildDescriptors();

  // Initialize default probe/commit controls.
  memset(&probe_commit_state_, 0, sizeof(probe_commit_state_));
  probe_commit_state_.bmHint = htole16(fdescriptor::kVideoBmHintFrameInterval);
  probe_commit_state_.bFormatIndex = 1;
  probe_commit_state_.bFrameIndex = 1;
  probe_commit_state_.dwFrameInterval = htole32(kFrameInterval);
  probe_commit_state_.dwMaxVideoFrameSize = htole32(kMaxVideoFrameSize);
  probe_commit_state_.dwMaxPayloadTransferSize = htole32(kMaxPacketSize);
  probe_commit_state_.dwClockFrequency = htole32(kClockFrequency);

  zx_status_t status = ep_in_.Init(std::move(ep_in->client), dispatcher());
  if (status != ZX_OK) {
    fdf::error("ep_in_.Init failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }
  ep_initialized_ = true;
  auto close_ep_on_error = fit::defer([this] {
    ep_in_.Close();
    ep_initialized_ = false;
  });

  if (ep_in_.AddRequests(2, kMaxPacketSize) != 2) {
    fdf::error("Failed to allocate endpoint requests");
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  zx::result iface_endpoints = fidl::CreateEndpoints<ffunction::UsbFunctionInterface>();
  if (iface_endpoints.is_error()) {
    return iface_endpoints.take_error();
  }
  binding_.emplace(dispatcher(), std::move(iface_endpoints->server), this,
                   fidl::kIgnoreBindingClosure);

  ffunction::UsbFunctionConfigureRequest config_req;
  config_req.configuration(descriptors_);
  config_req.iface(std::move(iface_endpoints->client));

  fidl::Result config_result = function_->Configure(std::move(config_req));
  if (config_result.is_error()) {
    fdf::error("Configure failed: {}", config_result.error_value().FormatDescription());
    binding_.reset();
    return zx::error(FidlStatus(config_result.error_value()));
  }

  close_ep_on_error.cancel();
  fdf::info("FakeUvcFunction started (vc={}, vs={}, ep_in=0x{:02x})", vc_iface_, vs_iface_,
            ep_in_addr_);
  return zx::ok();
}

void FakeUvcFunction::Stop(fdf::StopCompleter completer) {
  stopping_ = true;
  stopped_->store(true, std::memory_order_relaxed);
  streaming_ = false;
  frame_task_.Cancel();
  binding_.reset();
  if (!ep_initialized_) {
    completer(zx::ok());
    return;
  }
  ep_in_->CancelAll().ThenExactlyOnce([this, completer = std::move(completer)](
                                          fidl::Result<fendpoint::Endpoint::CancelAll>&) mutable {
    ep_in_.Close();
    completer(zx::ok());
  });
}

void FakeUvcFunction::Control(ControlRequest& request, ControlCompleter::Sync& completer) {
  if (stopping_) {
    completer.Reply(zx::error(ZX_ERR_CANCELED));
    return;
  }
  const auto& setup = request.setup();
  const uint8_t iface = static_cast<uint8_t>(setup.w_index() & 0xffu);
  const uint8_t selector = static_cast<uint8_t>(setup.w_value() >> 8u);
  const bool is_probe_or_commit =
      (iface == vs_iface_) &&
      (selector == fidl::ToUnderlying(fdescriptor::VideoVsControlSelector::kProbeControl) ||
       selector == fidl::ToUnderlying(fdescriptor::VideoVsControlSelector::kCommitControl));
  if (!is_probe_or_commit) {
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
    return;
  }

  const auto req_code = static_cast<fdescriptor::VideoRequest>(setup.b_request());
  if (req_code == fdescriptor::VideoRequest::kSetCur &&
      usb_request_is_out(setup.bm_request_type())) {
    const size_t copy_len = std::min(request.write().size(), sizeof(probe_commit_state_));
    if (copy_len > 0) {
      memcpy(&probe_commit_state_, request.write().data(), copy_len);
    }
    // Preserve device-negotiated frame and payload sizes.
    probe_commit_state_.dwMaxVideoFrameSize = htole32(kMaxVideoFrameSize);
    probe_commit_state_.dwMaxPayloadTransferSize = htole32(kMaxPacketSize);
    probe_commit_state_.dwClockFrequency = htole32(kClockFrequency);
    if (selector == fidl::ToUnderlying(fdescriptor::VideoVsControlSelector::kCommitControl)) {
      committed_ = true;
    }
    ffunction::UsbFunctionInterfaceControlResponse resp;
    completer.Reply(zx::ok(std::move(resp)));
    return;
  }

  if ((req_code == fdescriptor::VideoRequest::kGetCur ||
       req_code == fdescriptor::VideoRequest::kGetMin ||
       req_code == fdescriptor::VideoRequest::kGetMax ||
       req_code == fdescriptor::VideoRequest::kGetDef) &&
      usb_request_is_in(setup.bm_request_type())) {
    const size_t resp_len =
        std::min(static_cast<size_t>(setup.w_length()), sizeof(probe_commit_state_));
    std::vector<uint8_t> data(resp_len);
    if (resp_len > 0) {
      memcpy(data.data(), &probe_commit_state_, resp_len);
    }
    ffunction::UsbFunctionInterfaceControlResponse resp;
    resp.read(std::move(data));
    completer.Reply(zx::ok(std::move(resp)));
    return;
  }

  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

void FakeUvcFunction::SetConfigured(SetConfiguredRequest& request,
                                    SetConfiguredCompleter::Sync& completer) {
  if (stopping_) {
    completer.Reply(zx::error(ZX_ERR_CANCELED));
    return;
  }
  if (request.configured()) {
    if (configured_) {
      completer.Reply(zx::ok());
      return;
    }
    ffunction::EndpointConfiguration config;
    ffunction::EndpointDescriptor desc;
    desc.bm_attributes(fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous));
    desc.w_max_packet_size(kMaxPacketSize);
    desc.b_interval(1);
    config.descriptor(std::move(desc));

    fidl::Result result = function_->ConfigureEndpoint({ep_in_addr_, std::move(config)});
    if (result.is_error()) {
      fdf::error("ConfigureEndpoint failed: {}", result.error_value().FormatDescription());
      completer.Reply(zx::error(FidlStatus(result.error_value())));
      return;
    }
    configured_ = true;
    completer.Reply(zx::ok());
    return;
  }

  configured_ = false;
  committed_ = false;
  streaming_ = false;
  frame_task_.Cancel();
  ep_in_->CancelAll().ThenExactlyOnce(
      [this, stopped = stopped_, completer = completer.ToAsync()](
          fidl::Result<fendpoint::Endpoint::CancelAll>& cancel_result) mutable {
        if (stopped->load(std::memory_order_relaxed)) {
          completer.Reply(zx::error(ZX_ERR_CANCELED));
          return;
        }
        if (cancel_result.is_error() &&
            !IsExpectedTeardownError(FidlStatus(cancel_result.error_value()))) {
          fdf::warn("CancelAll failed in SetConfigured(false): {}",
                    cancel_result.error_value().FormatDescription());
        }
        if (fidl::Result disable_res = function_->DisableEndpoint({ep_in_addr_});
            disable_res.is_error() &&
            !IsExpectedTeardownError(FidlStatus(disable_res.error_value()))) {
          fdf::warn("DisableEndpoint failed in SetConfigured(false): {}",
                    disable_res.error_value().FormatDescription());
        }
        completer.Reply(zx::ok());
      });
}

void FakeUvcFunction::SetInterface(SetInterfaceRequest& request,
                                   SetInterfaceCompleter::Sync& completer) {
  if (stopping_) {
    completer.Reply(zx::error(ZX_ERR_CANCELED));
    return;
  }
  if (request.interface() == vc_iface_ && request.alt_setting() == 0) {
    completer.Reply(zx::ok());
    return;
  }
  if (request.interface() == vs_iface_ && request.alt_setting() == 0) {
    streaming_ = false;
    frame_task_.Cancel();
    ep_in_->CancelAll().ThenExactlyOnce(
        [completer = completer.ToAsync()](
            fidl::Result<fendpoint::Endpoint::CancelAll>& cancel_result) mutable {
          if (cancel_result.is_error() &&
              !IsExpectedTeardownError(FidlStatus(cancel_result.error_value()))) {
            fdf::warn("CancelAll failed in SetInterface(0): {}",
                      cancel_result.error_value().FormatDescription());
          }
          completer.Reply(zx::ok());
        });
    return;
  }
  if (request.interface() == vs_iface_ && request.alt_setting() == 1) {
    streaming_ = true;
    if (committed_) {
      QueueNextFrame();
    }
    completer.Reply(zx::ok());
    return;
  }
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

void FakeUvcFunction::handle_unknown_method(
    fidl::UnknownMethodMetadata<ffunction::UsbFunctionInterface> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  completer.Close(ZX_ERR_NOT_SUPPORTED);
}

void FakeUvcFunction::QueueNextFrame() {
  if (!streaming_) {
    return;
  }
  zx::result<> status = ep_in_.QueueFreeRequest([&](usb::FidlRequest& req) -> zx::result<> {
    std::array<uint8_t, kFramePacketBytes> packet{};
    usb_video_vs_uncompressed_payload_header header{};
    header.bHeaderLength = sizeof(usb_video_vs_uncompressed_payload_header);
    uint8_t header_flags =
        static_cast<uint8_t>(static_cast<unsigned>(fdescriptor::kVideoVsPayloadHeaderEof) |
                             static_cast<unsigned>(fdescriptor::kVideoVsPayloadHeaderPts) |
                             static_cast<unsigned>(fdescriptor::kVideoVsPayloadHeaderScr));
    if (fid_) {
      header_flags |= fdescriptor::kVideoVsPayloadHeaderFid;
    }
    header.bmHeaderInfo = header_flags;
    header.dwPresentationTime = htole32(1000u + (frame_seq_ * 33u));
    header.scrSourceTimeClock = htole32(2000u + (frame_seq_ * 33u));
    header.scrSourceClockSOFCounter = htole16(static_cast<uint16_t>(frame_seq_));
    memcpy(packet.data(), &header, sizeof(header));

    for (size_t i = 0; i < kPixelPayloadBytes; ++i) {
      packet[sizeof(header) + i] =
          static_cast<uint8_t>(((static_cast<size_t>(frame_seq_) * 37u) + i) & 0xFFu);
    }

    req.clear_buffers();
    zx::result<std::vector<size_t>> copied =
        req.CachedCopyTo(0, packet.data(), packet.size(), ep_in_.GetMapped());
    if (copied.is_error()) {
      return copied.take_error();
    }
    auto& data = req->data();
    if (!data.has_value() || data->empty()) {
      return zx::error(ZX_ERR_INTERNAL);
    }
    data->at(0).size(packet.size());
    fid_ = !fid_;
    ++frame_seq_;
    return zx::ok();
  });
  if (status.is_error() && status.status_value() != ZX_ERR_SHOULD_WAIT) {
    fdf::warn("Failed to queue UVC frame: {}", status.status_string());
  }
}

void FakeUvcFunction::InComplete(std::vector<fendpoint::Completion> completions) {
  bool sent_ok = false;
  for (auto& completion : completions) {
    if (auto& opt_req = completion.request(); opt_req.has_value()) {
      ep_in_.PutRequest(usb::FidlRequest(std::move(*opt_req)));
    }
    const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
    if (status == ZX_OK) {
      sent_ok = true;
    } else if (status != ZX_ERR_CANCELED && !(!streaming_ && status == ZX_ERR_IO_NOT_PRESENT)) {
      fdf::warn("UVC IN completion failed: {}", zx_status_get_string(status));
    }
  }
  if (streaming_ && !frame_task_.is_pending() && (sent_ok || ep_in_.RequestsFull())) {
    frame_task_.PostDelayed(dispatcher(), zx::msec(5));
  }
}

}  // namespace camera::usb_video::test

FUCHSIA_DRIVER_EXPORT2(camera::usb_video::test::FakeUvcFunction);
