// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_MIDI_SOURCE_H_
#define SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_MIDI_SOURCE_H_

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <fidl/fuchsia.hardware.midi/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/devfs/cpp/connector.h>
#include <lib/driver/node/cpp/add_child.h>
#include <lib/fit/function.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <functional>
#include <memory>
#include <optional>
#include <vector>

#include <usb-endpoint/usb-endpoint-client.h>

#include "usb-midi-common.h"

namespace audio {
namespace usb {

// All methods execute on the driver's default synchronized dispatcher.
class UsbMidiSource : public fidl::WireServer<fuchsia_hardware_midi::Controller>,
                      public fidl::WireServer<fuchsia_hardware_midi::Device> {
 public:
  static constexpr std::string_view kClassName = "midi";
  static constexpr size_t kReadReqCount = 20;
  static constexpr size_t kMaxPendingReads = kReadReqCount;

  UsbMidiSource() = default;

  static zx::result<std::unique_ptr<UsbMidiSource>> Create(
      fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
      fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_client, int index, uint8_t ep_addr,
      size_t max_packet_size);

  void Stop(fit::callback<void()> completer);

  // FIDL methods.
  void OpenSession(OpenSessionRequestView request, OpenSessionCompleter::Sync& completer) override;

  void GetInfo(GetInfoCompleter::Sync& completer) final;
  void Read(ReadCompleter::Sync& completer) final;
  void Write(WriteRequestView request, WriteCompleter::Sync& completer) final;

 private:
  struct CompletedRead {
    ::usb::FidlRequest request;
    size_t transfer_size = 0;
    size_t offset = 0;
  };

  struct DecodedMidiEvent {
    std::array<uint8_t, fuchsia_hardware_midi::wire::kReadSize> data{};
    size_t length = 0;
  };

  zx_status_t Init(fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
                   fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_client, int index,
                   uint8_t ep_addr, size_t max_packet_size);
  void Serve(fidl::ServerEnd<fuchsia_hardware_midi::Controller> server);
  void ReadComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  void OnEndpointUnbind(fidl::UnbindInfo info);

  zx_status_t ValidateReadTransfer(const ::usb::FidlRequest& req, size_t transfer_size) const;
  zx::result<DecodedMidiEvent> DecodeMidiPacket(::usb::FidlRequest& req, size_t offset,
                                                size_t transfer_size);
  template <typename Completer>
  void ReplyDecodedRead(const zx::result<DecodedMidiEvent>& decoded, size_t transfer_size,
                        Completer& completer);
  zx_status_t QueueFreeReads();
  void ReturnCompletedReads();
  void FailPendingReads(zx_status_t status);
  size_t InFlightUsbCount();

  async_dispatcher_t* dispatcher_ = nullptr;
  fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb_client_{ZX_HANDLE_INVALID};
  uint8_t ep_addr_ = 0;
  size_t max_packet_size_ = 0;
  MidiEndpointLifecycle lifecycle_;
  size_t stale_halted_in_flight_ = 0;
  std::optional<zx_status_t> stale_halted_status_;

  // Invariant: completed_reads_ and pending_reads_ are never both non-empty.
  std::deque<CompletedRead> completed_reads_;
  std::deque<ReadCompleter::Async> pending_reads_;

  struct Binding {
    fidl::ServerBindingRef<fuchsia_hardware_midi::Device> binding;
    std::optional<fit::callback<void()>> stop_completer;
  };
  std::optional<Binding> binding_;

  fidl::ServerBindingGroup<fuchsia_hardware_midi::Controller> controller_bindings_;
  driver_devfs::Connector<fuchsia_hardware_midi::Controller> devfs_connector_{
      fit::bind_member<&UsbMidiSource::Serve>(this)};
  std::optional<fdf::OwnedChildNode> child_;

  // Declared last so endpoint callbacks stop and VMOs unmap before member state is destroyed.
  ::usb::EndpointClient<UsbMidiSource> ep_{::usb::EndpointType::BULK, this,
                                           std::mem_fn(&UsbMidiSource::ReadComplete)};
};

}  // namespace usb
}  // namespace audio

#endif  // SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_MIDI_SOURCE_H_
