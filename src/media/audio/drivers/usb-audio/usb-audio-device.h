// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_AUDIO_DEVICE_H_
#define SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_AUDIO_DEVICE_H_

#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/incoming/cpp/namespace.h>
#include <lib/zircon-internal/thread_annotations.h>

#include <memory>
#include <vector>

#include <fbl/array.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/mutex.h>
#include <fbl/ref_ptr.h>
#include <usb/descriptors.h>

#include "debug-logging.h"
#include "usb-audio-control-interface.h"
#include "usb-audio-descriptors.h"
#include "usb-midi-sink.h"
#include "usb-midi-source.h"

namespace audio {
namespace usb {

class UsbAudioStream;

class UsbAudioDevice : public fdf::DriverBase2 {
 public:
  static constexpr std::string_view kDriverName = "usb-audio-ctrl";

  UsbAudioDevice();
  ~UsbAudioDevice() override = default;

  zx::result<> Start(fdf::DriverContext context) override;
  void Stop(fdf::StopCompleter completer) override;

  void RemoveAudioStream(const fbl::RefPtr<UsbAudioStream>& stream);

  const char* log_prefix() const { return log_prefix_; }
  const usb_device_descriptor_info_t& desc() const { return usb_dev_desc_; }
  const fbl::RefPtr<DescriptorListMemory>& desc_list() const { return desc_list_; }
  fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb_client() const {
    return usb_client_.borrow();
  }
  [[nodiscard]] zx_status_t SetInterface(uint8_t interface_number, uint8_t alt_setting) const;
  uint16_t vid() const { return usb_dev_desc_.id_vendor; }
  uint16_t pid() const { return usb_dev_desc_.id_product; }
  const fbl::Array<uint8_t>& mfr_name() const { return mfr_name_; }
  const fbl::Array<uint8_t>& prod_name() const { return prod_name_; }
  const fbl::Array<uint8_t>& serial_num() const { return serial_num_; }
  const std::shared_ptr<fdf::Namespace>& incoming() const { return incoming_; }
  // For unit testing.
  const fbl::DoublyLinkedList<fbl::RefPtr<UsbAudioStream>>& streams() const { return streams_; }
  const std::vector<std::unique_ptr<UsbMidiSink>>& midi_sinks() const { return midi_sinks_; }

 private:
  // A small struct used when searching descriptors for midi streaming
  // interfaces.
  //
  // TODO(johngro) : Someday, turn this into something more like
  // UsbAudioStreamingInterface and give it the ability to parse and
  // understand its class specific interfaces, class specific endpoints, and
  // manage multiple alternate interface settings.
  struct MidiStreamingInfo {
    explicit MidiStreamingInfo(const usb_interface_info_descriptor_t* i) : ifc(i) {}
    const usb_interface_info_descriptor_t* ifc;
    const usb_endpoint_info_descriptor_t* in_ep = nullptr;
    const usb_endpoint_info_descriptor_t* out_ep = nullptr;
  };

  void Probe();
  void ParseMidiStreamingIfc(DescriptorListMemory::Iterator* iter, MidiStreamingInfo* inout_info);

  char log_prefix_[LOG_PREFIX_STORAGE] = {0};

  // Declared before streams_ and MIDI sub-devices so their unowned client handles stay valid until
  // Stop() finishes tearing them down.
  fidl::ClientEnd<fuchsia_hardware_usb::Usb> usb_client_;
  fbl::Mutex lock_;
  // Keep the packed 18-byte wire layout so UsbAudioStream's SHA-based persistent unique ID
  // calculation over desc() remains byte-identical.
  usb_device_descriptor_info_t usb_dev_desc_;
  static_assert(sizeof(usb_device_descriptor_info_t) == 18);
  fbl::Array<uint8_t> mfr_name_;
  fbl::Array<uint8_t> prod_name_;
  fbl::Array<uint8_t> serial_num_;
  fbl::RefPtr<DescriptorListMemory> desc_list_;
  fbl::DoublyLinkedList<fbl::RefPtr<UsbAudioStream>> streams_ TA_GUARDED(lock_);
  std::vector<std::unique_ptr<UsbMidiSink>> midi_sinks_;
  std::vector<std::unique_ptr<UsbMidiSource>> midi_sources_;
  std::shared_ptr<fdf::Namespace> incoming_;

  int midi_sink_index_ = 0;
  int midi_source_index_ = 0;
};

}  // namespace usb
}  // namespace audio

#endif  // SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_AUDIO_DEVICE_H_
