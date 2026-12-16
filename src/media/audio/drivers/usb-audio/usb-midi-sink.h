// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_MIDI_SINK_H_
#define SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_MIDI_SINK_H_

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fidl/fuchsia.hardware.midi/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/devfs/cpp/connector.h>
#include <lib/driver/node/cpp/add_child.h>
#include <lib/fit/function.h>

#include <cstddef>
#include <cstdint>
#include <deque>
#include <functional>
#include <memory>
#include <optional>
#include <span>
#include <vector>

#include <usb-endpoint/usb-endpoint-client.h>

#include "usb-midi-common.h"

namespace audio {
namespace usb {

// All methods execute on the driver's default synchronized dispatcher.
class UsbMidiSink : public fidl::WireServer<fuchsia_hardware_midi::Controller>,
                    public fidl::WireServer<fuchsia_hardware_midi::Device> {
 public:
  static constexpr std::string_view kClassName = "midi";
  static constexpr size_t kWriteReqCount = 20;
  static constexpr size_t kMaxPendingWrites = kWriteReqCount;

  UsbMidiSink() = default;

  static zx::result<std::unique_ptr<UsbMidiSink>> Create(
      fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
      fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_client, int index, uint8_t ep_addr,
      size_t max_packet_size);

  void Stop(fit::callback<void()> completer);

  // For unit testing.
  bool has_session() const { return binding_.has_value(); }
  std::optional<zx_status_t> halted_status() const { return lifecycle_.halted_status(); }

  // FIDL methods.
  void OpenSession(OpenSessionRequestView request, OpenSessionCompleter::Sync& completer) override;

  void GetInfo(GetInfoCompleter::Sync& completer) final;
  void Read(ReadCompleter::Sync& completer) final;
  void Write(WriteRequestView request, WriteCompleter::Sync& completer) final;

 private:
  struct PendingWrite {
    std::vector<uint8_t> data;
    size_t offset = 0;
    WriteCompleter::Async completer;
  };

  zx_status_t Init(fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
                   fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_client, int index,
                   uint8_t ep_addr, size_t max_packet_size);
  void Serve(fidl::ServerEnd<fuchsia_hardware_midi::Controller> server);
  void WriteComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void OnEndpointUnbind(fidl::UnbindInfo info);

  zx::result<> QueueMidiMessages(std::span<const uint8_t> data, size_t* offset);
  void DrainPendingWrites();
  void FailPendingWrites(zx_status_t status);

  async_dispatcher_t* dispatcher_ = nullptr;
  fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb_client_{ZX_HANDLE_INVALID};
  uint8_t ep_addr_ = 0;
  MidiEndpointLifecycle lifecycle_;
  size_t stale_in_flight_ = 0;
  size_t stale_stall_reset_count_ = 0;
  std::deque<PendingWrite> pending_writes_;

  struct Binding {
    fidl::ServerBindingRef<fuchsia_hardware_midi::Device> binding;
    std::optional<fit::callback<void()>> stop_completer;
  };
  std::optional<Binding> binding_;

  fidl::ServerBindingGroup<fuchsia_hardware_midi::Controller> controller_bindings_;
  driver_devfs::Connector<fuchsia_hardware_midi::Controller> devfs_connector_{
      fit::bind_member<&UsbMidiSink::Serve>(this)};
  std::optional<fdf::OwnedChildNode> child_;

  // Declared last so endpoint callbacks stop and VMOs unmap before member state is destroyed.
  ::usb::EndpointClient<UsbMidiSink> ep_{::usb::EndpointType::BULK, this,
                                         std::mem_fn(&UsbMidiSink::WriteComplete)};
};

}  // namespace usb
}  // namespace audio

#endif  // SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_MIDI_SINK_H_
