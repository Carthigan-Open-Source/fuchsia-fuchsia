// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CAMERA_DRIVERS_USB_VIDEO_USB_STATE_H_
#define SRC_CAMERA_DRIVERS_USB_VIDEO_USB_STATE_H_

#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>

#include <cstdint>
#include <functional>
#include <memory>
#include <optional>
#include <vector>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/usb.h>

#include "src/camera/drivers/usb_video/descriptors.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace camera::usb_video {

struct UsbVideoTestPeer;

// Information about the vendor and product that can be gleaned from the USB
// descriptor.
struct UsbDeviceInfo {
  uint16_t vendor_id;
  uint16_t product_id;
  std::string manufacturer;
  std::string product_name;
  std::string serial_number;
};

// In this case, a "stream" is defined as a series of calls to the request
// callback provided by the StartStreaming function. Each call contains the
// completion status and payload bytes received from the USB endpoint.
// The UVC payload header at the start of the payload bytes indicates which
// video frame is being filled.
// State machine for UsbState:
//  STOPPED --- <SetFormat> ---> READY   <------
//                                 |         STOPPING (temporary)
//                        <StartStreaming>      |
//                                |         <StopStreaming>
//                               \|/            |
//                             STREAMING -------^
//
// Here are the allowed state transitions.
// Cells marked with ERROR will return an error if attempted, but
// will not result in a state transition.
//                    Initial State
//               | STOPPED |   READY   | STREAMING | STOPPING
// SetFormat     |  READY  |   READY   |   Error!  |  Error!
// StartStreaming|  Error! | STREAMING |   Error!  |  Error!
// StopStreaming |  Error! |   Error!  | STOPPING  |  Error!
//
// The STOPPING state is a temporary state that transitions to
// READY when stopping is complete.
class UsbState {
 public:
  using RequestCompleteCallback = fit::function<void(std::vector<uint8_t> data)>;

  UsbState(usb_protocol_t usb, StreamingSetting settings);

  // Connects |ep_| to the parent USB FIDL endpoint on |dispatcher|.
  zx_status_t Init(fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_fidl,
                   async_dispatcher_t* dispatcher) __TA_EXCLUDES(lock_);

  // Closes the FIDL endpoint client and drains in-flight endpoint callbacks.
  void Close() __TA_EXCLUDES(lock_);

  // Requests the device use the given format and frame descriptor,
  // then finds a streaming setting that supports the required
  // data throughput.
  // If successful, sets the initial state of the stream configuration
  // related fields, and reallocates usb requests if necessary.
  // Otherwise an error will be returned and the caller should try
  // again with a different set of inputs.
  //
  // frame_desc may be NULL for non frame based formats.
  // Return: on success, returns the configuration that has been set.
  zx_status_t SetFormat(fuchsia::camera::VideoFormat video_format) __TA_EXCLUDES(lock_);

  zx_status_t StartStreaming(RequestCompleteCallback req_callback) __TA_EXCLUDES(lock_);

  zx_status_t StopStreaming() __TA_EXCLUDES(lock_);

  const UsbDeviceInfo GetDeviceInfo() const;

  const std::vector<UvcFormat>& GetUvcFormats() const { return streaming_settings_.formats; }

  uint32_t ClockFrequencyHz() const { return dev_clock_frequency_hz_; }

  // These functions can only be called when a format has been set:
  uint32_t MaxFrameSize() const __TA_EXCLUDES(lock_) {
    fbl::AutoLock lock(&lock_);
    ZX_ASSERT(streaming_state_ != StreamingState::STOPPED);
    return negotiation_result_->dwMaxVideoFrameSize;
  }

  // The number of bytes to request in a USB request to a streaming endpoint.
  // This should be equal or less than allocated_req_size_.
  // Can only be called after format has been set
  uint64_t RequestSize() const __TA_EXCLUDES(lock_) {
    fbl::AutoLock lock(&lock_);
    ZX_ASSERT(streaming_state_ != StreamingState::STOPPED);
    return send_req_size_;
  }

  // Can only be called after format has been set
  uint32_t MaxPayloadTransferSize() const __TA_EXCLUDES(lock_) {
    fbl::AutoLock lock(&lock_);
    ZX_ASSERT(streaming_state_ != StreamingState::STOPPED);
    return negotiation_result_->dwMaxPayloadTransferSize;
  }

  // Can only be called after format has been set
  fdescriptor::EndpointType EndpointType() const __TA_EXCLUDES(lock_) {
    fbl::AutoLock lock(&lock_);
    ZX_ASSERT(streaming_state_ != StreamingState::STOPPED);
    return ep_type_;
  }

  uint64_t GetHostSOF() const { return usb_get_current_frame(&usb_); }

  ~UsbState();

 private:
  friend class UsbVideoStream;
  friend struct UsbVideoTestPeer;

  void set_on_in_flight_zero_for_test(fit::closure cb) __TA_EXCLUDES(lock_) {
    fit::closure immediate;
    {
      fbl::AutoLock lock(&lock_);
      if (in_flight_requests_ == 0) {
        immediate = std::move(cb);
      } else {
        on_in_flight_zero_for_test_ = std::move(cb);
      }
    }
    if (immediate) {
      immediate();
    }
  }

  size_t in_flight_requests_for_test() const __TA_EXCLUDES(lock_) {
    fbl::AutoLock lock(&lock_);
    return in_flight_requests_;
  }
  // Allocates or reuses endpoint requests of the specified transfer size.
  // The current streaming state must be StreamingState::STOPPED or READY.
  zx_status_t Allocate(uint64_t size, fdescriptor::EndpointType ep_type) __TA_EXCLUDES(lock_);

  static zx_status_t PrepareRequest(usb::FidlRequest& req, size_t transfer_size);

  // Processes completed endpoint requests, invokes |req_callback_|, and
  // re-queues requests while streaming.
  void OnCompletion(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions)
      __TA_EXCLUDES(lock_);

  enum class StreamingState {
    STOPPED,
    READY,
    STREAMING,
    STOPPING,
  };
  static std::string State2String(UsbState::StreamingState state);

  // Threading concerns:
  // There are two dispatchers that alter the state of this class.
  // 1) The single-threaded fidl dispatcher started by UsbVideoStream.
  //    This dispatcher may call all the public methods, three of which are
  //    not const: SetFormat, StartStreaming, StopStreaming.
  //    Each of these changes the streaming_state_ and request tracking.
  // 2) The FIDL endpoint dispatcher.
  //    This dispatcher may call OnCompletion and the unbind handler, which
  //    access streaming_state_ and request tracking.
  //
  // Therefore, to prevent concurrent access, the lock_ mutex guards
  // streaming_state_, ep_unbound_, and request tracking.
  mutable fbl::Mutex lock_;
  usb_protocol_t usb_;
  uint8_t usb_ep_addr_ = 0;
  uint8_t iface_num_ = 0;

  // These variables are set by SetFormat().
  std::optional<usb_video_vc_probe_and_commit_controls> negotiation_result_ = std::nullopt;
  uint8_t alt_setting_ = 0;
  fdescriptor::EndpointType ep_type_ = fdescriptor::EndpointType::kControl;

  // The frequency given by the control header:
  uint32_t dev_clock_frequency_hz_ = 0;
  StreamingSetting streaming_settings_;
  StreamingState streaming_state_ __TA_GUARDED(lock_) = StreamingState::STOPPED;

  // Size of underlying VMO backing the USB request.
  uint64_t allocated_req_size_ = 0;
  uint64_t send_req_size_ = 0;

  RequestCompleteCallback req_callback_ __TA_GUARDED(lock_);
  size_t allocated_req_count_ __TA_GUARDED(lock_) = 0;
  size_t in_flight_requests_ __TA_GUARDED(lock_) = 0;
  bool ep_unbound_ __TA_GUARDED(lock_) = false;
  libsync::Completion drain_completion_;
  fit::closure on_in_flight_zero_for_test_ __TA_GUARDED(lock_);
  usb::EndpointClient<UsbState> ep_;
};

}  // namespace camera::usb_video

#endif  // SRC_CAMERA_DRIVERS_USB_VIDEO_USB_STATE_H_
