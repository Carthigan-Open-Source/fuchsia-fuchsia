// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_TESTS_FAKE_USB_MIDI_FUNCTION_H_
#define SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_TESTS_FAKE_USB_MIDI_FUNCTION_H_

#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.function/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_base2.h>

#include <cstddef>
#include <cstdint>
#include <deque>
#include <functional>
#include <optional>
#include <string_view>
#include <vector>

#include <usb-endpoint/usb-endpoint-client.h>

namespace fake_usb_midi {

// Fake USB Audio/MIDI peripheral function driver for usb-virtual-bus integration
// tests. Exposes an Audio Control interface and a MIDI Streaming interface with
// one Bulk OUT endpoint and one Bulk IN endpoint, looping back received USB-MIDI
// event packets from host OUT to host IN.
class FakeUsbMidiFunction
    : public fdf::DriverBase2,
      public fidl::Server<fuchsia_hardware_usb_function::UsbFunctionInterface> {
 public:
  static constexpr std::string_view kDriverName = "fake-usb-midi-function";
  static constexpr uint16_t kMaxPacketSize = 512;
  static constexpr size_t kReqCount = 16;

  FakeUsbMidiFunction() : fdf::DriverBase2(kDriverName) {}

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
  enum class State : uint8_t {
    kUnconfigured,
    kConfigured,
    kUnconfiguring,
  };

  std::vector<uint8_t> BuildDescriptors() const;
  void QueueOutReads();
  void DrainPendingTx();
  void CancelEndpoint(::usb::EndpointClient<FakeUsbMidiFunction>& ep, bool& unbound,
                      const char* name);
  void DisableEndpoint(uint8_t addr, const char* context);
  void DisableEndpoints(const char* context);
  bool AllRequestsDrained();
  void MaybeFinishUnconfigure();
  void OutComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void InComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  fidl::SyncClient<fuchsia_hardware_usb_function::UsbFunction> function_;
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb_function::UsbFunctionInterface>> binding_;

  uint8_t ac_iface_ = 0;
  uint8_t ms_iface_ = 0;
  uint8_t ep_out_addr_ = 0;
  uint8_t ep_in_addr_ = 0;

  State state_ = State::kUnconfigured;
  bool parked_ = false;
  bool ep_out_unbound_ = false;
  bool ep_in_unbound_ = false;
  std::vector<SetConfiguredCompleter::Async> pending_unconfigure_completers_;
  std::deque<std::vector<uint8_t>> pending_tx_;

  // Declared last so callbacks stop and VMOs unmap before driver state is destroyed.
  ::usb::EndpointClient<FakeUsbMidiFunction> ep_out_{
      ::usb::EndpointType::BULK, this, std::mem_fn(&FakeUsbMidiFunction::OutComplete)};
  ::usb::EndpointClient<FakeUsbMidiFunction> ep_in_{::usb::EndpointType::BULK, this,
                                                    std::mem_fn(&FakeUsbMidiFunction::InComplete)};
};

}  // namespace fake_usb_midi

#endif  // SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_TESTS_FAKE_USB_MIDI_FUNCTION_H_
