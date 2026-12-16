// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/camera/drivers/usb_video/usb_state.h"

#include <lib/driver/logging/cpp/logger.h>
#include <lib/zircon-internal/align.h>
#include <stdlib.h>
#include <string.h>

#include <algorithm>
#include <memory>
#include <numeric>
#include <span>

#include <fbl/algorithm.h>
#include <fbl/auto_lock.h>
#include <usb/usb.h>

namespace camera::usb_video {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

static constexpr uint32_t MAX_OUTSTANDING_REQS = 8;

namespace {

// The biggest size we are allowing USB descriptor strings to be.
// Technically, the bLength field for strings is one byte, so the
// max size for any string should be 255.
static constexpr size_t kUsbDescriptorStringSize = 256;

// Extract strings from the device description.
// Strings in the usb device description are represented as indices
// into the 'strings' section at the end.  This function unpacks a specific
// string, given its index.
std::string FetchString(const usb_protocol_t& usb_proto, uint8_t description_index) {
  uint8_t str_buf[kUsbDescriptorStringSize];
  size_t buflen = sizeof(str_buf);
  uint16_t language_id = 0;
  zx_status_t res = usb_get_string_descriptor(&usb_proto, description_index, language_id,
                                              &language_id, str_buf, buflen, &buflen);
  if (res != ZX_OK) {
    return std::string();
  }

  buflen = std::min(buflen, sizeof(str_buf));
  return std::string(reinterpret_cast<char*>(str_buf), buflen);
}

void print_controls(const usb_video_vc_probe_and_commit_controls& proposal) {
  // `proposal` is a packed struct, and the fdf:: logging functions take their arguments by
  // reference, so multi-byte fields must be copied out before being logged.
  fdf::debug("bmHint 0x{:x}", uint16_t{proposal.bmHint});
  fdf::debug("bFormatIndex: {}", proposal.bFormatIndex);
  fdf::debug("bFrameIndex: {}", proposal.bFrameIndex);
  fdf::debug("dwFrameInterval: {}", uint32_t{proposal.dwFrameInterval});
  fdf::debug("dwMaxVideoFrameSize: {}", uint32_t{proposal.dwMaxVideoFrameSize});
  fdf::debug("dwMaxPayloadTransferSize: {}", uint32_t{proposal.dwMaxPayloadTransferSize});
}

zx::result<usb_video_vc_probe_and_commit_controls> ClearIfIoErrors(zx_status_t status,
                                                                   usb_protocol_t* usb) {
  if (status == ZX_ERR_IO_REFUSED || status == ZX_ERR_IO_INVALID) {
    usb_reset_endpoint(usb, 0);
  }
  fdf::error("usb_video_negotiate_probe failed: {}", zx_status_get_string(status));
  return zx::error(status);
}

// TODO(https://fxbug.dev/42055367): Use of dwMaxVideoFrameBufferSize for certain formats has been
// deprecated.  The dwMaxVideoFrameSize field obtained here should be used instead.
zx::result<usb_video_vc_probe_and_commit_controls> ProbeAndCommit(usb_protocol_t* usb,
                                                                  uint8_t iface_num,
                                                                  uint8_t format_index,
                                                                  uint8_t frame_index,
                                                                  uint32_t default_frame_interval) {
  usb_video_vc_probe_and_commit_controls proposal;
  memset(&proposal, 0, sizeof(usb_video_vc_probe_and_commit_controls));
  proposal.bmHint = fdescriptor::kVideoBmHintFrameInterval;
  proposal.bFormatIndex = format_index;

  proposal.bFrameIndex = frame_index;
  proposal.dwFrameInterval = default_frame_interval;

  zx_status_t status;

  fdf::debug("usb_video_negotiate_probe: PROBE_CONTROL SET_CUR");
  print_controls(proposal);
  // The wValue field (the fourth parameter) specifies the Control Selector
  // (in this case VideoVsControlSelector::kProbeControl) in the high byte,
  // and the low byte must be set to zero.
  // See UVC 1.5 Spec. 4.2.1 Interface Control Requests.
  status = usb_control_out(
      usb, kClassInterfaceOut, fidl::ToUnderlying(fdescriptor::VideoRequest::kSetCur),
      usb_descriptor_w_value(fdescriptor::VideoVsControlSelector::kProbeControl), iface_num,
      ZX_TIME_INFINITE, (uint8_t*)&proposal, sizeof(proposal));
  if (status != ZX_OK) {
    return ClearIfIoErrors(status, usb);
  }

  // The length of returned result varies, so zero this out before hand.
  usb_video_vc_probe_and_commit_controls result;
  memset(&result, 0, sizeof(usb_video_vc_probe_and_commit_controls));

  fdf::debug("usb_video_negotiate_probe: PROBE_CONTROL GET_CUR");
  size_t out_length;
  status =
      usb_control_in(usb, kClassInterfaceIn, fidl::ToUnderlying(fdescriptor::VideoRequest::kGetCur),
                     usb_descriptor_w_value(fdescriptor::VideoVsControlSelector::kProbeControl),
                     iface_num, ZX_TIME_INFINITE, (uint8_t*)&result, sizeof(result), &out_length);
  if (status != ZX_OK) {
    return ClearIfIoErrors(status, usb);
  }
  // Fields after dwMaxPayloadTransferSize are optional, only 26 bytes are
  // guaranteed.
  if (out_length < 26) {
    status = ZX_ERR_IO;
    return ClearIfIoErrors(status, usb);
  }
  print_controls(result);

  uint32_t dwMaxPayloadTransferSize = result.dwMaxPayloadTransferSize;

  status = usb_control_out(
      usb, kClassInterfaceOut, fidl::ToUnderlying(fdescriptor::VideoRequest::kSetCur),
      usb_descriptor_w_value(fdescriptor::VideoVsControlSelector::kCommitControl), iface_num,
      ZX_TIME_INFINITE, (uint8_t*)&result, sizeof(result));
  if (status != ZX_OK) {
    if (status == ZX_ERR_IO_REFUSED || status == ZX_ERR_IO_INVALID) {
      // clear the stall/error
      usb_reset_endpoint(usb, 0);
    }
    fdf::error("usb_video_negotiate_commit failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }
  ZX_DEBUG_ASSERT(result.dwMaxPayloadTransferSize == dwMaxPayloadTransferSize);

  return zx::ok(result);
}

usb::EndpointType ToUsbEndpointType(fdescriptor::EndpointType ep_type) {
  switch (ep_type) {
    case fdescriptor::EndpointType::kControl:
      return usb::EndpointType::CONTROL;
    case fdescriptor::EndpointType::kBulk:
      return usb::EndpointType::BULK;
    case fdescriptor::EndpointType::kIsochronous:
      return usb::EndpointType::ISOCHRONOUS;
    case fdescriptor::EndpointType::kInterrupt:
      return usb::EndpointType::INTERRUPT;
    default:
      return usb::EndpointType::UNKNOWN;
  }
}

}  // namespace

// static
std::string UsbState::State2String(UsbState::StreamingState state) {
  switch (state) {
    case UsbState::StreamingState::STOPPED:
      return "STOPPED";
    case UsbState::StreamingState::READY:
      return "READY";
    case UsbState::StreamingState::STREAMING:
      return "STREAMING";
    case UsbState::StreamingState::STOPPING:
      return "STOPPING";
  }
  return "INVALID STATE";
}

const UsbDeviceInfo UsbState::GetDeviceInfo() const {
  usb_device_descriptor_t usb_dev_desc;
  UsbDeviceInfo device_info;
  // Fetch our top level device descriptor, so we know stuff like the values
  // of our VID/PID.
  usb_get_device_descriptor(&usb_, &usb_dev_desc);
  device_info.vendor_id = usb_dev_desc.id_vendor;
  device_info.product_id = usb_dev_desc.id_product;
  // Attempt to fetch the string descriptors for our manufacturer name,
  // product name, and serial number.
  if (usb_dev_desc.i_manufacturer) {
    device_info.manufacturer = FetchString(usb_, usb_dev_desc.i_manufacturer);
  }

  if (usb_dev_desc.i_product) {
    device_info.product_name = FetchString(usb_, usb_dev_desc.i_product);
  }

  if (usb_dev_desc.i_serial_number) {
    device_info.serial_number = FetchString(usb_, usb_dev_desc.i_serial_number);
  }
  return device_info;
}

UsbState::UsbState(usb_protocol_t usb, StreamingSetting settings)
    : usb_(usb),
      usb_ep_addr_(settings.input_header.bEndpointAddress),
      iface_num_(settings.vs_interface.b_interface_number),
      dev_clock_frequency_hz_(settings.hw_clock_frequency),
      streaming_settings_(std::move(settings)),
      ep_(ToUsbEndpointType(streaming_settings_.endpoint_settings.empty()
                                ? fdescriptor::EndpointType::kBulk
                                : streaming_settings_.endpoint_settings[0].ep_type),
          this, std::mem_fn(&UsbState::OnCompletion)) {}

zx_status_t UsbState::Init(fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_fidl,
                           async_dispatcher_t* dispatcher) {
  zx_status_t status = ep_.Init(usb_ep_addr_, usb_fidl, dispatcher);
  if (status != ZX_OK) {
    return status;
  }
  ep_.SetOnUnbind([this](fidl::UnbindInfo info) {
    fbl::AutoLock lock(&lock_);
    if (streaming_state_ == StreamingState::STREAMING ||
        (info.status() != ZX_ERR_PEER_CLOSED && info.status() != ZX_ERR_CANCELED &&
         info.status() != ZX_OK)) {
      fdf::warn("USB endpoint unbound: {}", info.FormatDescription());
    }
    ep_unbound_ = true;
    drain_completion_.Signal();
  });
  return ZX_OK;
}

void UsbState::Close() { ep_.Close(); }

zx_status_t UsbState::PrepareRequest(usb::FidlRequest& req, size_t transfer_size) {
  req.clear_buffers();
  auto& data = req->data();
  if (!data.has_value() || data->empty()) {
    return ZX_ERR_INTERNAL;
  }
  data->at(0).size(transfer_size);
  return ZX_OK;
}

zx_status_t UsbState::StartStreaming(RequestCompleteCallback req_callback) {
  fbl::AutoLock lock(&lock_);
  // We should never receive commands while in the STOPPING state.
  // We consider it an error to call StartStreaming while already streaming.
  if (streaming_state_ != StreamingState::READY) {
    if (streaming_state_ == StreamingState::STOPPED) {
      fdf::error("SetFormat must be called before streaming can start.");
    } else {
      fdf::error(
          "StartStreaming is only allowed while UsbState is in READY state. Current state: {}",
          State2String(streaming_state_));
    }
    return ZX_ERR_BAD_STATE;
  }
  if (ep_unbound_) {
    fdf::error("Cannot start streaming: USB endpoint is unbound.");
    return ZX_ERR_BAD_STATE;
  }
  if (in_flight_requests_ != 0) {
    fdf::error("Cannot start streaming with {} in-flight requests.", in_flight_requests_);
    return ZX_ERR_BAD_STATE;
  }
  if (allocated_req_count_ == 0) {
    fdf::error("Cannot start streaming: no allocated requests.");
    return ZX_ERR_BAD_STATE;
  }

  fdf::debug("UsbVideoStream::usb_set_interface");
  zx_status_t status = usb_set_interface(&usb_, iface_num_, alt_setting_);
  if (status != ZX_OK) {
    return status;
  }

  std::vector<usb::FidlRequest> reqs;
  reqs.reserve(allocated_req_count_);
  auto return_reqs = [&] {
    for (auto& r : reqs) {
      ep_.PutRequest(std::move(r));
    }
    usb_set_interface(&usb_, iface_num_, 0);
  };
  for (size_t i = 0; i < allocated_req_count_; ++i) {
    std::optional<usb::FidlRequest> req = ep_.GetRequest();
    if (!req.has_value()) {
      fdf::error("Missing free USB request ({}/{})", i, allocated_req_count_);
      return_reqs();
      return ZX_ERR_BAD_STATE;
    }
    zx_status_t prep_status = PrepareRequest(*req, send_req_size_);
    if (prep_status == ZX_OK) {
      // Flush/invalidate initial IN buffers once before queuing; subsequent
      // CachedCopyFrom calls in OnCompletion invalidate read ranges.
      prep_status = req->CacheFlushInvalidate(ep_.GetMapped());
    }
    if (prep_status != ZX_OK) {
      fdf::error("PrepareRequest failed: {}", zx_status_get_string(prep_status));
      ep_.PutRequest(std::move(*req));
      return_reqs();
      return prep_status;
    }
    reqs.push_back(std::move(*req));
  }

  req_callback_ = std::move(req_callback);
  streaming_state_ = StreamingState::STREAMING;
  in_flight_requests_ = reqs.size();

  fidl::OneWayStatus queue_status = ep_.QueueRequests(std::move(reqs));
  if (!queue_status.ok()) {
    fdf::error("Failed to queue USB requests: {}", queue_status.FormatDescription());
    in_flight_requests_ = 0;
    streaming_state_ = StreamingState::READY;
    req_callback_ = nullptr;
    usb_set_interface(&usb_, iface_num_, 0);
    return queue_status.status();
  }
  return ZX_OK;
}

zx_status_t UsbState::StopStreaming() {
  bool need_cancel = false;
  {
    fbl::AutoLock lock(&lock_);
    if (streaming_state_ != StreamingState::STREAMING) {
      if (streaming_state_ == StreamingState::STOPPING) {
        fdf::error("Detected temporary STOPPING state while calling StopStreaming.");
      } else {
        // streaming_state_ == STOPPED or READY
        fdf::error("Called StopStreaming, but stream was in state:{}.",
                   State2String(streaming_state_));
      }
      return ZX_ERR_BAD_STATE;
    }
    // We can now assume that our current state is STREAMING.
    // Set the temporary state STOPPING to prevent concurrent state changes.
    streaming_state_ = StreamingState::STOPPING;
    need_cancel = (in_flight_requests_ > 0 && !ep_unbound_);
    if (need_cancel) {
      drain_completion_.Reset();
    }
  }  // Release lock before blocking on CancelAll and completion drain.

  zx_status_t cancel_status = ZX_OK;
  std::string cancel_err_desc;
  bool endpoint_gone = false;
  if (need_cancel) {
    auto cancel_res = ep_.client().wire_sync()->CancelAll();
    if (cancel_res.ok() && cancel_res->is_ok()) {
      drain_completion_.Wait();
    } else if (!cancel_res.ok()) {
      endpoint_gone = true;
      cancel_err_desc = cancel_res.FormatDescription();
    } else if (cancel_res->error_value() == ZX_ERR_IO_NOT_PRESENT) {
      endpoint_gone = true;
      cancel_err_desc = "ZX_ERR_IO_NOT_PRESENT";
    } else {
      cancel_status = cancel_res->error_value();
    }
  }

  fit::closure zero_cb;
  {
    fbl::AutoLock lock(&lock_);
    ZX_ASSERT_MSG(streaming_state_ == StreamingState::STOPPING,
                  "Error: The streaming state changed unexpectedly from STOPPING during "
                  "StopStreaming()");
    req_callback_ = nullptr;
    streaming_state_ = StreamingState::READY;
    if (in_flight_requests_ > 0) {
      if (ep_unbound_ || endpoint_gone) {
        fdf::warn("Endpoint gone ({}) with {} in-flight requests; resetting count.",
                  cancel_err_desc.empty() ? "unbound" : cancel_err_desc, in_flight_requests_);
        in_flight_requests_ = 0;
        ep_unbound_ = true;
        zero_cb = std::move(on_in_flight_zero_for_test_);
      } else {
        fdf::warn("CancelAll failed ({}) with {} in-flight requests remaining.",
                  zx_status_get_string(cancel_status), in_flight_requests_);
        usb_set_interface(&usb_, iface_num_, 0);
        return cancel_status != ZX_OK ? cancel_status : ZX_ERR_INTERNAL;
      }
    } else {
      fdf::debug("setting video buffer as stopped");
    }

    usb_set_interface(&usb_, iface_num_, 0);
  }
  if (zero_cb) {
    zero_cb();
  }
  return ZX_OK;
}

UsbState::~UsbState() {}

zx_status_t UsbState::Allocate(uint64_t size, fdescriptor::EndpointType ep_type) {
  if (size == 0) {
    return ZX_ERR_INVALID_ARGS;
  }
  const uint64_t req_size = size;
  bool need_delete = false;
  {
    fbl::AutoLock lock(&lock_);
    if (streaming_state_ != StreamingState::STOPPED && streaming_state_ != StreamingState::READY) {
      fdf::error("Failed to allocate usb requests because state != STOPPED or READY");
      return ZX_ERR_BAD_STATE;
    }
    if (ep_unbound_) {
      fdf::error("Failed to allocate usb requests: USB endpoint is unbound.");
      return ZX_ERR_IO_NOT_PRESENT;
    }
    if (in_flight_requests_ > 0) {
      fdf::error("Failed to allocate usb requests with {} in-flight requests.",
                 in_flight_requests_);
      return ZX_ERR_BAD_STATE;
    }
    if (allocated_req_size_ >= req_size) {
      send_req_size_ = req_size;
      fdf::debug("reusing allocated usb requests. had {}, needed {}", allocated_req_size_,
                 req_size);
      return ZX_OK;
    }

    // Allocate to the maximum isochronous bandwidth on first allocation to
    // avoid re-allocating across alternate settings.
    if ((ep_type == fdescriptor::EndpointType::kIsochronous) && (allocated_req_size_ == 0)) {
      for (const auto& setting : streaming_settings_.endpoint_settings) {
        if (setting.isoc_bandwidth > size) {
          size = setting.isoc_bandwidth;
        }
      }
    }

    if (allocated_req_count_ > 0) {
      need_delete = true;
      allocated_req_count_ = 0;
      allocated_req_size_ = 0;
      send_req_size_ = 0;
    }
  }  // Release lock before blocking on synchronous endpoint FIDL calls.

  // Delete any existing pooled requests when growing bulk request buffers.
  if (need_delete) {
    zx_status_t del_status = ep_.DeleteFreeRequests();
    if (del_status != ZX_OK) {
      fdf::warn("DeleteFreeRequests failed: {}", zx_status_get_string(del_status));
    }
  }

  fdf::debug("allocating {} usb requests of size {}", MAX_OUTSTANDING_REQS, size);
  size_t added = ep_.AddRequests(MAX_OUTSTANDING_REQS, size);
  if (added != MAX_OUTSTANDING_REQS) {
    fdf::error("ep_.AddRequests({}, {}) only added {}", MAX_OUTSTANDING_REQS, size, added);
    zx_status_t del_status = ep_.DeleteFreeRequests();
    if (del_status != ZX_OK) {
      fdf::warn("DeleteFreeRequests rollback failed: {}", zx_status_get_string(del_status));
    }
    fbl::AutoLock lock(&lock_);
    allocated_req_count_ = 0;
    allocated_req_size_ = 0;
    return ZX_ERR_NO_MEMORY;
  }

  bool unbound_during_alloc = false;
  {
    fbl::AutoLock lock(&lock_);
    if (ep_unbound_) {
      unbound_during_alloc = true;
      allocated_req_count_ = 0;
      allocated_req_size_ = 0;
      send_req_size_ = 0;
    } else {
      allocated_req_size_ = size;
      allocated_req_count_ = added;
      send_req_size_ = req_size;
    }
  }
  if (unbound_during_alloc) {
    fdf::error("Failed to allocate usb requests: USB endpoint unbound during allocation.");
    zx_status_t del_status = ep_.DeleteFreeRequests();
    if (del_status != ZX_OK) {
      fdf::warn("DeleteFreeRequests cleanup after unbind failed: {}",
                zx_status_get_string(del_status));
    }
    return ZX_ERR_IO_NOT_PRESENT;
  }
  return ZX_OK;
}

zx_status_t UsbState::SetFormat(fuchsia::camera::VideoFormat video_format) {
  {
    fbl::AutoLock lock(&lock_);
    // We should never receive commands while in the STOPPING state.
    if (streaming_state_ == StreamingState::STOPPING) {
      fdf::error("SetFormat called while while UsbState is in temporary Stopping state.");
      return ZX_ERR_BAD_STATE;
    }
    // We do not allow changing formats while streaming.
    if (streaming_state_ == StreamingState::STREAMING) {
      fdf::error("cannot set video format while streaming is not stopped");
      return ZX_ERR_BAD_STATE;
    }
    if (ep_unbound_) {
      fdf::error("cannot set video format while USB endpoint is unbound.");
      return ZX_ERR_IO_NOT_PRESENT;
    }
    if (in_flight_requests_ > 0) {
      fdf::error("cannot set video format with {} in-flight requests.", in_flight_requests_);
      return ZX_ERR_BAD_STATE;
    }
  }
  // Convert from the client's video format proto to the device driver format
  // and frame descriptors.
  auto match = std::find_if(streaming_settings_.formats.begin(), streaming_settings_.formats.end(),
                            [video_format](const UvcFormat& f) { return f == video_format; });
  if (match == streaming_settings_.formats.end()) {
    fdf::error("could not find a mapping for the requested format");
    return ZX_ERR_NOT_FOUND;
  }

  // Now push the settings to the usb device:
  fdf::debug("trying format {}, frame desc {}", match->format_index, match->frame_index);
  auto negotiation_result = ProbeAndCommit(&usb_, iface_num_, match->format_index,
                                           match->frame_index, match->default_frame_interval);
  if (negotiation_result.is_error()) {
    return negotiation_result.error_value();
  }

  // Now, find a stream setting that will support the config we just committed.
  // TODO(jocelyndang): we should calculate this ourselves instead
  // of reading the reported value, as it is incorrect in some devices.
  uint32_t required_bandwidth = negotiation_result->dwMaxPayloadTransferSize;

  const StreamingEndpointSetting* best_setting = nullptr;
  // Find a setting that supports the required bandwidth.
  for (const auto& setting : streaming_settings_.endpoint_settings) {
    // For bulk transfers, we use the first (and only) setting.
    if (setting.ep_type == fdescriptor::EndpointType::kBulk ||
        setting.isoc_bandwidth >= required_bandwidth) {
      best_setting = &setting;
      break;
    }
  }
  if (!best_setting) {
    fdf::error("could not find a setting with bandwidth >= {}", required_bandwidth);
    return ZX_ERR_NOT_SUPPORTED;
  }

  uint64_t allocate_req_size = best_setting->isoc_bandwidth;
  if (best_setting->ep_type == fdescriptor::EndpointType::kBulk) {
    // Cap bulk per-request buffers to 512 KiB so 8 outstanding requests fit
    // within EndpointServer::RegisterVmos's 4 MiB per-endpoint quota.
    constexpr uint64_t kMaxBulkReqSize = 512ULL * 1024;
    allocate_req_size = std::min(
        {usb_get_max_transfer_size(&usb_, usb_ep_addr_),
         static_cast<uint64_t>(negotiation_result->dwMaxPayloadTransferSize), kMaxBulkReqSize});
  }
  auto status = Allocate(allocate_req_size, best_setting->ep_type);
  if (status == ZX_OK) {
    bool unbound = false;
    {
      fbl::AutoLock lock(&lock_);
      if (ep_unbound_) {
        unbound = true;
        allocated_req_count_ = 0;
        allocated_req_size_ = 0;
        send_req_size_ = 0;
      } else {
        // We're now configured for a specific setting, save that:
        alt_setting_ = best_setting->alt_setting;
        negotiation_result_ = *negotiation_result;
        ep_type_ = best_setting->ep_type;

        // dwClockFrequency is an optional field of the negotiation.
        // Use it if present.
        if (negotiation_result->dwClockFrequency != 0) {
          dev_clock_frequency_hz_ = negotiation_result->dwClockFrequency;
        }
        streaming_state_ = StreamingState::READY;
      }
    }
    if (unbound) {
      fdf::error("cannot set video format while USB endpoint is unbound.");
      zx_status_t del_status = ep_.DeleteFreeRequests();
      if (del_status != ZX_OK) {
        fdf::warn("DeleteFreeRequests cleanup after unbind failed: {}",
                  zx_status_get_string(del_status));
      }
      return ZX_ERR_IO_NOT_PRESENT;
    }
  }
  return status;
}

void UsbState::OnCompletion(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
  fit::closure zero_cb;
  {
    fbl::AutoLock lock(&lock_);
    std::vector<usb::FidlRequest> to_requeue;
    to_requeue.reserve(completions.size());

    for (auto& completion : completions) {
      auto& opt_req = completion.request();
      if (!opt_req.has_value()) {
        fdf::warn("USB completion missing request (status={}).",
                  zx_status_get_string(completion.status().value_or(ZX_ERR_INTERNAL)));
        if (in_flight_requests_ > 0) {
          --in_flight_requests_;
        }
        if (streaming_state_ == StreamingState::STOPPING && in_flight_requests_ == 0) {
          drain_completion_.Signal();
        }
        continue;
      }
      usb::FidlRequest req(std::move(*opt_req));
      zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
      size_t actual = completion.transfer_size().value_or(0);

      if (streaming_state_ != StreamingState::STREAMING) {
        ep_.PutRequest(std::move(req));
        if (in_flight_requests_ > 0) {
          --in_flight_requests_;
        }
        if (streaming_state_ == StreamingState::STOPPING && in_flight_requests_ == 0) {
          drain_completion_.Signal();
        }
        continue;
      }

      if (status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_CANCELED ||
          status == ZX_ERR_BAD_STATE || status == ZX_ERR_IO_REFUSED || ep_unbound_) {
        ep_.PutRequest(std::move(req));
        if (in_flight_requests_ > 0) {
          --in_flight_requests_;
        }
        continue;
      }

      if (status == ZX_OK && actual > 0) {
        if (actual > send_req_size_ || actual > req.length()) {
          fdf::error("USB completion transfer_size {} exceeds bounds (send_size={}, req_len={})",
                     actual, send_req_size_, req.length());
        } else {
          std::vector<uint8_t> data(actual);
          auto copy_res = req.CachedCopyFrom(0, std::span<uint8_t>(data), ep_.GetMapped());
          if (copy_res.is_error()) {
            fdf::error("CachedCopyFrom failed: {}", copy_res.status_string());
          } else if (size_t copied = std::accumulate(copy_res->begin(), copy_res->end(), size_t{0});
                     copied != actual) {
            fdf::error("CachedCopyFrom short copy: copied {} != actual {}", copied, actual);
          } else if (req_callback_) {
            req_callback_(std::move(data));
          }
        }
      }

      zx_status_t prep_status = PrepareRequest(req, send_req_size_);
      if (prep_status != ZX_OK) {
        fdf::error("PrepareRequest failed: {}", zx_status_get_string(prep_status));
        ep_.PutRequest(std::move(req));
        if (in_flight_requests_ > 0) {
          --in_flight_requests_;
        }
      } else {
        to_requeue.push_back(std::move(req));
      }
    }

    if (!to_requeue.empty()) {
      size_t count = to_requeue.size();
      fidl::OneWayStatus q_status = ep_.QueueRequests(std::move(to_requeue));
      if (!q_status.ok()) {
        fdf::error("Failed to re-queue USB requests: {}", q_status.FormatDescription());
        in_flight_requests_ = (in_flight_requests_ >= count) ? (in_flight_requests_ - count) : 0;
      }
    }

    if (in_flight_requests_ == 0) {
      zero_cb = std::move(on_in_flight_zero_for_test_);
    }
  }
  if (zero_cb) {
    zero_cb();
  }
}

}  // namespace camera::usb_video
