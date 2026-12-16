// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_MIDI_COMMON_H_
#define SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_MIDI_COMMON_H_

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb/cpp/wire.h>
#include <lib/driver/logging/cpp/logger.h>
#include <zircon/status.h>

#include <cstddef>
#include <cstdint>
#include <optional>

#include <usb-endpoint/usb-endpoint-client.h>
#include <usb/descriptors.h>

namespace audio {
namespace usb {

inline constexpr size_t kUsbMidiEventPacketSize = 4;

inline bool IsExpectedTeardownStatus(zx_status_t status) {
  return status == ZX_ERR_PEER_CLOSED || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_IO_NOT_PRESENT;
}

inline bool IsHaltedTransferError(zx_status_t status) {
  return status == ZX_ERR_CANCELED || status == ZX_ERR_BAD_STATE || status == ZX_ERR_IO_REFUSED ||
         status == ZX_ERR_INTERNAL || status == ZX_ERR_INVALID_ARGS ||
         status == ZX_ERR_NOT_SUPPORTED;
}

// Tracks the mutually exclusive lifecycle states of a MIDI USB endpoint.
// Precedence order (highest to lowest): Stopping > Disconnected > Halted > Active.
class MidiEndpointLifecycle {
 public:
  enum class State : uint8_t {
    kActive,
    kHalted,
    kDisconnected,
    kStopping,
  };

  bool is_active() const { return state_ == State::kActive; }
  bool is_stopping() const { return state_ == State::kStopping; }
  bool is_disconnected() const { return state_ == State::kDisconnected; }

  std::optional<zx_status_t> halted_status() const {
    return state_ == State::kHalted ? std::optional(halted_status_) : std::nullopt;
  }

  std::optional<zx_status_t> inactive_error() const {
    switch (state_) {
      case State::kActive:
        return std::nullopt;
      case State::kHalted:
        return halted_status_;
      case State::kDisconnected:
        return ZX_ERR_IO_NOT_PRESENT;
      case State::kStopping:
        return ZX_ERR_CANCELED;
    }
  }

  void MarkStopping() { state_ = State::kStopping; }

  // Transitions Active/Halted -> Disconnected. Returns true on the first transition.
  bool MarkDisconnected() {
    if (state_ == State::kStopping || state_ == State::kDisconnected) {
      return false;
    }
    state_ = State::kDisconnected;
    return true;
  }

  // Transitions Active -> Halted, or upgrades an existing non-stall Halted state to
  // ZX_ERR_IO_REFUSED so session reopen still performs hardware stall recovery. Returns true on
  // the first halt transition or stall upgrade.
  bool MarkHalted(zx_status_t status) {
    if (state_ == State::kActive) {
      state_ = State::kHalted;
      halted_status_ = status;
      return true;
    }
    if (state_ == State::kHalted && status == ZX_ERR_IO_REFUSED &&
        halted_status_ != ZX_ERR_IO_REFUSED) {
      halted_status_ = ZX_ERR_IO_REFUSED;
      return true;
    }
    return false;
  }

  // Transitions Halted -> Active. Sticky Disconnected/Stopping states are preserved.
  void ClearHalted() {
    if (state_ == State::kHalted) {
      state_ = State::kActive;
      halted_status_ = ZX_OK;
    }
  }

 private:
  State state_ = State::kActive;
  zx_status_t halted_status_ = ZX_OK;
};

template <typename DeviceType>
void CancelEndpointForStop(::usb::EndpointClient<DeviceType>& ep, const char* class_name) {
  if (!ep.client().is_valid()) {
    return;
  }
  fidl::WireResult result = ep.client().wire_sync()->CancelAll();
  const zx_status_t status =
      !result.ok() ? result.status() : (result->is_error() ? result->error_value() : ZX_OK);
  if (status != ZX_OK) {
    if (IsExpectedTeardownStatus(status)) {
      fdf::debug("{} CancelAll during stop: {}", class_name, zx_status_get_string(status));
    } else {
      fdf::warn("{} CancelAll failed during stop: {}", class_name, zx_status_get_string(status));
    }
  }
}

// Clears a halted session state on OpenSession. When recovering from a hardware STALL
// (ZX_ERR_IO_REFUSED), resets the host controller endpoint and sends a standard
// CLEAR_FEATURE(ENDPOINT_HALT) control transfer to clear the device-side halt and synchronize
// data toggles. Returns the halted status that was cleared back to active, or std::nullopt if
// the endpoint was not halted or recovery failed.
inline std::optional<zx_status_t> ResetEndpointOnSessionOpen(
    fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb_client, uint8_t ep_addr,
    MidiEndpointLifecycle& lifecycle, const char* class_name) {
  const std::optional<zx_status_t> halted = lifecycle.halted_status();
  if (!halted.has_value()) {
    return std::nullopt;
  }
  if (*halted != ZX_ERR_IO_REFUSED || !usb_client.is_valid()) {
    lifecycle.ClearHalted();
    return *halted;
  }

  fidl::WireResult reset_result = fidl::WireCall(usb_client)->ResetEndpoint(ep_addr);
  const zx_status_t reset_status =
      !reset_result.ok() ? reset_result.status()
                         : (reset_result->is_error() ? reset_result->error_value() : ZX_OK);
  if (reset_status == ZX_ERR_IO_NOT_PRESENT || reset_status == ZX_ERR_PEER_CLOSED) {
    lifecycle.MarkDisconnected();
    return std::nullopt;
  }
  if (reset_status != ZX_OK && reset_status != ZX_ERR_INVALID_ARGS &&
      reset_status != ZX_ERR_NOT_SUPPORTED) {
    fdf::warn("{} ResetEndpoint(0x{:02x}) failed: {}", class_name, ep_addr,
              zx_status_get_string(reset_status));
    return std::nullopt;
  }
  if (reset_status != ZX_OK) {
    fdf::debug("{} ResetEndpoint(0x{:02x}) returned {}", class_name, ep_addr,
               zx_status_get_string(reset_status));
  }

  const fuchsia_hardware_usb_descriptor::wire::UsbSetup clear_halt_setup = {
      .bm_request_type = kStandardEndpointOut,
      .b_request =
          fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::StandardRequest::kClearFeature),
      .w_value =
          fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::FeatureSelector::kEndpointHalt),
      .w_index = ep_addr,
      .w_length = 0,
  };
  fidl::WireResult clear_result =
      fidl::WireCall(usb_client)
          ->ControlTransfer(clear_halt_setup, /*timeout_ns=*/0, fidl::VectorView<uint8_t>{});
  const zx_status_t clear_status =
      !clear_result.ok() ? clear_result.status()
                         : (clear_result->is_error() ? clear_result->error_value() : ZX_OK);
  if (clear_status == ZX_ERR_IO_NOT_PRESENT || clear_status == ZX_ERR_PEER_CLOSED) {
    lifecycle.MarkDisconnected();
    return std::nullopt;
  }
  if (clear_status == ZX_OK || clear_status == ZX_ERR_NOT_SUPPORTED) {
    if (clear_status != ZX_OK) {
      fdf::debug("{} CLEAR_FEATURE(ENDPOINT_HALT) on 0x{:02x} returned {}", class_name, ep_addr,
                 zx_status_get_string(clear_status));
    }
    lifecycle.ClearHalted();
    return ZX_ERR_IO_REFUSED;
  }
  fdf::warn("{} CLEAR_FEATURE(ENDPOINT_HALT) on 0x{:02x} failed: {}", class_name, ep_addr,
            zx_status_get_string(clear_status));
  return std::nullopt;
}

}  // namespace usb
}  // namespace audio

#endif  // SRC_MEDIA_AUDIO_DRIVERS_USB_AUDIO_USB_MIDI_COMMON_H_
