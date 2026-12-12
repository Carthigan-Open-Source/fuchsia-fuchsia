// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CAMERA_DRIVERS_USB_VIDEO_TESTS_FAKE_UVC_FUNCTION_H_
#define SRC_CAMERA_DRIVERS_USB_VIDEO_TESTS_FAKE_UVC_FUNCTION_H_

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.function/cpp/fidl.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/component/cpp/driver_base2.h>

#include <atomic>
#include <cstdint>
#include <functional>
#include <memory>
#include <optional>
#include <vector>

#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/video.h>

#include "src/camera/drivers/usb_video/tests/fake_uvc_constants.h"

namespace camera::usb_video::test {

// Fake USB Video Class peripheral function driver for usb-virtual-bus
// integration tests. Exposes a VC + VS interface association with an
// isochronous IN streaming endpoint and streams deterministic UVC frames.
class FakeUvcFunction : public fdf::DriverBase2,
                        public fidl::Server<fuchsia_hardware_usb_function::UsbFunctionInterface> {
 public:
  static constexpr std::string_view kDriverName = "fake_uvc_function";
  static constexpr uint16_t kMaxPacketSize = 512;
  static constexpr uint32_t kClockFrequency = 1000000;
  static constexpr size_t kFramePacketBytes =
      sizeof(usb_video_vs_uncompressed_payload_header) + kPixelPayloadBytes;

  FakeUvcFunction() : fdf::DriverBase2(kDriverName) {}

  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  // fuchsia_hardware_usb_function::UsbFunctionInterface implementation.
  void Control(ControlRequest& request, ControlCompleter::Sync& completer) override;
  void SetConfigured(SetConfiguredRequest& request,
                     SetConfiguredCompleter::Sync& completer) override;
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override;
  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_hardware_usb_function::UsbFunctionInterface> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override;

 private:
  void BuildDescriptors();
  void QueueNextFrame();
  void InComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  fidl::SyncClient<fuchsia_hardware_usb_function::UsbFunction> function_;
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb_function::UsbFunctionInterface>> binding_;
  usb::EndpointClient<FakeUvcFunction> ep_in_{usb::EndpointType::ISOCHRONOUS, this,
                                              std::mem_fn(&FakeUvcFunction::InComplete)};
  bool ep_initialized_ = false;
  bool stopping_ = false;
  std::shared_ptr<std::atomic<bool>> stopped_ = std::make_shared<std::atomic<bool>>(false);

  uint8_t vc_iface_ = 0;
  uint8_t vs_iface_ = 0;
  uint8_t ep_in_addr_ = 0;
  std::vector<uint8_t> descriptors_;

  usb_video_vc_probe_and_commit_controls probe_commit_state_{};
  bool configured_ = false;
  bool committed_ = false;
  bool streaming_ = false;
  bool fid_ = false;
  uint32_t frame_seq_ = 0;
  async::TaskClosureMethod<FakeUvcFunction, &FakeUvcFunction::QueueNextFrame> frame_task_{this};
};

}  // namespace camera::usb_video::test

#endif  // SRC_CAMERA_DRIVERS_USB_VIDEO_TESTS_FAKE_UVC_FUNCTION_H_
