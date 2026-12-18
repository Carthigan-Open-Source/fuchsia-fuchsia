// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-peripheral/usb-peripheral.h"

#include <assert.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/metadata/cpp/metadata.h>
#include <lib/stdcompat/span.h>
#include <lib/trace/event.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/listnode.h>
#include <zircon/types.h>

#include <algorithm>
#include <memory>
#include <sstream>
#include <string>
#include <utility>
#include <vector>

#include <usb/cdc.h>
#include <usb/descriptors.h>
#include <usb/peripheral.h>

#include "src/devices/usb/drivers/usb-peripheral/config-parser.h"
#include "src/devices/usb/drivers/usb-peripheral/usb-function.h"

namespace usb_peripheral {

namespace fdci = fuchsia_hardware_usb_dci;
namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace ffunction = fuchsia_hardware_usb_function;
namespace fperipheral = fuchsia_hardware_usb_peripheral;

namespace {

zx_status_t CopyDescriptor(const void* src, size_t src_len, void* dst, size_t dst_len,
                           size_t* out_actual) {
  const size_t copy_len = std::min(src_len, dst_len);
  if (copy_len > 0) {
    memcpy(dst, src, copy_len);
  }
  *out_actual = copy_len;
  return ZX_OK;
}

// Decodes one UTF-8 code point from `s` at byte offset `i`, advancing `i` past the sequence.
// Returns U+FFFD and advances by one byte on truncated, overlong, surrogate, or invalid bytes.
uint32_t DecodeNextUtf8CodePoint(std::string_view s, size_t& i) {
  constexpr uint32_t kReplacementChar = 0xFFFDu;
  const uint32_t b0 = static_cast<uint8_t>(s[i]);
  if (b0 < 0x80u) {
    i += 1;
    return b0;
  }
  if ((b0 & 0xE0u) == 0xC0u) {
    if (i + 1 < s.size()) {
      const uint32_t b1 = static_cast<uint8_t>(s[i + 1]);
      const uint32_t cp = ((b0 & 0x1Fu) << 6u) | (b1 & 0x3Fu);
      if ((b1 & 0xC0u) == 0x80u && cp >= 0x80u) {
        i += 2;
        return cp;
      }
    }
    i += 1;
    return kReplacementChar;
  }
  if ((b0 & 0xF0u) == 0xE0u) {
    if (i + 2 < s.size()) {
      const uint32_t b1 = static_cast<uint8_t>(s[i + 1]);
      const uint32_t b2 = static_cast<uint8_t>(s[i + 2]);
      const uint32_t cp = ((b0 & 0x0Fu) << 12u) | ((b1 & 0x3Fu) << 6u) | (b2 & 0x3Fu);
      if ((b1 & 0xC0u) == 0x80u && (b2 & 0xC0u) == 0x80u && cp >= 0x800u &&
          (cp < 0xD800u || cp > 0xDFFFu)) {
        i += 3;
        return cp;
      }
    }
    i += 1;
    return kReplacementChar;
  }
  if ((b0 & 0xF8u) == 0xF0u) {
    if (i + 3 < s.size()) {
      const uint32_t b1 = static_cast<uint8_t>(s[i + 1]);
      const uint32_t b2 = static_cast<uint8_t>(s[i + 2]);
      const uint32_t b3 = static_cast<uint8_t>(s[i + 3]);
      const uint32_t cp =
          ((b0 & 0x07u) << 18u) | ((b1 & 0x3Fu) << 12u) | ((b2 & 0x3Fu) << 6u) | (b3 & 0x3Fu);
      if ((b1 & 0xC0u) == 0x80u && (b2 & 0xC0u) == 0x80u && (b3 & 0xC0u) == 0x80u &&
          cp >= 0x10000u && cp <= 0x10FFFFu) {
        i += 4;
        return cp;
      }
    }
    i += 1;
    return kReplacementChar;
  }
  i += 1;
  return kReplacementChar;
}

}  // namespace

}  // namespace usb_peripheral

namespace fendpoint = fuchsia_hardware_usb_endpoint;

namespace std {

template <>
struct formatter<fendpoint::wire::EndpointInfo> : formatter<string_view> {
  auto format(const fendpoint::wire::EndpointInfo& info, format_context& ctx) const {
    string_view name = "unknown";
    switch (info.Which()) {
      case fendpoint::wire::EndpointInfo::Tag::kBulk:
        name = "bulk";
        break;
      case fendpoint::wire::EndpointInfo::Tag::kControl:
        name = "control";
        break;
      case fendpoint::wire::EndpointInfo::Tag::kIsochronous:
        name = "isochronous";
        break;
      case fendpoint::wire::EndpointInfo::Tag::kInterrupt:
        name = "interrupt";
        break;
      default:
        break;
    }
    return formatter<string_view>::format(name, ctx);
  }
};

}  // namespace std

namespace usb_peripheral {

bool UsbPeripheral::Ep0Session::Handle::is_active() const {
  return state_ && id_ != 0 && state_->pending.contains(id_);
}

UsbPeripheral::Ep0Session::Completer UsbPeripheral::Ep0Session::Handle::Take() {
  const uint64_t id = std::exchange(id_, 0);
  if (!state_ || id == 0) {
    return nullptr;
  }
  auto it = state_->pending.find(id);
  if (it == state_->pending.end()) {
    return nullptr;
  }
  Completer completer = std::move(it->second);
  state_->pending.erase(it);
  return completer;
}

UsbPeripheral::Ep0Session::EndReason UsbPeripheral::Ep0Session::Handle::end_reason() const {
  return state_ ? state_->end_reason : EndReason::kActive;
}

void UsbPeripheral::Ep0Session::Handle::Complete(zx::result<std::vector<uint8_t>> result) {
  if (Completer completer = Take()) {
    completer(std::move(result));
  }
}

void UsbPeripheral::Ep0Session::Handle::Complete(zx_status_t status) {
  if (status == ZX_OK) {
    Complete(zx::ok(std::vector<uint8_t>{}));
  } else {
    Complete(zx::error(status));
  }
}

UsbPeripheral::Ep0Session::~Ep0Session() { ZX_DEBUG_ASSERT(state_->pending.empty()); }

UsbPeripheral::Ep0Session::Handle UsbPeripheral::Ep0Session::Track(Completer completer) {
  ZX_DEBUG_ASSERT(completer);
  const uint64_t id = ++state_->next_id;
  state_->pending.emplace(id, std::move(completer));
  return Handle(state_, id);
}

UsbPeripheral::Ep0Session::Handle UsbPeripheral::Ep0Session::Track(
    fit::callback<void(zx_status_t)> completer) {
  ZX_DEBUG_ASSERT(completer);
  return Track(
      [completer = std::move(completer)](const zx::result<std::vector<uint8_t>>& result) mutable {
        completer(result.status_value());
      });
}

std::map<uint64_t, UsbPeripheral::Ep0Session::Completer> UsbPeripheral::Ep0Session::Reset(
    EndReason reason) {
  ZX_DEBUG_ASSERT(reason != EndReason::kActive);
  std::shared_ptr<State> old_state = std::exchange(state_, std::make_shared<State>());
  old_state->end_reason = reason;
  return std::exchange(old_state->pending, {});
}

void UsbPeripheral::ResetEp0Session(Ep0EndReason reason) {
  const zx_status_t abort_status =
      reason == Ep0EndReason::kIntentionalTeardown ? ZX_ERR_NOT_SUPPORTED : ZX_ERR_CANCELED;
  // Swap out the session before invoking completers so callbacks observe the new session and
  // expired handles.
  std::map<uint64_t, Ep0Session::Completer> pending = ep0_session_.Reset(reason);
  if (!pending.empty()) {
    if (reason == Ep0EndReason::kUnexpectedUnbind) {
      fdf::error(
          "UsbPeripheral: aborting {} in-flight EP0 request(s) after unexpected function unbind "
          "(state={})",
          pending.size(), state_);
    } else if (reason == Ep0EndReason::kIntentionalTeardown) {
      fdf::debug(
          "UsbPeripheral: aborting {} in-flight EP0 request(s) during intentional teardown "
          "(state={})",
          pending.size(), state_);
    }
  }
  for (auto& [id, completer] : pending) {
    if (completer) {
      completer(zx::error(abort_status));
    }
  }
}

void UsbPeripheral::ClearFunctionEndpoints(size_t function_index) {
  for (size_t i = 0; i < std::size(endpoint_map_); ++i) {
    if (endpoint_map_[i] == function_index) {
      const uint8_t ep_addr = EpIndexToAddress(static_cast<uint8_t>(i));
      ClearStalledEp(ep_addr);
      ClearEnabledEp(ep_addr);
    }
  }
}

UsbPeripheral::~UsbPeripheral() {
  // Abort tracked EP0 completers before stopping `intf_srv_` or destroying `dci_inspect_`, because
  // `UsbDciInterfaceServer::Control` replies and records Inspect metrics on `this`.
  ResetEp0Session(Ep0EndReason::kIntentionalTeardown);
  if (auto pending = std::exchange(pending_set_configuration_, std::nullopt);
      pending.has_value() && pending->completer) {
    pending->completer(ZX_ERR_NOT_SUPPORTED);
  }
  intf_srv_.Stop();
  bindings_.RemoveAll();
  pending_add_functions_completer_ = nullptr;
  pending_clear_after_add_.reset();
  CompleteStart(zx::error(ZX_ERR_CANCELED));
  CompleteStop(zx::ok());
}

void UsbPeripheral::CompleteStart(zx::result<> status) {
  if (auto completer = std::exchange(start_completer_, std::nullopt)) {
    (*completer)(status);
  }
}

void UsbPeripheral::CompleteStop(zx::result<> status) {
  if (auto completer = std::exchange(stop_completer_, std::nullopt)) {
    (*completer)(status);
  }
}

bool UsbPeripheral::IsPeripheralStopping() const { return IsStoppingOrClearing(); }

void UsbPeripheral::UsbDciCancelAll(uint8_t ep_address, fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);
  if (!dci_.is_valid()) {
    if (callback) {
      callback(ZX_ERR_BAD_STATE);
    }
    return;
  }
  fidl::Arena arena;
  dci_.buffer(arena)
      ->CancelAll(ep_address)
      .Then([this, ep_address, callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::CancelAll>&
                    result) mutable {
        if (!result.ok()) {
          if (!result.is_canceled()) {
            fdf::error("CancelAll failed (framework): {}", result.status_string());
          }
          if (callback) {
            callback(result.status());
          }
          return;
        }
        if (result->is_error()) {
          zx_status_t status = result->error_value();
          // `CompleteFunctionsTeardown()` holds `state_` in `kClearingFunctions` or
          // `kStoppingDriver` via `pending_endpoint_teardowns_` until this callback finishes.
          if (IsIntentionalTeardown() && IsDciTeardownError(status)) {
            fdf::debug("CancelAll(0x{:02x}) aborted during intentional teardown: {}", ep_address,
                       zx_status_get_string(status));
          } else {
            fdf::error("CancelAll failed (DCI error): {}", zx_status_get_string(status));
          }
          if (callback) {
            callback(status);
          }
          return;
        }
        dci_inspect_.RecordEvent(
            std::format("endpoint 0x{:02x} cancelled all requests", ep_address));
        if (callback) {
          callback(ZX_OK);
        }
      });
}

void UsbPeripheral::UsbDciEndpointSetStall(uint8_t ep_address,
                                           fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);
  if (!dci_.is_valid()) {
    if (callback) {
      callback(ZX_ERR_BAD_STATE);
    }
    return;
  }
  std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_address);
  uint64_t seq = 0;
  if (ep_index.has_value()) {
    seq = ++ep_stall_next_seq_[*ep_index];
  }
  fidl::Arena arena;
  dci_.buffer(arena)
      ->EndpointSetStall(ep_address)
      .Then([this, ep_address, ep_index, seq, end_reason = ep0_session_.end_reason(),
             callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::EndpointSetStall>&
                    result) mutable {
        if (!result.ok()) {
          if (!result.is_canceled()) {
            fdf::error("Failed to send EndpointSetStall(0x{:02x}) request: {}", ep_address,
                       result.status_string());
          }
          if (callback) {
            callback(result.status());
          }
          return;
        }
        if (result->is_error()) {
          zx_status_t status = result->error_value();
          if (IsIntentionalTeardownFor(*end_reason) && IsDciTeardownError(status)) {
            fdf::debug("EndpointSetStall(0x{:02x}) aborted during intentional teardown: {}",
                       ep_address, zx_status_get_string(status));
          } else {
            fdf::error("EndpointSetStall(0x{:02x}) failed: {}", ep_address,
                       zx_status_get_string(status));
          }
          if (callback) {
            callback(status);
          }
          return;
        }
        if (!IsStoppingOrClearing() && !unconfiguring_functions_ && ep_index.has_value() &&
            *ep_index != 0 && *ep_index != 16 && endpoint_map_[*ep_index].has_value() &&
            seq > ep_stall_clear_seq_[*ep_index]) {
          stalled_eps_.insert(ep_address);
          if (seq > ep_stall_set_seq_[*ep_index]) {
            ep_stall_set_seq_[*ep_index] = seq;
          }
        }
        dci_inspect_.RecordEvent(std::format("endpoint 0x{:02x} stalled", ep_address));
        if (callback) {
          callback(ZX_OK);
        }
      });
}

void UsbPeripheral::UsbDciEndpointClearStall(uint8_t ep_address,
                                             fit::callback<void(zx_status_t)> callback) {
  UsbDciEndpointClearStallInternal(ep_address, /*record_inspect_event=*/true, std::move(callback));
}

void UsbPeripheral::UsbDciEndpointClearStallInternal(uint8_t ep_address, bool record_inspect_event,
                                                     fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);
  if (!dci_.is_valid()) {
    if (callback) {
      callback(ZX_ERR_BAD_STATE);
    }
    return;
  }
  std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_address);
  uint64_t seq = 0;
  if (ep_index.has_value()) {
    seq = ++ep_stall_next_seq_[*ep_index];
  }
  fidl::Arena arena;
  dci_.buffer(arena)
      ->EndpointClearStall(ep_address)
      .Then([this, ep_address, ep_index, seq, record_inspect_event, callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::EndpointClearStall>&
                    result) mutable {
        if (!result.ok()) {
          if (callback) {
            callback(result.status());
          }
          return;
        }
        if (result->is_error()) {
          if (result->error_value() != ZX_ERR_NOT_SUPPORTED) {
            if (callback) {
              callback(result->error_value());
            }
            return;
          }
          // Some DCI drivers (such as dwc2) do not implement EndpointClearStall and return
          // ZX_ERR_NOT_SUPPORTED. Treat that as non-fatal so CLEAR_FEATURE(ENDPOINT_HALT)
          // and function stall clearing still clear tracked stall state.
          fdf::debug(
              "EndpointClearStall(0x{:02x}) returned ZX_ERR_NOT_SUPPORTED; clearing tracked stall",
              ep_address);
        }
        CompleteAsyncClearStall(ep_address, ep_index, seq);
        if (ep_index.has_value()) {
          ++ep_reset_gen_[*ep_index];
        }
        if (record_inspect_event) {
          dci_inspect_.RecordEvent(std::format("endpoint 0x{:02x} stall cleared", ep_address));
        }
        if (callback) {
          callback(ZX_OK);
        }
      });
}

void UsbPeripheral::UsbDciConfigureEndpoint(
    const fdescriptor::wire::UsbEndpointDescriptor& ep_desc,
    const fdescriptor::wire::UsbSsEpCompDescriptor& ss_comp_desc,
    fit::callback<void(zx_status_t)> callback) {
  const uint8_t ep_address = ep_desc.b_endpoint_address;
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);
  if (!dci_.is_valid()) {
    if (callback) {
      callback(ZX_ERR_BAD_STATE);
    }
    return;
  }
  std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_address);
  uint64_t stall_seq = 0;
  uint64_t enable_seq = 0;
  if (ep_index.has_value()) {
    stall_seq = ++ep_stall_next_seq_[*ep_index];
    enable_seq = ++ep_enable_next_seq_[*ep_index];
  }
  fidl::Arena arena;
  dci_.buffer(arena)
      ->ConfigureEndpoint(ep_desc, ss_comp_desc)
      .Then([this, ep_address, ep_index, stall_seq, enable_seq, callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::ConfigureEndpoint>&
                    result) mutable {
        if (!result.ok()) {
          if (!result.is_canceled()) {
            fdf::error("Failed to send ConfigureEndpoint request: {}", result.status_string());
          }
          if (callback) {
            callback(result.status());
          }
          return;
        }
        if (result->is_error()) {
          fdf::error("Failed to configure endpoint: {}",
                     zx_status_get_string(result->error_value()));
          if (callback) {
            callback(result->error_value());
          }
          return;
        }
        if (!IsStoppingOrClearing() && !unconfiguring_functions_ && ep_index.has_value() &&
            *ep_index != 0 && *ep_index != 16 && endpoint_map_[*ep_index].has_value() &&
            enable_seq > ep_enable_clear_seq_[*ep_index]) {
          // Only a disabled -> enabled transition is guaranteed to re-initialize hardware
          // endpoint state (e.g., DEPCFG ACTION_INITIALIZE resets the data toggle in dwc3,
          // whereas calling ConfigureEndpoint on an already-enabled endpoint is a no-op).
          if (!enabled_eps_[*ep_index]) {
            enabled_eps_[*ep_index] = true;
            CompleteAsyncClearStall(ep_address, ep_index, stall_seq);
            ++ep_reset_gen_[*ep_index];
          }
          if (enable_seq > ep_enable_set_seq_[*ep_index]) {
            ep_enable_set_seq_[*ep_index] = enable_seq;
          }
        }
        dci_inspect_.RecordEvent(std::format("endpoint 0x{:02x} configured", ep_address));
        if (callback) {
          callback(ZX_OK);
        }
      });
}

void UsbPeripheral::UsbDciDisableEndpoint(uint8_t ep_address,
                                          fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);
  if (!dci_.is_valid()) {
    if (callback) {
      callback(ZX_ERR_BAD_STATE);
    }
    return;
  }
  std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_address);
  uint64_t stall_seq = 0;
  uint64_t enable_seq = 0;
  if (ep_index.has_value()) {
    stall_seq = ++ep_stall_next_seq_[*ep_index];
    enable_seq = ++ep_enable_next_seq_[*ep_index];
  }
  fidl::Arena arena;
  dci_.buffer(arena)
      ->DisableEndpoint(ep_address)
      .Then([this, ep_address, ep_index, stall_seq, enable_seq, callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::DisableEndpoint>&
                    result) mutable {
        if (!result.ok()) {
          if (!result.is_canceled()) {
            fdf::error("Failed to send DisableEndpoint(0x{:02x}) request: {}", ep_address,
                       result.status_string());
          }
          if (callback) {
            callback(result.status());
          }
          return;
        }
        if (result->is_error()) {
          // When the USB peripheral is disconnected or the DCI controller transitions
          // to an unpowered/stopped state, hardware endpoints are no longer present,
          // and the DCI driver returns ZX_ERR_IO_NOT_PRESENT. Because the endpoint
          // is already inactive/inaccessible in hardware, treating this as a success (ZX_OK)
          // allows teardown and disconnect cleanups to complete cleanly without logging
          // spurious errors, while recording the inspect event.
          if (result->error_value() != ZX_ERR_IO_NOT_PRESENT) {
            fdf::error("Failed to disable endpoint 0x{:02x}: {}", ep_address,
                       zx_status_get_string(result->error_value()));
            if (callback) {
              callback(result->error_value());
            }
            return;
          }
        }
        CompleteAsyncClearStall(ep_address, ep_index, stall_seq);
        CompleteAsyncDisableEndpoint(ep_index, enable_seq);
        dci_inspect_.RecordEvent(std::format("endpoint 0x{:02x} disabled", ep_address));
        if (callback) {
          callback(ZX_OK);
        }
      });
}

void UsbPeripheral::ClearEndpointStalls(std::vector<uint8_t> eps_to_clear,
                                        std::set<uint8_t> previously_stalled_eps,
                                        fit::callback<void()> on_complete) {
  if (eps_to_clear.empty()) {
    if (on_complete) {
      on_complete();
    }
    return;
  }
  struct ClearState {
    size_t remaining;
    fit::callback<void()> on_complete;
  };
  auto state = std::make_shared<ClearState>(ClearState{
      .remaining = eps_to_clear.size(),
      .on_complete = std::move(on_complete),
  });
  for (uint8_t ep_addr : eps_to_clear) {
    bool was_stalled = previously_stalled_eps.contains(ep_addr);
    UsbDciEndpointClearStallInternal(ep_addr, /*record_inspect_event=*/was_stalled,
                                     [state](zx_status_t) {
                                       if (--state->remaining == 0 && state->on_complete) {
                                         state->on_complete();
                                       }
                                     });
  }
}

void UsbPeripheral::ConnectToEndpoint(uint8_t ep_address, fidl::ServerEnd<fendpoint::Endpoint> ep,
                                      fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);

  if (!dci_.is_valid()) {
    callback(ZX_ERR_BAD_STATE);
    return;
  }
  dci_->ConnectToEndpoint(ep_address, std::move(ep))
      .Then([callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::ConnectToEndpoint>&
                    result) mutable {
        if (!result.ok()) {
          callback(ZX_ERR_INTERNAL);  // framework error.
          return;
        }
        if (result->is_error()) {
          callback(result->error_value());
          return;
        }
        callback(ZX_OK);
      });
}

void UsbPeripheral::DisconnectEndpoint(uint8_t ep_address,
                                       fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "ep_address", ep_address);

  if (!dci_.is_valid()) {
    callback(ZX_ERR_BAD_STATE);
    return;
  }
  dci_->DisconnectEndpoint(ep_address)
      .Then([this, ep_address, callback = std::move(callback)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::DisconnectEndpoint>&
                    result) mutable {
        if (!result.ok()) {
          if (result.status() == ZX_ERR_NOT_SUPPORTED) {
            callback(ZX_ERR_NOT_SUPPORTED);
            return;
          }
          if (!result.is_canceled() && !result.is_peer_closed()) {
            fdf::error("Failed to send DisconnectEndpoint request: {}", result.status_string());
          }
          callback(result.status());
          return;
        }
        if (result->is_error()) {
          callback(result->error_value());
          return;
        }
        dci_inspect_.RecordEvent(std::format("endpoint 0x{:02x} disconnected", ep_address));
        callback(ZX_OK);
      });
}

void UsbPeripheral::DisconnectFunctionEndpoint(size_t function_index, uint8_t ep_address,
                                               fit::callback<void(zx_status_t)> callback) {
  std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_address);
  if (!ep_index.has_value() || *ep_index == 0 || *ep_index == 16) {
    callback(ZX_ERR_NOT_FOUND);
    return;
  }
  if (ValidateEndpoint(function_index, ep_address)) {
    DisconnectEndpoint(ep_address, std::move(callback));
    return;
  }
  // If teardown has already claimed this endpoint from `function_index`, wait for the DCI
  // disconnect to finish and propagate its status. Unallocated or sibling-owned endpoints still
  // return ZX_ERR_NOT_FOUND.
  EndpointTeardownEntry& entry = endpoint_teardown_[*ep_index];
  if (entry.owner_function == function_index) {
    if (entry.state == EndpointTeardownState::kDisconnecting) {
      entry.disconnect_waiters.push_back(std::move(callback));
      return;
    }
    if (entry.state == EndpointTeardownState::kDisconnected) {
      callback(entry.disconnect_status);
      return;
    }
  }
  callback(ZX_ERR_NOT_FOUND);
}

void UsbPeripheral::OnEndpointDisconnectedForTeardown(uint8_t ep_index, zx_status_t status) {
  EndpointTeardownEntry& entry = endpoint_teardown_[ep_index];
  entry.disconnect_status = status;
  if (!entry.owner_function.has_value()) {
    ZX_DEBUG_ASSERT(entry.disconnect_waiters.empty());
    return;
  }
  entry.state = EndpointTeardownState::kDisconnected;
  std::vector<fit::callback<void(zx_status_t)>> waiters = std::move(entry.disconnect_waiters);
  entry.disconnect_waiters.clear();
  for (auto& waiter : waiters) {
    if (waiter) {
      waiter(status);
    }
  }
}

void UsbPeripheral::OnEndpointTeardownComplete(uint8_t ep_index,
                                               fit::callback<void()> on_batch_complete) {
  EndpointTeardownEntry& entry = endpoint_teardown_[ep_index];
  if (!entry.owner_function.has_value()) {
    ZX_DEBUG_ASSERT(entry.disconnect_waiters.empty());
    entry.state = EndpointTeardownState::kIdle;
    entry.disconnect_status = ZX_OK;
  }
  ZX_DEBUG_ASSERT(pending_endpoint_teardowns_ > 0);
  --pending_endpoint_teardowns_;

  std::vector<fit::callback<void()>> drain_callbacks;
  bool run_check_cleared = false;
  if (pending_endpoint_teardowns_ == 0) {
    drain_callbacks = std::move(pending_endpoint_teardown_callbacks_);
    pending_endpoint_teardown_callbacks_.clear();
    run_check_cleared = check_all_functions_cleared_pending_;
  }

  if (on_batch_complete) {
    on_batch_complete();
  }
  for (auto& cb : drain_callbacks) {
    if (cb) {
      cb();
    }
  }
  if (run_check_cleared && check_all_functions_cleared_pending_) {
    CheckAllFunctionsCleared();
  }
}

void UsbPeripheral::TeardownEndpoints(const std::vector<EndpointTeardownTarget>& targets,
                                      std::string_view context,
                                      fit::callback<void()> on_batch_complete) {
  if (targets.empty()) {
    if (on_batch_complete) {
      on_batch_complete();
    }
    return;
  }

  struct BatchState {
    size_t remaining;
    fit::callback<void()> on_complete;
  };
  std::shared_ptr<BatchState> batch;
  if (on_batch_complete) {
    batch = std::make_shared<BatchState>(BatchState{
        .remaining = targets.size(),
        .on_complete = std::move(on_batch_complete),
    });
  }

  // Claim every target entry and account for `pending_endpoint_teardowns_` before issuing any DCI
  // requests so synchronous completions (e.g. when `!dci_.is_valid()`) cannot fire completion
  // callbacks before all targets are started.
  for (const EndpointTeardownTarget& target : targets) {
    EndpointTeardownEntry& entry = endpoint_teardown_[target.ep_index];
    ZX_DEBUG_ASSERT(entry.state != EndpointTeardownState::kDisconnecting);
    ZX_DEBUG_ASSERT(entry.disconnect_waiters.empty());
    entry.state = EndpointTeardownState::kDisconnecting;
    entry.owner_function = target.owner_function;
    entry.disconnect_status = ZX_OK;
  }
  pending_endpoint_teardowns_ += targets.size();

  std::string context_str(context);
  for (const EndpointTeardownTarget& target : targets) {
    auto finish_free = [this, ep_index = target.ep_index, batch] mutable {
      fit::callback<void()> batch_cb;
      if (batch && --batch->remaining == 0) {
        batch_cb = std::move(batch->on_complete);
      }
      OnEndpointTeardownComplete(ep_index, std::move(batch_cb));
    };

    if (!target.disconnect) {
      FreeEndpointInternal(target.ep_address, context_str, std::move(finish_free));
      continue;
    }

    DisconnectEndpointForTeardown(
        target.ep_address, [this, target, context_str,
                            finish_free = std::move(finish_free)](zx_status_t status) mutable {
          auto finish_endpoint = [this, target, status, context_str = std::move(context_str),
                                  finish_free = std::move(finish_free)] mutable {
            OnEndpointDisconnectedForTeardown(target.ep_index, status);
            FreeEndpointInternal(target.ep_address, context_str, std::move(finish_free));
          };
          if (status == ZX_ERR_NOT_SUPPORTED && target.cancel_on_not_supported) {
            UsbDciCancelAll(target.ep_address, [finish_endpoint = std::move(finish_endpoint)](
                                                   zx_status_t) mutable { finish_endpoint(); });
            return;
          }
          finish_endpoint();
        });
  }
}

void UsbPeripheral::DisconnectEndpointForTeardown(uint8_t ep_address,
                                                  fit::callback<void(zx_status_t)> on_complete) {
  if (!dci_.is_valid()) {
    if (on_complete) {
      on_complete(ZX_ERR_BAD_STATE);
    }
    return;
  }
  DisconnectEndpoint(
      ep_address, [ep_address, on_complete = std::move(on_complete)](zx_status_t status) mutable {
        if (status != ZX_OK && status != ZX_ERR_NOT_SUPPORTED && status != ZX_ERR_CANCELED &&
            status != ZX_ERR_PEER_CLOSED) {
          fdf::warn("DisconnectEndpoint 0x{:02x} failed during teardown: {}", ep_address,
                    zx_status_get_string(status));
        }
        if (on_complete) {
          on_complete(status);
        }
      });
}

void UsbPeripheral::Start(fdf::DriverContext context, fdf::StartCompleter completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  start_completer_.emplace(std::move(completer));
  inspector_ = context.CreateInspector(this);
  incoming_ = std::shared_ptr<fdf::Namespace>(context.take_incoming());
  executor_ = std::make_unique<async::Executor>(fdf::Dispatcher::GetCurrent()->async_dispatcher());
  usb_peripheral_node_ = inspector_->root().CreateChild("usb-peripheral");
  dci_inspect_.Init(usb_peripheral_node_, "dci_metrics");
  InitInspect();
  dci_inspect_.UpdateState(std::format("{}", state_));
  dci_inspect_.UpdateUsbMode(cur_usb_mode_);

  auto config = context.take_config<usb_peripheral_config::Config>();

  zx::result dci_fidl = incoming_->Connect<fdci::UsbDciService::Device>();
  if (dci_fidl.is_error()) {
    fdf::error("Failed to connect dci fidl protocol: {}", dci_fidl);
    CompleteStart(dci_fidl.take_error());
    return;
  }

  dci_.Bind(std::move(*dci_fidl), dispatcher());

  // Register our UsbDciInterface server with the parent DCI driver.
  auto client_end = intf_srv_.AddBinding();
  dci_->SetInterface(std::move(client_end))
      .Then([this, config = std::move(config)](
                fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::SetInterface>&
                    result) mutable {
        if (!result.ok()) {
          fdf::error("SetInterface failed (framework): {}", result.status_string());
          intf_srv_.Stop();
          CompleteStart(zx::error(result.status()));
          return;
        }
        if (result->is_error()) {
          fdf::error("SetInterface failed (DCI error): {}",
                     zx_status_get_string(result->error_value()));
          intf_srv_.Stop();
          CompleteStart(zx::error(result->error_value()));
          return;
        }
        InitializeDciAsync(std::move(config));
      });
}

void UsbPeripheral::CompleteInit(usb_peripheral_config::Config config) {
  TRACE_DURATION("usb-peripheral", __func__);
  parent_node_.Bind(take_node(), dispatcher());

  auto [controller_client, controller_server] =
      fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  auto [node_client, node_server] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();

  fuchsia_driver_framework::NodeAddArgs args{{
      .name = {std::string(kChildNodeName)},
  }};

  parent_node_->AddChild({std::move(args), std::move(controller_server), std::move(node_server)})
      .Then([this, config = std::move(config), controller_client = std::move(controller_client),
             node_client = std::move(node_client)](
                fidl::Result<fuchsia_driver_framework::Node::AddChild>& result) mutable {
        if (result.is_error()) {
          fdf::error("Failed to add owned child {}: {}", kChildNodeName,
                     result.error_value().FormatDescription());
          intf_srv_.Stop();
          CompleteStart(zx::error(result.error_value().is_framework_error()
                                      ? result.error_value().framework_error().status()
                                      : ZX_ERR_INTERNAL));
          return;
        }
        child_controller_ = std::move(controller_client);
        child_node_.Bind(std::move(node_client), dispatcher());

        FetchBootMetadataAsync(
            [this, config = std::move(config)](zx::result<> metadata_result) mutable {
              if (metadata_result.is_error()) {
                intf_srv_.Stop();
                CompleteStart(metadata_result.take_error());
                return;
              }
              FinishInit(config);
            });
      });
}

void UsbPeripheral::FinishInit(const usb_peripheral_config::Config& config) {
  TRACE_DURATION("usb-peripheral", __func__);
  auto fail = [this](zx_status_t status) {
    intf_srv_.Stop();
    CompleteStart(zx::error(status));
  };

  PeripheralConfigParser peripheral_config = {};
  zx_status_t status;
  if (!config.kboot_functions().empty()) {
    fdf::debug("-driver.usb.peripheral kboot overrides: {}", config.kboot_functions());
    status = peripheral_config.AddFunctions(config.kboot_functions() | std::views::split(','));
  } else {
    status = peripheral_config.AddFunctions(config.functions());
  }

  if (status != ZX_OK) {
    fdf::error("Failed to add usb functions from structured config: {}",
               zx_status_get_string(status));
    fail(status);
    return;
  }

  device_desc_.bcd_usb = htole16(USB_2_0);
  device_desc_.b_max_packet_size0 = 64;
  device_desc_.bcd_device = htole16(0x0100);
  device_desc_.id_vendor = peripheral_config.vid();
  device_desc_.id_product = peripheral_config.pid();

  status =
      AllocStringDesc(std::nullopt, peripheral_config.manufacturer(), &device_desc_.i_manufacturer);
  if (status != ZX_OK) {
    fdf::error("Failed to allocate manufacturer string descriptor: {}",
               zx_status_get_string(status));
    fail(status);
    return;
  }

  status = AllocStringDesc(std::nullopt, peripheral_config.product(), &device_desc_.i_product);
  if (status != ZX_OK) {
    fdf::error("Failed to allocate product string descriptor: {}", zx_status_get_string(status));
    fail(status);
    return;
  }

  zx::result serial = ResolveSerialNumber();
  if (serial.is_error()) {
    fdf::error("Failed to get serial number: {}", serial);
    fail(serial.error_value());
    return;
  }
  status = AllocStringDesc(std::nullopt, std::move(serial.value()), &device_desc_.i_serial_number);
  if (status != ZX_OK) {
    fdf::error("Failed to add serial number descriptor: {}", zx_status_get_string(status));
    fail(status);
    return;
  }

  auto publish_and_complete = [this, fail]() {
    fperipheral::Service::InstanceHandler handler({
        .device = bindings_.CreateHandler(this, dispatcher(), fidl::kIgnoreBindingClosure),
    });
    zx::result add_result = outgoing()->AddService<fperipheral::Service>(std::move(handler));
    if (add_result.is_error()) {
      fdf::error("Failed to add service: {}", add_result);
      fail(add_result.error_value());
      return;
    }
    CompleteStart(zx::ok());
  };

  if (!peripheral_config.functions().empty()) {
    SetDefaultConfig(peripheral_config.functions(), [fail, publish_and_complete =
                                                               std::move(publish_and_complete)](
                                                        zx_status_t default_status) mutable {
      if (default_status != ZX_OK) {
        fdf::error("Failed to set default config: {}", zx_status_get_string(default_status));
        fail(default_status);
        return;
      }
      publish_and_complete();
    });
    return;
  }

  fdf::warn("No functions found in config");
  publish_and_complete();
}

template <typename FidlType>
void UsbPeripheral::FetchMetadataIfExistsAsync(
    fidl::WireClient<fuchsia_driver_metadata::Metadata>& client,
    fit::callback<void(zx::result<std::optional<FidlType>>)> cb) {
  zx::result client_end =
      fdf_metadata::ConnectToMetadataProtocol(incoming_->svc_dir(), FidlType::kSerializableName);
  if (client_end.is_error()) {
    fdf::debug("Failed to connect to metadata server: {}", client_end);
    cb(zx::ok(std::nullopt));
    return;
  }

  client.Bind(std::move(client_end.value()), dispatcher());
  client->GetPersistedMetadata().Then(
      [&client, cb = std::move(cb)](
          fidl::WireUnownedResult<fuchsia_driver_metadata::Metadata::GetPersistedMetadata>&
              result) mutable {
        zx::result<std::optional<FidlType>> parsed = zx::ok(std::nullopt);
        if (!result.ok()) {
          if (result.status() == ZX_ERR_PEER_CLOSED || result.status() == ZX_ERR_NOT_FOUND) {
            // Async FIDL clients surface VFS open-failure epitaphs as ZX_ERR_NOT_FOUND (whereas
            // WireSyncClient surfaces them as ZX_ERR_PEER_CLOSED). Both indicate the metadata
            // service is not present in the incoming namespace.
            fdf::debug("Failed to send GetPersistedMetadata request: {}", result.status_string());
          } else {
            fdf::error("Failed to send GetPersistedMetadata request: {}", result.status_string());
            parsed = zx::error(result.status());
          }
        } else if (result->is_error()) {
          if (result->error_value() == ZX_ERR_NOT_FOUND) {
            fdf::debug("Failed to get persisted metadata: {}",
                       zx_status_get_string(result->error_value()));
          } else {
            fdf::error("Failed to get persisted metadata: {}",
                       zx_status_get_string(result->error_value()));
            parsed = zx::error(result->error_value());
          }
        } else {
          fit::result metadata =
              fidl::Unpersist<FidlType>(result.value()->persisted_metadata.get());
          if (metadata.is_error()) {
            fdf::debug("Failed to unpersist metadata: {}",
                       metadata.error_value().FormatDescription());
            parsed = zx::error(metadata.error_value().status());
          } else {
            parsed = zx::ok(std::optional<FidlType>{std::move(metadata.value())});
          }
        }
        client = {};
        cb(std::move(parsed));
      });
}

void UsbPeripheral::FetchBootMetadataAsync(fit::callback<void(zx::result<>)> callback) {
  TRACE_DURATION("usb-peripheral", __func__);
  FetchMetadataIfExistsAsync<fuchsia_boot_metadata::SerialNumberMetadata>(
      serial_metadata_client_,
      [this, callback = std::move(callback)](
          zx::result<std::optional<fuchsia_boot_metadata::SerialNumberMetadata>>
              serial_result) mutable {
        if (serial_result.is_error()) {
          fdf::error("Failed to get serial number metadata: {}", serial_result);
          callback(serial_result.take_error());
          return;
        }
        serial_number_metadata_ = std::move(serial_result.value());

        FetchMetadataIfExistsAsync<fuchsia_boot_metadata::MacAddressMetadata>(
            mac_metadata_client_,
            [this, callback = std::move(callback)](
                zx::result<std::optional<fuchsia_boot_metadata::MacAddressMetadata>>
                    mac_result) mutable {
              if (mac_result.is_error()) {
                if (!serial_number_metadata_.has_value()) {
                  fdf::error("Failed to get MAC address metadata: {}", mac_result);
                  callback(mac_result.take_error());
                  return;
                }
                fdf::debug("Failed to get optional MAC address metadata: {}", mac_result);
                mac_address_metadata_.reset();
              } else {
                mac_address_metadata_ = std::move(mac_result.value());
              }
              callback(zx::ok());
            });
      });
}

zx::result<std::string> UsbPeripheral::ResolveSerialNumber() const {
  TRACE_DURATION("usb-peripheral", __func__);
  if (serial_number_metadata_.has_value()) {
    if (!serial_number_metadata_->serial_number().has_value()) {
      fdf::error("Serial number metadata missing serial_number field");
      return zx::error(ZX_ERR_INTERNAL);
    }
    return zx::ok(serial_number_metadata_->serial_number().value());
  }

  if (mac_address_metadata_.has_value()) {
    if (!mac_address_metadata_->mac_address().has_value()) {
      fdf::error("MAC address metadata missing mac_address field");
      return zx::error(ZX_ERR_INTERNAL);
    }
    const auto& octets = mac_address_metadata_->mac_address().value().octets();
    char buffer[13];
    snprintf(buffer, sizeof(buffer), "%02X%02X%02X%02X%02X%02X", octets[0], octets[1], octets[2],
             octets[3], octets[4], octets[5]);
    return zx::ok(std::string{buffer});
  }

  fdf::info("Serial number/MAC address not found. Using generic (non-unique) serial number.\n");
  return zx::ok(std::string{kDefaultSerialNumber});
}

zx_status_t UsbPeripheral::AllocStringDesc(std::optional<size_t> function_index, std::string desc,
                                           uint8_t* out_index) {
  TRACE_DURATION("usb-peripheral", __func__);
  // Try to find an empty slot first.
  for (size_t i = 0; i < strings_.size(); i++) {
    if (!strings_[i].allocated) {
      strings_[i] = {
          .text = std::move(desc),
          .function_index = function_index,
          .allocated = true,
      };
      *out_index = static_cast<uint8_t>(i + 1);
      return ZX_OK;
    }
  }

  if (strings_.size() >= kMaxStrings) {
    fdf::error("String descriptor limit reached");
    return ZX_ERR_NO_RESOURCES;
  }

  strings_.push_back({
      .text = std::move(desc),
      .function_index = function_index,
      .allocated = true,
  });
  *out_index = static_cast<uint8_t>(strings_.size());
  return ZX_OK;
}

zx::result<uint8_t> UsbPeripheral::ValidateFunction(size_t function_index, void* descriptors,
                                                    size_t length) {
  TRACE_DURATION("usb-peripheral", __func__, "function_index", function_index);
  if (state_ != DeviceState::kWaitForFunctionBind) {
    fdf::error("ValidateFunction: invalid device state {}", state_);
    return zx::error(ZX_ERR_BAD_STATE);
  }
  if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
    fdf::error("ValidateFunction: function {} invalid (size={})", function_index,
               functions_.size());
    return zx::error(ZX_ERR_BAD_STATE);
  }
  if (length < sizeof(usb_descriptor_header_t)) {
    fdf::error("ValidateFunction: descriptor buffer too short (length {})", length);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  usb_descriptor_header_t first_header{};
  memcpy(&first_header, descriptors, sizeof(first_header));
  uint8_t num_interfaces = 0;
  if (first_header.b_descriptor_type == fdescriptor::DescriptorType::kInterface) {
    if (length < sizeof(usb_interface_info_descriptor_t) ||
        first_header.b_length != sizeof(usb_interface_info_descriptor_t)) {
      fdf::error("{}: interface descriptor is invalid", __func__);
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
  } else if (first_header.b_descriptor_type == fdescriptor::DescriptorType::kInterfaceAssociation) {
    if (length < sizeof(usb_interface_assoc_descriptor_t) ||
        first_header.b_length != sizeof(usb_interface_assoc_descriptor_t)) {
      fdf::error("{}: interface association descriptor is invalid", __func__);
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
  } else {
    fdf::error("{}: first descriptor not an interface descriptor", __func__);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  const uint8_t* ptr = static_cast<const uint8_t*>(descriptors);
  const uint8_t* end = ptr + length;

  while (ptr + sizeof(usb_descriptor_header_t) <= end) {
    usb_descriptor_header_t header{};
    memcpy(&header, ptr, sizeof(header));
    if (header.b_length < sizeof(usb_descriptor_header_t) || ptr + header.b_length > end) {
      fdf::error("{}: invalid or truncated descriptor length {}", __func__, header.b_length);
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    if (header.b_descriptor_type == fdescriptor::DescriptorType::kInterface) {
      if (header.b_length < sizeof(usb_interface_info_descriptor_t)) {
        fdf::error("{}: interface descriptor too short", __func__);
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
        return zx::error(ZX_ERR_BAD_STATE);
      }
      usb_interface_info_descriptor_t desc{};
      memcpy(&desc, ptr, sizeof(desc));
      auto& function = GetFunction(function_index);
      ZX_ASSERT(function.configuration() < configurations_.size());
      const auto& configuration = configurations_[function.configuration()];
      const auto& interface_map = configuration.interface_map;
      if (desc.b_interface_number >= std::size(interface_map)) {
        fdf::error("Interface number {} too large", desc.b_interface_number);
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      auto mapped_index = interface_map[desc.b_interface_number];
      if (!mapped_index.has_value() || *mapped_index != function_index) {
        fdf::error("Function index mismatch at interface {}: expected {}, found {}",
                   desc.b_interface_number, function_index,
                   mapped_index.has_value() ? std::to_string(*mapped_index) : "nullopt");
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      if (desc.b_alternate_setting == 0) {
        if (num_interfaces == UINT8_MAX) {
          return zx::error(ZX_ERR_INVALID_ARGS);
        }
        num_interfaces++;
      }
    } else if (header.b_descriptor_type == fdescriptor::DescriptorType::kEndpoint) {
      if (header.b_length < sizeof(usb_endpoint_info_descriptor_t)) {
        fdf::error("{}: endpoint descriptor too short", __func__);
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
      usb_endpoint_info_descriptor_t desc{};
      memcpy(&desc, ptr, sizeof(desc));
      std::optional<uint8_t> index = TryEndpointAddressToIndex(desc.b_endpoint_address);
      if (!index.has_value() || *index == 0 || *index == 16 ||
          endpoint_map_[*index] != function_index) {
        fdf::error("Bad endpoint address {:#x}", desc.b_endpoint_address);
        return zx::error(ZX_ERR_INVALID_ARGS);
      }
    }

    ptr += header.b_length;
  }

  if (ptr != end) {
    fdf::error("{}: trailing bytes in descriptor list", __func__);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  return zx::ok(num_interfaces);
}

bool UsbPeripheral::HasActiveFunctions() const {
  return std::any_of(functions_.begin(), functions_.end(),
                     [](const auto& func) { return func != nullptr; });
}

bool UsbPeripheral::AllFunctionsRegistered() const {
  TRACE_DURATION("usb-peripheral", __func__);
  bool all_registered = true;
  std::stringstream registered_ss;
  std::stringstream pending_ss;
  bool first_registered = true;
  bool first_pending = true;

  if (!HasActiveFunctions()) {
    return false;
  }

  for (const auto& config : configurations_) {
    for (auto function_index : config.functions) {
      if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
        if (!first_pending) {
          pending_ss << ", ";
        }
        pending_ss << "unbound-func-" << function_index;
        first_pending = false;
        all_registered = false;
        continue;
      }
      const auto& function = GetFunction(function_index);

      if (function.registered()) {
        if (!first_registered) {
          registered_ss << ", ";
        }
        registered_ss << function.name();
        first_registered = false;
      } else {
        if (!first_pending) {
          pending_ss << ", ";
        }
        pending_ss << function.name();
        first_pending = false;
        all_registered = false;
      }
    }
  }

  fdf::info("Functions registered: [{}], pending: [{}]",
            first_registered ? "none" : registered_ss.str(),
            first_pending ? "none" : pending_ss.str());
  return all_registered;
}

void UsbPeripheral::FunctionRegistered(fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__);

  if (IsStoppingOrClearing()) {
    fdf::info("FunctionRegistered: called while stopping or tearing down (state={}). Ignoring.",
              state_);
    callback(ZX_OK);
    return;
  }

  if (state_ != DeviceState::kWaitForFunctionBind) {
    fdf::error("FunctionRegistered: unexpected state {}", state_);
    callback(ZX_ERR_BAD_STATE);
    return;
  }

  CheckAndStartController(std::move(callback));
}

void UsbPeripheral::CheckAndStartController(fit::callback<void(zx_status_t)> callback) {
  if (state_ != DeviceState::kWaitForFunctionBind || adding_functions_) {
    callback(ZX_OK);
    return;
  }
  if (!HasActiveFunctions() || !AllFunctionsRegistered()) {
    callback(ZX_OK);
    return;
  }

  fdf::info("All functions registered. Starting peripheral controller.");
  SetState(DeviceState::kStarting);

  size_t config_idx = 0;
  for (auto& config : configurations_) {
    std::vector<uint8_t> config_desc_bytes(sizeof(usb_configuration_descriptor_t));
    {
      auto* config_desc =
          reinterpret_cast<usb_configuration_descriptor_t*>(config_desc_bytes.data());

      config_desc->b_length = sizeof(*config_desc);
      config_desc->b_descriptor_type =
          fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration);
      config_desc->b_num_interfaces = 0;
      config_desc->b_configuration_value = static_cast<uint8_t>(1 + config_idx);
      config_desc->i_configuration = 0;
      config_desc->bm_attributes =
          fdescriptor::kConfigurationSelfPowered | fdescriptor::kConfigurationReserved7;
      config_desc->b_max_power = 0;
    }

    for (auto function_index : config.functions) {
      if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
        fdf::error("CheckAndStartController: function {} is null or unpopulated", function_index);
        SetState(DeviceState::kWaitForFunctionBind);
        callback(ZX_ERR_BAD_STATE);
        return;
      }
      auto& function = GetFunction(function_index);
      size_t descriptors_length;
      auto* descriptors = function.GetDescriptors(&descriptors_length);
      const uint8_t* ptr = reinterpret_cast<const uint8_t*>(descriptors);
      const uint8_t* end = ptr + descriptors_length;
      while (ptr < end) {
        if (ptr + sizeof(usb_descriptor_header_t) > end) {
          fdf::error("Descriptor header extends past buffer in CheckAndStartController");
          SetState(DeviceState::kWaitForFunctionBind);
          callback(ZX_ERR_INVALID_ARGS);
          return;
        }
        auto* header = reinterpret_cast<const usb_descriptor_header_t*>(ptr);
        if (header->b_length < sizeof(usb_descriptor_header_t) || ptr + header->b_length > end) {
          fdf::error("Invalid descriptor b_length in CheckAndStartController: {}",
                     header->b_length);
          SetState(DeviceState::kWaitForFunctionBind);
          callback(ZX_ERR_INVALID_ARGS);
          return;
        }
        ptr += header->b_length;
      }
      auto old_size = config_desc_bytes.size();
      config_desc_bytes.resize(old_size + descriptors_length);
      memcpy(config_desc_bytes.data() + old_size, descriptors, descriptors_length);
      reinterpret_cast<usb_configuration_descriptor_t*>(config_desc_bytes.data())
          ->b_num_interfaces += function.GetNumInterfaces();
    }
    reinterpret_cast<usb_configuration_descriptor_t*>(config_desc_bytes.data())->w_total_length =
        htole16(config_desc_bytes.size());
    config.config_desc = std::move(config_desc_bytes);
    config_idx++;
  }

  StartController([this, callback = std::move(callback)](zx_status_t status) mutable {
    if (status != ZX_OK) {
      fdf::error("Failed to start peripheral controller: {}", zx_status_get_string(status));
      fit::callback<void(zx_status_t)> canceled_completer;
      if (state_ == DeviceState::kStarting || state_ == DeviceState::kHostConnected ||
          state_ == DeviceState::kPeripheralReady) {
        configuration_ = 0;
        ClearAllStalledEps();
        ClearAllEnabledEps();
        if (pending_set_configuration_.has_value()) {
          canceled_completer = std::move(pending_set_configuration_->completer);
          pending_set_configuration_.reset();
        }
        SetState(DeviceState::kWaitForFunctionBind);
        ResetEp0Session(Ep0EndReason::kDisconnected);
      }
      if (canceled_completer) {
        canceled_completer(ZX_ERR_CANCELED);
      }
      callback(status);
      return;
    }

    // DCI may deliver SetConnected(true) while StartController() is in flight, transitioning
    // state_ to kHostConnected before this callback runs.
    if (state_ == DeviceState::kStarting) {
      SetState(DeviceState::kPeripheralReady);
    }
    if ((state_ == DeviceState::kPeripheralReady || state_ == DeviceState::kHostConnected) &&
        listener_.is_valid()) {
      fdf::info("UsbPeripheral: Sending FunctionRegistered event");
      listener_->FunctionRegistered().Then(
          [](fidl::WireUnownedResult<fperipheral::Events::FunctionRegistered>& result) {
            if (!result.ok()) {
              fdf::error("Failed to send FunctionRegistered event: {}", result.status());
            }
          });
    }

    callback(ZX_OK);
  });
}

std::vector<fit::callback<void()>> UsbPeripheral::TakePendingUnconfigureCallbacks() {
  std::vector<fit::callback<void()>> callbacks = std::move(pending_disconnect_callbacks_);
  pending_disconnect_callbacks_.clear();
  for (fit::callback<void()>& cb : pending_unconfigure_callbacks_) {
    callbacks.push_back(std::move(cb));
  }
  pending_unconfigure_callbacks_.clear();
  return callbacks;
}

std::vector<std::shared_ptr<UsbFunction>> UsbPeripheral::BeginUnconfigureFunctions(
    fit::callback<void()> on_complete, bool prioritize_callback,
    std::vector<fit::callback<void()>>* out_immediate_callbacks) {
  if (on_complete) {
    if (prioritize_callback) {
      pending_disconnect_callbacks_.push_back(std::move(on_complete));
    } else {
      pending_unconfigure_callbacks_.push_back(std::move(on_complete));
    }
  }
  if (unconfiguring_functions_) {
    return {};
  }
  std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure;
  for (const std::shared_ptr<UsbFunction>& function : functions_) {
    if (function) {
      functions_to_unconfigure.push_back(function);
    }
  }
  if (functions_to_unconfigure.empty()) {
    *out_immediate_callbacks = TakePendingUnconfigureCallbacks();
    return {};
  }
  unconfiguring_functions_ = true;
  return functions_to_unconfigure;
}

void UsbPeripheral::ScheduleUnconfigureBatch(
    std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure,
    std::vector<fit::callback<void()>> immediate_callbacks) {
  for (fit::callback<void()>& cb : immediate_callbacks) {
    if (cb) {
      cb();
    }
  }
  if (functions_to_unconfigure.empty()) {
    return;
  }

  const zx::time_boot unconfigure_start = zx::clock::get_boot();
  auto has_error = std::make_shared<bool>(false);

  std::vector<fpromise::promise<void, zx_status_t>> promises;
  promises.reserve(functions_to_unconfigure.size());
  for (const std::shared_ptr<UsbFunction>& function : functions_to_unconfigure) {
    // fpromise::bridge's completer and consumer share a ref-counted heap state, so moving them
    // out before `bridge` goes out of scope at the end of the loop iteration is safe.
    fpromise::bridge<void, zx_status_t> bridge;
    function->Unconfigure([completer = std::move(bridge.completer), name = function->name(),
                           has_error](zx_status_t status) mutable {
      if (status != ZX_OK) {
        *has_error = true;
        fdf::error("Unconfigure failed for {}: {}", name, zx_status_get_string(status));
      }
      completer.complete_ok();
    });
    promises.push_back(bridge.consumer.promise_or(fpromise::error(ZX_ERR_CANCELED)));
  }

  auto join_task =
      fpromise::join_promise_vector(std::move(promises))
          .then(
              [this, unconfigure_start, has_error, functions = std::move(functions_to_unconfigure)](
                  fpromise::result<std::vector<fpromise::result<void, zx_status_t>>>&) mutable {
                const zx::duration duration = zx::clock::get_boot() - unconfigure_start;
                last_unconfigure_all_duration_ns_ = duration.to_nsecs();
                if (last_unconfigure_all_duration_ns_ > max_unconfigure_all_duration_ns_) {
                  max_unconfigure_all_duration_ns_ = last_unconfigure_all_duration_ns_;
                }
                unconfigure_all_count_++;
                if (*has_error) {
                  unconfigure_all_error_count_++;
                }
                unconfiguring_functions_ = false;
                std::vector<fit::callback<void()>> callbacks = TakePendingUnconfigureCallbacks();
                for (fit::callback<void()>& cb : callbacks) {
                  if (cb) {
                    cb();
                  }
                }
              });

  executor_->schedule_task(std::move(join_task).wrap_with(scope_));
}

// Handles unregistration of a single USB function (`Deconfigure` or `UsbFunctionInterface`
// channel closure). If the peripheral controller is currently active (`kStarting`,
// `kPeripheralReady`, or `kHostConnected`), transitions the peripheral to
// `kUnregisteringFunction`, unconfigures all remaining functions (`UsbFunction::Unconfigure`) so
// their endpoints cancel in-flight transfers and disable cleanly while the controller is still
// running, stops the controller (`StopController()`), and transitions back to
// `kWaitForFunctionBind`.
void UsbPeripheral::FunctionUnregistered(size_t function_index, bool intentional,
                                         fit::callback<void()> on_complete) {
  TRACE_DURATION("usb-peripheral", __func__);
  bool should_stop_hardware = false;
  bool wait_for_stop_only = false;
  bool reset_session = false;
  fit::callback<void(zx_status_t)> canceled_completer;
  fit::callback<void()> immediate_on_complete;
  std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure;
  std::vector<fit::callback<void()>> immediate_callbacks;
  if (state_ == DeviceState::kStarting || state_ == DeviceState::kPeripheralReady ||
      state_ == DeviceState::kHostConnected) {
    fdf::info(
        "UsbPeripheral: Function unregistered ({}); taking peripheral offline "
        "(state {} -> kUnregisteringFunction -> kWaitForFunctionBind)",
        intentional ? "Deconfigure" : "channel closed", state_);
    SetState(DeviceState::kUnregisteringFunction);
    reset_session = true;
    configuration_ = 0;
    ClearAllStalledEps();
    ClearAllEnabledEps();
    if (pending_set_configuration_.has_value()) {
      canceled_completer = std::move(pending_set_configuration_->completer);
      pending_set_configuration_.reset();
    }
    should_stop_hardware = true;
    functions_to_unconfigure = BeginUnconfigureFunctions(
        [this, on_complete = std::move(on_complete)]() mutable {
          StopController([this, on_complete = std::move(on_complete)](zx_status_t status) mutable {
            if (status != ZX_OK) {
              fdf::error("Failed to stop controller during FunctionUnregistered: {}",
                         zx_status_get_string(status));
            }
            ClearAllStalledEps();
            ClearAllEnabledEps();
            if (state_ == DeviceState::kUnregisteringFunction) {
              const bool was_intentional = intentional_unregister_;
              SetState(DeviceState::kWaitForFunctionBind);
              if (was_intentional) {
                // Close the teardown-window session so late non-EP0 DCI replies (such as
                // EndpointSetStall issued during unregistration) still log expected teardown
                // errors at debug severity.
                ResetEp0Session(Ep0EndReason::kIntentionalTeardown);
              }
            }
            if (on_complete) {
              on_complete();
            }
          });
        },
        /*prioritize_callback=*/false, &immediate_callbacks);
  } else if (state_ == DeviceState::kUnregisteringFunction && unconfiguring_functions_ &&
             on_complete) {
    should_stop_hardware = true;
    functions_to_unconfigure = BeginUnconfigureFunctions(
        [this, on_complete = std::move(on_complete)]() mutable {
          StopController([on_complete = std::move(on_complete)](zx_status_t) mutable {
            if (on_complete) {
              on_complete();
            }
          });
        },
        /*prioritize_callback=*/false, &immediate_callbacks);
  } else if (state_ == DeviceState::kUnregisteringFunction &&
             (start_in_progress_ || stop_in_progress_) && on_complete) {
    wait_for_stop_only = true;
    immediate_on_complete = std::move(on_complete);
  } else {
    if (state_ == DeviceState::kWaitForFunctionBind) {
      // Advance this function's endpoint fences without disturbing sibling functions, because the
      // controller is not running and does not sweep all endpoints here.
      ClearFunctionEndpoints(function_index);
      configuration_ = 0;
      if (auto pending = std::exchange(pending_set_configuration_, std::nullopt)) {
        canceled_completer = std::move(pending->completer);
      }
      reset_session = true;
    }
    immediate_on_complete = std::move(on_complete);
  }

  if (intentional && state_ == DeviceState::kUnregisteringFunction) {
    intentional_unregister_ = true;
    reset_session = true;
  }

  const bool intentional_teardown = intentional || IsIntentionalTeardown();
  if (reset_session) {
    ResetEp0Session(intentional_teardown ? Ep0EndReason::kIntentionalTeardown
                                         : Ep0EndReason::kUnexpectedUnbind);
  }

  if (canceled_completer) {
    canceled_completer(intentional_teardown ? ZX_ERR_NOT_SUPPORTED : ZX_ERR_CANCELED);
  }

  if (wait_for_stop_only) {
    StopController([on_complete = std::move(immediate_on_complete)](zx_status_t) mutable {
      if (on_complete) {
        on_complete();
      }
    });
    return;
  }

  if (!should_stop_hardware) {
    if (immediate_on_complete) {
      immediate_on_complete();
    }
    return;
  }

  ScheduleUnconfigureBatch(std::move(functions_to_unconfigure), std::move(immediate_callbacks));
}

void UsbPeripheral::StartController(fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__);

  if (start_in_progress_ || stop_in_progress_) {
    fdf::error("StartController rejected: {} is already in progress",
               start_in_progress_ ? "start" : "stop");
    callback(ZX_ERR_BAD_STATE);
    return;
  }
  if (cur_usb_mode_ == fdescriptor::UsbMode::kPeripheral) {
    fdf::info("Controller already in mode UsbMode::kPeripheral");
    callback(ZX_OK);
    return;
  }

  fdf::info("Starting controller: cur_mode={} new_mode=UsbMode::kPeripheral (state={})",
            usb_mode_to_string(cur_usb_mode_), state_);
  start_in_progress_ = true;

  if (!dci_.is_valid()) {
    start_in_progress_ = false;
    auto queued_stops = std::move(pending_stop_callbacks_);
    pending_stop_callbacks_.clear();
    callback(ZX_ERR_BAD_STATE);
    for (auto& stop_cb : queued_stops) {
      if (stop_cb) {
        stop_cb(ZX_OK);
      }
    }
    return;
  }

  fidl::Arena arena;
  dci_.buffer(arena)->StartController().Then(
      [this, callback = std::move(callback)](
          fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::StartController>&
              result) mutable {
        zx_status_t status = ZX_OK;
        if (!result.ok()) {
          fdf::error("StartController failed (framework): {}", result.status_string());
          status = result.is_canceled() ? ZX_ERR_CANCELED : ZX_ERR_INTERNAL;
        } else if (result->is_error()) {
          fdf::error("StartController failed (DCI error): {}",
                     zx_status_get_string(result->error_value()));
          status = result->error_value();
        }

        start_in_progress_ = false;
        if (status == ZX_OK) {
          SetUsbMode(fdescriptor::UsbMode::kPeripheral);
        }
        auto queued_stops = std::move(pending_stop_callbacks_);
        pending_stop_callbacks_.clear();

        callback(status);

        if (!queued_stops.empty()) {
          StopController([queued_stops = std::move(queued_stops)](zx_status_t stop_status) mutable {
            for (auto& stop_cb : queued_stops) {
              if (stop_cb) {
                stop_cb(stop_status);
              }
            }
          });
        }
      });
}

void UsbPeripheral::StopController(fit::callback<void(zx_status_t)> callback) {
  TRACE_DURATION("usb-peripheral", __func__);

  if (start_in_progress_ || stop_in_progress_) {
    fdf::info("StopController: {} is in progress, queueing stop request",
              start_in_progress_ ? "start" : "stop");
    pending_stop_callbacks_.push_back(std::move(callback));
    return;
  }
  if (cur_usb_mode_ == fdescriptor::UsbMode::kNone) {
    if (callback) {
      callback(ZX_OK);
    }
    return;
  }
  fdf::info("Stopping controller: cur_mode={} (state={})", usb_mode_to_string(cur_usb_mode_),
            state_);
  stop_in_progress_ = true;

  if (dci_.is_valid()) {
    fidl::Arena arena;
    dci_.buffer(arena)->StopController().Then(
        [this, callback = std::move(callback)](
            fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::StopController>&
                result) mutable {
          zx_status_t status = ZX_OK;
          if (!result.ok()) {
            fdf::error("StopController failed (framework): {}", result.status_string());
            status = result.is_canceled() ? ZX_ERR_CANCELED : ZX_ERR_INTERNAL;
          } else if (result->is_error()) {
            fdf::error("StopController failed (DCI error): {}",
                       zx_status_get_string(result->error_value()));
            status = result->error_value();
          }

          stop_in_progress_ = false;
          if (status == ZX_OK) {
            SetUsbMode(fdescriptor::UsbMode::kNone);
          }
          ClearAllStalledEps();
          ClearAllEnabledEps();
          auto queued_stops = std::move(pending_stop_callbacks_);
          pending_stop_callbacks_.clear();

          if (callback) {
            callback(status);
          }
          for (auto& stop_cb : queued_stops) {
            if (stop_cb) {
              stop_cb(status);
            }
          }
        });
    return;
  }

  stop_in_progress_ = false;
  SetUsbMode(fdescriptor::UsbMode::kNone);
  ClearAllStalledEps();
  ClearAllEnabledEps();
  auto queued_stops = std::move(pending_stop_callbacks_);
  pending_stop_callbacks_.clear();
  if (callback) {
    callback(ZX_OK);
  }
  for (auto& stop_cb : queued_stops) {
    if (stop_cb) {
      stop_cb(ZX_OK);
    }
  }
}

void UsbPeripheral::SetState(DeviceState state) {
  fdf::info("UsbPeripheral: State transition {} -> {}", state_, state);
  state_ = state;
  if (state_ != DeviceState::kUnregisteringFunction) {
    intentional_unregister_ = false;
  }
  dci_inspect_.UpdateState(std::format("{}", state));
}

zx_status_t UsbPeripheral::AllocInterface(size_t function_index, uint8_t* out_intf_num) {
  TRACE_DURATION("usb-peripheral", __func__, "function_index", function_index);
  if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
    return ZX_ERR_BAD_STATE;
  }
  auto& function = GetFunction(function_index);
  ZX_ASSERT(function.configuration() < configurations_.size());
  auto& configuration = configurations_[function.configuration()];
  auto& interface_map = configuration.interface_map;
  for (size_t i = 0; i < std::size(interface_map); i++) {
    if (!interface_map[i].has_value()) {
      interface_map[i] = function_index;
      *out_intf_num = static_cast<uint8_t>(i);
      return ZX_OK;
    }
  }
  fdf::error("Exceeded maximum supported interfaces.");
  return ZX_ERR_NO_RESOURCES;
}

namespace {

fdescriptor::wire::EndpointType EndpointInfoToType(
    const fuchsia_hardware_usb_endpoint::wire::EndpointInfo& ep_info) {
  switch (ep_info.Which()) {
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kControl:
      return fdescriptor::wire::EndpointType::kControl;
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kIsochronous:
      return fdescriptor::wire::EndpointType::kIsochronous;
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kBulk:
      return fdescriptor::wire::EndpointType::kBulk;
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kInterrupt:
      return fdescriptor::wire::EndpointType::kInterrupt;
    default:
      return fdescriptor::wire::EndpointType::kBulk;
  }
}

const char* EndpointTypeToString(fdescriptor::wire::EndpointType type) {
  switch (type) {
    case fdescriptor::wire::EndpointType::kControl:
      return "control";
    case fdescriptor::wire::EndpointType::kIsochronous:
      return "isochronous";
    case fdescriptor::wire::EndpointType::kBulk:
      return "bulk";
    case fdescriptor::wire::EndpointType::kInterrupt:
      return "interrupt";
    default:
      return "unknown";
  }
}

const char* EndpointInfoToString(const fuchsia_hardware_usb_endpoint::wire::EndpointInfo& ep_info) {
  switch (ep_info.Which()) {
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kControl:
      return "control";
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kIsochronous:
      return "isochronous";
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kBulk:
      return "bulk";
    case fuchsia_hardware_usb_endpoint::wire::EndpointInfo::Tag::kInterrupt:
      return "interrupt";
    default:
      return "unknown";
  }
}

}  // namespace

void UsbPeripheral::AllocEndpointAsync(size_t function_index, uint64_t config_generation,
                                       uint64_t release_generation,
                                       fdescriptor::EndpointDirection direction,
                                       fuchsia_hardware_usb_endpoint::wire::EndpointInfo ep_info,
                                       uint32_t max_packet_size,
                                       fit::callback<void(zx::result<uint8_t>)> callback) {
  std::string type_str = EndpointInfoToString(ep_info);
  TRACE_DURATION("usb-peripheral", __func__, "function_index", function_index, "direction",
                 fidl::ToUnderlying(direction), "type", type_str, "max_packet_size",
                 max_packet_size);

  if (!has_dci_hardware_info_) {
    if (IsAllocCanceled(function_index, config_generation, release_generation)) {
      callback(zx::error(ZX_ERR_CANCELED));
      return;
    }
    uint8_t ep_addr;
    zx_status_t status = AllocEndpointLegacy(function_index, direction, &ep_addr);
    if (status == ZX_OK) {
      callback(zx::ok(ep_addr));
    } else {
      callback(zx::error(status));
    }
    return;
  }

  if (supports_dynamic_ep_sizing_) {
    AllocEndpointDynamicAsync(function_index, config_generation, release_generation, direction,
                              ep_info, max_packet_size, std::move(callback));
    return;
  }

  if (IsAllocCanceled(function_index, config_generation, release_generation)) {
    callback(zx::error(ZX_ERR_CANCELED));
    return;
  }
  uint8_t ep_addr;
  zx_status_t status =
      AllocEndpointBestFit(function_index, direction, ep_info, max_packet_size, &ep_addr);
  if (status == ZX_OK) {
    callback(zx::ok(ep_addr));
  } else {
    callback(zx::error(status));
  }
}

void UsbPeripheral::AllocEndpointDynamicAsync(
    size_t function_index, uint64_t config_generation, uint64_t release_generation,
    fdescriptor::EndpointDirection direction,
    fuchsia_hardware_usb_endpoint::wire::EndpointInfo ep_info, uint32_t max_packet_size,
    fit::callback<void(zx::result<uint8_t>)> callback) {
  if (!dci_.is_valid()) {
    callback(zx::error(ZX_ERR_BAD_STATE));
    return;
  }
  fidl::Arena arena;
  auto alloc_req = fuchsia_hardware_usb_dci::wire::EndpointAllocationRequest::Builder(arena)
                       .direction(direction)
                       .endpoint_type(EndpointInfoToType(ep_info))
                       .max_packet_size(static_cast<uint16_t>(max_packet_size))
                       .Build();

  dci_->AllocEndpoint(alloc_req).Then(
      [this, function_index, config_generation, release_generation, callback = std::move(callback)](
          fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::AllocEndpoint>&
              result) mutable {
        if (!result.ok()) {
          if (!result.is_canceled()) {
            fdf::error("AllocEndpoint failed (framework): {}", result.status_string());
          }
          callback(zx::error(result.status()));
          return;
        }
        if (result->is_error()) {
          fdf::error("AllocEndpoint failed (DCI error): {}",
                     zx_status_get_string(result->error_value()));
          callback(zx::error(result->error_value()));
          return;
        }
        uint8_t ep_addr = result->value()->ep_address;
        uint8_t index = EpAddressToIndex(ep_addr);

        zx::result<uint8_t> res;
        bool need_free = false;
        if (IsAllocCanceled(function_index, config_generation, release_generation)) {
          need_free = true;
          res = zx::error(ZX_ERR_CANCELED);
        } else if (index == 0 || index == 16 || index >= std::size(endpoint_map_)) {
          fdf::error("DCI returned invalid endpoint address {:#x}", ep_addr);
          need_free = true;
          res = zx::error(ZX_ERR_BAD_STATE);
        } else if (endpoint_map_[index].has_value() ||
                   endpoint_teardown_[index].state == EndpointTeardownState::kDisconnecting) {
          fdf::error("DCI returned already allocated endpoint address {:#x}", ep_addr);
          need_free = true;
          res = zx::error(ZX_ERR_ALREADY_BOUND);
        } else {
          ZX_DEBUG_ASSERT(endpoint_teardown_[index].disconnect_waiters.empty());
          endpoint_teardown_[index].state = EndpointTeardownState::kIdle;
          endpoint_teardown_[index].owner_function.reset();
          endpoint_teardown_[index].disconnect_status = ZX_OK;
          endpoint_map_[index] = function_index;
          res = zx::ok(ep_addr);
        }
        if (need_free && dci_.is_valid()) {
          dci_->FreeEndpoint(ep_addr).Then(
              [ep_addr](fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::FreeEndpoint>&
                            free_res) {
                if (!free_res.ok()) {
                  fdf::warn("FreeEndpoint {:#x} failed during validation cleanup (framework): {}",
                            ep_addr, free_res.status_string());
                } else if (free_res->is_error()) {
                  fdf::warn("FreeEndpoint {:#x} failed during validation cleanup (DCI error): {}",
                            ep_addr, zx_status_get_string(free_res->error_value()));
                }
              });
        }
        callback(res);
      });
}

zx_status_t UsbPeripheral::AllocEndpointBestFit(
    size_t function_index, fdescriptor::EndpointDirection direction,
    fuchsia_hardware_usb_endpoint::wire::EndpointInfo ep_info, uint32_t max_packet_size,
    uint8_t* out_address) {
  std::optional<size_t> best_index;
  uint32_t best_fit_size = UINT32_MAX;
  fdescriptor::wire::EndpointType req_type = EndpointInfoToType(ep_info);

  for (size_t i = 0; i < dci_endpoints_.size(); i++) {
    const auto& ep = dci_endpoints_[i];

    // Check direction.
    bool ep_is_in = (ep.ep_address & 0x80) != 0;
    bool req_is_in = (direction == fdescriptor::EndpointDirection::kIn);
    if (ep_is_in != req_is_in) {
      continue;
    }

    // Check if already allocated or tearing down.
    uint8_t ep_index = EpAddressToIndex(ep.ep_address);
    if (endpoint_map_[ep_index].has_value() ||
        endpoint_teardown_[ep_index].state == EndpointTeardownState::kDisconnecting) {
      continue;
    }

    // Check type support and size limit.
    std::optional<uint32_t> ep_max_limit;
    for (const auto& st : ep.supported_types) {
      if (st.endpoint_type == req_type) {
        ep_max_limit = st.max_packet_size_limit;
        break;
      }
    }
    if (!ep_max_limit.has_value() || *ep_max_limit < max_packet_size) {
      continue;
    }

    // Check if it is a better fit.
    if (*ep_max_limit < best_fit_size) {
      best_fit_size = *ep_max_limit;
      best_index = i;
    }
  }

  if (!best_index.has_value()) {
    std::string type_str = EndpointInfoToString(ep_info);
    fdf::error("No suitable endpoint found for type {}, size {}", type_str, max_packet_size);
    return ZX_ERR_NO_RESOURCES;
  }

  const auto& ep = dci_endpoints_[*best_index];
  uint8_t ep_index = EpAddressToIndex(ep.ep_address);
  ZX_DEBUG_ASSERT(endpoint_teardown_[ep_index].disconnect_waiters.empty());
  endpoint_teardown_[ep_index].state = EndpointTeardownState::kIdle;
  endpoint_teardown_[ep_index].owner_function.reset();
  endpoint_teardown_[ep_index].disconnect_status = ZX_OK;
  endpoint_map_[ep_index] = function_index;
  *out_address = ep.ep_address;
  return ZX_OK;
}

zx_status_t UsbPeripheral::AllocEndpointLegacy(size_t function_index,
                                               fdescriptor::EndpointDirection direction,
                                               uint8_t* out_address) {
  uint8_t start, end;

  if (direction == fdescriptor::EndpointDirection::kOut) {
    start = kOutEpStart;
    end = kOutEpEnd;
  } else if (direction == fdescriptor::EndpointDirection::kIn) {
    start = kInEpStart;
    end = kInEpEnd;
  } else {
    fdf::error("Invalid direction.");
    return ZX_ERR_INVALID_ARGS;
  }

  for (uint8_t endpoint_index = start; endpoint_index <= end; endpoint_index++) {
    if (!endpoint_map_[endpoint_index].has_value() &&
        endpoint_teardown_[endpoint_index].state != EndpointTeardownState::kDisconnecting) {
      ZX_DEBUG_ASSERT(endpoint_teardown_[endpoint_index].disconnect_waiters.empty());
      endpoint_teardown_[endpoint_index].state = EndpointTeardownState::kIdle;
      endpoint_teardown_[endpoint_index].owner_function.reset();
      endpoint_teardown_[endpoint_index].disconnect_status = ZX_OK;
      endpoint_map_[endpoint_index] = function_index;
      *out_address = EpIndexToAddress(endpoint_index);
      return ZX_OK;
    }
  }

  fdf::error("Exceeded maximum supported endpoints.");
  return ZX_ERR_NO_RESOURCES;
}

void UsbPeripheral::FreeEndpointInternal(uint8_t ep_addr, std::string_view context,
                                         fit::callback<void()> on_complete) {
  if (!supports_dynamic_ep_sizing_ || !dci_.is_valid()) {
    if (on_complete) {
      on_complete();
    }
    return;
  }
  dci_->FreeEndpoint(ep_addr).Then(
      [ep_addr, context = std::string(context), on_complete = std::move(on_complete)](
          fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::FreeEndpoint>& result) mutable {
        if (!result.ok()) {
          if (!result.is_canceled() && !result.is_peer_closed()) {
            fdf::error("FreeEndpoint {:#x} failed in {} (framework): {}", ep_addr, context,
                       result.status_string());
          }
        } else if (result->is_error()) {
          fdf::error("FreeEndpoint {:#x} failed in {} (DCI error): {}", ep_addr, context,
                     zx_status_get_string(result->error_value()));
        }
        if (on_complete) {
          on_complete();
        }
      });
}

std::vector<UsbPeripheral::EndpointTeardownTarget> UsbPeripheral::RollbackLocalAllocations(
    const std::shared_ptr<AllocContext>& ctx) {
  if (config_generation_ != ctx->config_generation ||
      GetReleaseGeneration(ctx->function_index) != ctx->release_generation) {
    ctx->allocations.interface_nums.clear();
    ctx->allocations.endpoint_addrs.clear();
    ctx->allocations.string_indices.clear();
    ctx->allocated_strings.clear();
    ctx->connected_endpoints_mask = 0;
    return {};
  }
  if (ctx->function_index < functions_.size() && functions_[ctx->function_index] != nullptr) {
    auto& function = GetFunction(ctx->function_index);
    if (function.configuration() < configurations_.size()) {
      auto& configuration = configurations_[function.configuration()];
      for (uint8_t intf : ctx->allocations.interface_nums) {
        if (intf < std::size(configuration.interface_map) &&
            configuration.interface_map[intf] == ctx->function_index) {
          configuration.interface_map[intf].reset();
        }
      }
    }
  }
  for (uint8_t str_idx : ctx->allocated_strings) {
    if (str_idx > 0 && str_idx <= strings_.size() &&
        strings_[str_idx - 1].function_index == ctx->function_index) {
      strings_[str_idx - 1].allocated = false;
      strings_[str_idx - 1].text.clear();
      strings_[str_idx - 1].function_index.reset();
    }
  }
  std::vector<EndpointTeardownTarget> targets;
  for (uint8_t ep_addr : ctx->allocations.endpoint_addrs) {
    uint8_t index = EpAddressToIndex(ep_addr);
    if (index < std::size(endpoint_map_) && endpoint_map_[index] == ctx->function_index) {
      endpoint_map_[index].reset();
      if (index != 0 && index != 16) {
        const bool was_connected = (ctx->connected_endpoints_mask & (uint32_t{1} << index)) != 0;
        if (was_connected || supports_dynamic_ep_sizing_) {
          targets.push_back({
              .ep_index = index,
              .ep_address = ep_addr,
              .owner_function = std::nullopt,
              .disconnect = was_connected,
              .cancel_on_not_supported = false,
          });
        }
      }
    }
  }
  ctx->allocations.interface_nums.clear();
  ctx->allocations.endpoint_addrs.clear();
  ctx->allocations.string_indices.clear();
  ctx->allocated_strings.clear();
  ctx->connected_endpoints_mask = 0;
  return targets;
}

void UsbPeripheral::RollbackAllocations(std::shared_ptr<AllocContext> ctx,
                                        fit::callback<void()> on_complete) {
  TeardownEndpoints(RollbackLocalAllocations(ctx), "rollback", std::move(on_complete));
}

void UsbPeripheral::AllocResources(
    size_t function_index, uint8_t interface_count,
    std::vector<fuchsia_hardware_usb_function::EndpointResource> endpoints,
    std::vector<std::string> strings,
    fit::callback<void(zx::result<ResourceAllocations>)> callback) {
  TRACE_DURATION("usb-peripheral", __func__, "function_index", function_index);

  if (IsStoppingOrClearing() || function_index >= functions_.size() ||
      functions_[function_index] == nullptr) {
    callback(zx::error(ZX_ERR_BAD_STATE));
    return;
  }
  if (pending_endpoint_teardowns_ > 0) {
    const uint64_t config_generation = config_generation_;
    const uint64_t release_generation = GetReleaseGeneration(function_index);
    pending_endpoint_teardown_callbacks_.push_back(
        [this, function_index, config_generation, release_generation, interface_count,
         endpoints = std::move(endpoints), strings = std::move(strings),
         callback = std::move(callback)] mutable {
          if (IsAllocCanceled(function_index, config_generation, release_generation)) {
            callback(zx::error(ZX_ERR_CANCELED));
            return;
          }
          AllocResources(function_index, interface_count, std::move(endpoints), std::move(strings),
                         std::move(callback));
        });
    return;
  }

  auto ctx = std::make_shared<AllocContext>();
  ctx->function_index = function_index;
  ctx->config_generation = config_generation_;
  ctx->release_generation = GetReleaseGeneration(function_index);
  ctx->endpoints = std::move(endpoints);
  ctx->callback = std::move(callback);

  // Allocate interfaces
  for (uint8_t i = 0; i < interface_count; i++) {
    uint8_t intf_num;
    zx_status_t status = AllocInterface(function_index, &intf_num);
    if (status != ZX_OK) {
      RollbackLocalAllocations(ctx);
      ctx->callback(zx::error(status));
      return;
    }
    ctx->allocations.interface_nums.push_back(intf_num);
  }

  // Allocate strings
  for (const std::string& str : strings) {
    uint8_t str_idx;
    zx_status_t status = AllocStringDesc(function_index, str, &str_idx);
    if (status != ZX_OK) {
      RollbackLocalAllocations(ctx);
      ctx->callback(zx::error(status));
      return;
    }
    ctx->allocations.string_indices.push_back(str_idx);
    ctx->allocated_strings.push_back(str_idx);
  }

  // Next, allocate endpoints asynchronously.
  AllocNextEndpoint(std::move(ctx));
}

void UsbPeripheral::AllocNextEndpoint(std::shared_ptr<AllocContext> ctx) {
  if (IsAllocCanceled(ctx->function_index, ctx->config_generation, ctx->release_generation)) {
    auto callback = std::move(ctx->callback);
    RollbackAllocations(std::move(ctx),
                        [cb = std::move(callback)]() mutable { cb(zx::error(ZX_ERR_CANCELED)); });
    return;
  }

  if (ctx->endpoint_index >= ctx->endpoints.size()) {
    ConnectEndpoints(std::move(ctx));
    return;
  }

  const size_t function_index = ctx->function_index;
  const uint64_t config_generation = ctx->config_generation;
  const uint64_t release_generation = ctx->release_generation;
  const auto& ep = ctx->endpoints[ctx->endpoint_index];
  const auto direction = ep.direction();
  const uint32_t max_packet_size = ep.max_packet_size();
  fidl::Arena arena;
  auto wire_ep_info = fidl::ToWire(arena, ep.ep_info());

  AllocEndpointAsync(
      function_index, config_generation, release_generation, direction, wire_ep_info,
      max_packet_size, [this, ctx = std::move(ctx)](zx::result<uint8_t> result) mutable {
        if (IsAllocCanceled(ctx->function_index, ctx->config_generation, ctx->release_generation)) {
          if (result.is_ok()) {
            ctx->allocations.endpoint_addrs.push_back(result.value());
          }
          auto callback = std::move(ctx->callback);
          RollbackAllocations(std::move(ctx), [cb = std::move(callback)]() mutable {
            cb(zx::error(ZX_ERR_CANCELED));
          });
          return;
        }
        if (result.is_error()) {
          auto callback = std::move(ctx->callback);
          RollbackAllocations(std::move(ctx),
                              [cb = std::move(callback), err = result.error_value()]() mutable {
                                cb(zx::error(err));
                              });
          return;
        }
        ctx->allocations.endpoint_addrs.push_back(result.value());
        ctx->endpoint_index++;
        AllocNextEndpoint(std::move(ctx));
      });
}

void UsbPeripheral::ConnectEndpoints(std::shared_ptr<AllocContext> ctx) {
  ctx->connect_index = 0;
  ConnectNextEndpoint(std::move(ctx));
}

void UsbPeripheral::ConnectNextEndpoint(std::shared_ptr<AllocContext> ctx) {
  if (IsAllocCanceled(ctx->function_index, ctx->config_generation, ctx->release_generation)) {
    auto callback = std::move(ctx->callback);
    RollbackAllocations(std::move(ctx),
                        [cb = std::move(callback)]() mutable { cb(zx::error(ZX_ERR_CANCELED)); });
    return;
  }

  while (ctx->connect_index < ctx->endpoints.size() &&
         !ctx->endpoints[ctx->connect_index].endpoint().is_valid()) {
    ctx->connect_index++;
  }

  if (ctx->connect_index >= ctx->endpoints.size()) {
    ctx->callback(zx::ok(std::move(ctx->allocations)));
    return;
  }

  size_t i = ctx->connect_index;
  uint8_t ep_addr = ctx->allocations.endpoint_addrs[i];
  auto endpoint = std::move(ctx->endpoints[i].endpoint());
  ctx->connect_index++;

  ConnectToEndpoint(
      ep_addr, std::move(endpoint),
      [this, ep_addr, ctx = std::move(ctx)](zx_status_t status) mutable {
        if (status == ZX_OK) {
          const uint8_t ep_index = EpAddressToIndex(ep_addr);
          ZX_DEBUG_ASSERT(ep_index < USB_MAX_EPS);
          ctx->connected_endpoints_mask |= (uint32_t{1} << ep_index);
        }
        if (IsAllocCanceled(ctx->function_index, ctx->config_generation, ctx->release_generation)) {
          auto callback = std::move(ctx->callback);
          RollbackAllocations(std::move(ctx), [cb = std::move(callback)]() mutable {
            cb(zx::error(ZX_ERR_CANCELED));
          });
          return;
        }
        if (status != ZX_OK) {
          auto callback = std::move(ctx->callback);
          RollbackAllocations(std::move(ctx), [cb = std::move(callback), status]() mutable {
            cb(zx::error(status));
          });
          return;
        }
        ConnectNextEndpoint(std::move(ctx));
      });
}

void UsbPeripheral::InitInspect() {
  peripheral_state_node_ = usb_peripheral_node_.CreateLazyNode("peripheral_state", [this]() {
    inspect::Inspector inspector;
    auto& root = inspector.GetRoot();

    const bool enumerating = connected_ && state_ != DeviceState::kHostConnected;
    const uint64_t host_connect_count = dci_inspect_.connect_count();
    const uint64_t host_disconnect_count = dci_inspect_.disconnect_count();

    root.CreateBool("unconfiguring_functions", unconfiguring_functions_, &inspector);
    root.CreateBool("clear_in_progress", clear_in_progress_, &inspector);
    root.CreateBool("enumerating", enumerating, &inspector);
    root.CreateUint("config_generation", config_generation_, &inspector);
    root.CreateUint("host_connect_count", host_connect_count, &inspector);
    root.CreateUint("host_disconnect_count", host_disconnect_count, &inspector);
    root.CreateUint("unconfigure_all_count", unconfigure_all_count_, &inspector);
    root.CreateUint("unconfigure_all_error_count", unconfigure_all_error_count_, &inspector);
    root.CreateInt("last_unconfigure_all_duration_ns", last_unconfigure_all_duration_ns_,
                   &inspector);
    root.CreateInt("max_unconfigure_all_duration_ns", max_unconfigure_all_duration_ns_, &inspector);
    root.CreateString("device_state", std::format("{}", state_), &inspector);
    root.CreateUint("active_functions_count", active_functions_count_, &inspector);

    return fpromise::make_ok_promise(std::move(inspector));
  });

  functions_node_ = usb_peripheral_node_.CreateLazyNode("functions", [this]() {
    inspect::Inspector inspector;
    auto& root = inspector.GetRoot();

    for (const auto& func : functions_) {
      if (!func) {
        continue;
      }
      uint32_t interface_mask = 0;
      for (const auto& config : configurations_) {
        for (size_t i = 0; i < std::size(config.interface_map); i++) {
          if (config.interface_map[i] == func->function_index() && i < 32) {
            interface_mask |= (1u << i);
          }
        }
      }
      auto fn_node = root.CreateChild(func->name());
      fn_node.CreateUint("interface_mask", interface_mask, &inspector);
      fn_node.CreateUint("num_interfaces", func->num_interfaces(), &inspector);
      fn_node.CreateBool("registered", func->is_registered_for_inspect(), &inspector);
      fn_node.CreateBool("configured", func->is_configured(), &inspector);
      fn_node.CreateBool("unconfigure_in_flight", func->is_unconfigure_in_flight(), &inspector);
      fn_node.CreateInt("last_unconfigure_duration_ns", func->last_unconfigure_duration_ns(),
                        &inspector);
      fn_node.CreateUint("unconfigure_error_count", func->unconfigure_error_count(), &inspector);
      inspector.emplace(std::move(fn_node));
    }

    return fpromise::make_ok_promise(std::move(inspector));
  });
}

void UsbPeripheral::InitializeDciAsync(usb_peripheral_config::Config config) {
  dci_->GetHardwareInfo().Then(
      [this, config = std::move(config)](
          fidl::WireUnownedResult<fuchsia_hardware_usb_dci::UsbDci::GetHardwareInfo>&
              result) mutable {
        if (!result.ok()) {
          if (result.status() == ZX_ERR_NOT_SUPPORTED) {
            fdf::info("DCI driver does not support GetHardwareInfo, falling back to legacy mode");
            CompleteInit(std::move(config));
            return;
          }
          fdf::error("GetHardwareInfo failed (framework): {}", result.status_string());
          intf_srv_.Stop();
          CompleteStart(zx::error(result.status()));
          return;
        }
        if (result->is_error()) {
          if (result->error_value() == ZX_ERR_NOT_SUPPORTED) {
            fdf::info("DCI driver does not support GetHardwareInfo, falling back to legacy mode");
            CompleteInit(std::move(config));
            return;
          }
          fdf::error("GetHardwareInfo failed (DCI error): {}",
                     zx_status_get_string(result->error_value()));
          intf_srv_.Stop();
          CompleteStart(zx::error(result->error_value()));
          return;
        }

        const auto& info = result->value()->info;
        const bool has_dynamic_ep_sizing = info.has_supports_dynamic_ep_sizing();
        has_dci_hardware_info_ = true;

        if (has_dynamic_ep_sizing) {
          supports_dynamic_ep_sizing_ = info.supports_dynamic_ep_sizing();
        }

        if (info.has_endpoints() && !info.endpoints().empty()) {
          for (const auto& ep : info.endpoints()) {
            DciEndpointInfo local_ep;
            if (!ep.has_ep_address()) {
              fdf::error("DCI endpoint info missing address, ignoring");
              continue;
            }
            uint8_t ep_addr = ep.ep_address();
            uint8_t ep_index = EpAddressToIndex(ep_addr);
            if (ep_index == 0 || ep_index == 16 || ep_index >= USB_MAX_EPS) {
              fdf::error("DCI reported invalid endpoint address {:#x}, ignoring", ep_addr);
              continue;
            }
            local_ep.ep_address = ep_addr;
            if (ep.has_supported_types()) {
              for (const auto& type_info : ep.supported_types()) {
                if (!type_info.has_endpoint_type() || !type_info.has_max_packet_size_limit()) {
                  continue;
                }
                DciSupportedEndpointInfo st{
                    .endpoint_type = type_info.endpoint_type(),
                    .max_packet_size_limit = type_info.max_packet_size_limit(),
                    .min_lead_time = type_info.has_min_lead_time() ? type_info.min_lead_time() : 0,
                };
                local_ep.supported_types.push_back(st);
              }
            }
            dci_endpoints_.push_back(local_ep);
          }
        }

        hardware_info_node_ =
            usb_peripheral_node_.CreateLazyNode("hardware_info", [this, has_dynamic_ep_sizing]() {
              inspect::Inspector inspector;
              auto& root = inspector.GetRoot();
              if (has_dynamic_ep_sizing) {
                root.CreateBool("supports_dynamic_ep_sizing", supports_dynamic_ep_sizing_,
                                &inspector);
              }
              for (const auto& ep : dci_endpoints_) {
                uint32_t max_packet_limit_overall = 0;
                std::string types_str;
                for (const auto& st : ep.supported_types) {
                  if (st.max_packet_size_limit > max_packet_limit_overall) {
                    max_packet_limit_overall = st.max_packet_size_limit;
                  }
                  if (!types_str.empty()) {
                    types_str += ", ";
                  }
                  types_str += EndpointTypeToString(st.endpoint_type);
                }
                auto ep_node = root.CreateChild(std::format("ep_{:#04x}", ep.ep_address));
                ep_node.CreateUint("max_packet_size_limit", max_packet_limit_overall, &inspector);
                ep_node.CreateString("supported_types", types_str, &inspector);
                inspector.emplace(std::move(ep_node));
              }
              return fpromise::make_ok_promise(std::move(inspector));
            });

        CompleteInit(std::move(config));
      });
}

bool UsbPeripheral::ValidateEndpoint(size_t function_index, uint8_t ep_address) const {
  std::optional<uint8_t> index = TryEndpointAddressToIndex(ep_address);
  if (!index.has_value() || *index == 0 || *index == 16) {
    return false;
  }
  return endpoint_map_[*index] == function_index;
}

zx_status_t UsbPeripheral::ValidateDualSpeedSupport(std::string_view descriptor_name) const {
  if (speed_ != fdescriptor::UsbSpeed::kHigh && speed_ != fdescriptor::UsbSpeed::kFull) {
    // USB 3.2 §9.2.6.6 / §9.4.3 & USB 2.0 §9.4.3 / §9.6.2 / §9.6.4: Dual-speed descriptors are
    // valid only for High-Speed-capable devices operating in High-Speed or Full-Speed.
    fdf::debug("{} unsupported at speed {}", descriptor_name, fidl::ToUnderlying(speed_));
    return ZX_ERR_NOT_SUPPORTED;
  }
  if (device_desc_.b_length != 0 && le16toh(device_desc_.bcd_usb) < USB_2_0) {
    fdf::debug("{} unsupported for bcd_usb < {:#x}: {:#x}", descriptor_name, USB_2_0,
               le16toh(device_desc_.bcd_usb));
    return ZX_ERR_NOT_SUPPORTED;
  }
  return ZX_OK;
}

zx_status_t UsbPeripheral::GetConfigurationDescriptor(fdescriptor::DescriptorType desc_type,
                                                      uint8_t config_index, void* buffer,
                                                      size_t length, size_t* out_actual) const {
  if (desc_type == fdescriptor::DescriptorType::kOtherSpeedConfiguration) {
    zx_status_t status = ValidateDualSpeedSupport("OTHER_SPEED_CONFIGURATION");
    if (status != ZX_OK) {
      return status;
    }
  }
  if (config_index >= configurations_.size()) {
    fdf::debug("Invalid configuration index: {}", config_index);
    return ZX_ERR_INVALID_ARGS;
  }
  const auto& config_desc = configurations_[config_index].config_desc;
  if (config_desc.empty()) {
    fdf::error("Configuration descriptor not set");
    return ZX_ERR_INTERNAL;
  }
  if (desc_type != fdescriptor::DescriptorType::kOtherSpeedConfiguration) {
    return CopyDescriptor(config_desc.data(), config_desc.size(), buffer, length, out_actual);
  }
  if (length == 0) {
    *out_actual = 0;
    return ZX_OK;
  }
  std::vector<uint8_t> full_copy = config_desc;
  if (full_copy.size() >= sizeof(usb_descriptor_header_t)) {
    full_copy[1] = fidl::ToUnderlying(fdescriptor::DescriptorType::kOtherSpeedConfiguration);
  }
  // USB 2.0 §9.4.3 / §9.6.4: OTHER_SPEED_CONFIGURATION returns the structure of a
  // configuration descriptor if the device were operating at its other possible speed
  // (Full-Speed = 64-byte Bulk wMaxPacketSize when currently at High-Speed, and High-Speed =
  // 512-byte Bulk wMaxPacketSize when currently at Full-Speed).
  const uint16_t other_bulk_mps = htole16(speed_ == fdescriptor::UsbSpeed::kHigh ? 64 : 512);
  size_t offset = 0;
  while (offset + sizeof(usb_descriptor_header_t) <= full_copy.size()) {
    usb_descriptor_header_t hdr;
    memcpy(&hdr, full_copy.data() + offset, sizeof(hdr));
    if (hdr.b_length < sizeof(usb_descriptor_header_t) ||
        offset + hdr.b_length > full_copy.size()) {
      break;
    }
    if (hdr.b_descriptor_type == fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint) &&
        hdr.b_length >= sizeof(usb_endpoint_info_descriptor_t)) {
      usb_endpoint_info_descriptor_t ep;
      memcpy(&ep, full_copy.data() + offset, sizeof(ep));
      if (usb_ep_is_bulk(&ep)) {
        ep.w_max_packet_size = other_bulk_mps;
        memcpy(full_copy.data() + offset, &ep, sizeof(ep));
      }
    }
    offset += hdr.b_length;
  }
  return CopyDescriptor(full_copy.data(), full_copy.size(), buffer, length, out_actual);
}

zx_status_t UsbPeripheral::GetStringDescriptor(uint8_t string_index, uint16_t lang_id, void* buffer,
                                               size_t length, size_t* out_actual) const {
  constexpr uint16_t kEnglishUsLangId = 0x0409;
  constexpr uint8_t kStringDescType = fidl::ToUnderlying(fdescriptor::DescriptorType::kString);

  if (string_index == 0) {
    // USB 2.0 §9.6.7 / USB 3.2 §9.6.9: String index zero for all languages returns the array of
    // supported two-byte LANGID codes.
    constexpr uint8_t kLangIdDesc[] = {
        4,
        kStringDescType,
        static_cast<uint8_t>(kEnglishUsLangId & 0xFFu),
        static_cast<uint8_t>(kEnglishUsLangId >> 8u),
    };
    return CopyDescriptor(kLangIdDesc, sizeof(kLangIdDesc), buffer, length, out_actual);
  }

  // Accept wIndex == 0 as the default en-US language for callers such as usb-cdc-ecm.
  if (lang_id != 0 && lang_id != kEnglishUsLangId) {
    fdf::debug("Unsupported LANGID {:#x} for string index {}", lang_id, string_index);
    return ZX_ERR_NOT_SUPPORTED;
  }
  // String indices are 1-based.
  const uint8_t zero_based_index = static_cast<uint8_t>(string_index - 1);
  const bool in_bounds = zero_based_index < strings_.size();
  if (!in_bounds || !strings_[zero_based_index].allocated) {
    fdf::debug(
        "UsbPeripheral::GetDescriptor: Invalid string index: {} strings_.size()={} in_bounds={}",
        string_index, strings_.size(), in_bounds);
    return ZX_ERR_INVALID_ARGS;
  }

  // USB 2.0 §9.6.7: String descriptor bLength fits in uint8_t and holds whole UTF-16LE units
  // (2-byte header + up to 126 UTF-16LE code units = 254 bytes).
  uint8_t desc[254];
  desc[1] = kStringDescType;
  std::string_view s = strings_[zero_based_index].text;
  size_t out_idx = sizeof(usb_descriptor_header_t);
  auto write_utf16_le = [&](uint16_t unit) {
    desc[out_idx++] = static_cast<uint8_t>(static_cast<uint32_t>(unit) & 0xFFu);
    desc[out_idx++] = static_cast<uint8_t>(static_cast<uint32_t>(unit) >> 8u);
  };
  for (size_t i = 0; i < s.size();) {
    uint32_t cp = DecodeNextUtf8CodePoint(s, i);
    if (cp <= 0xFFFFu) {
      if (out_idx + sizeof(uint16_t) > sizeof(desc)) {
        break;
      }
      write_utf16_le(static_cast<uint16_t>(cp));
    } else {
      if (out_idx + (2 * sizeof(uint16_t)) > sizeof(desc)) {
        break;
      }
      cp -= 0x10000u;
      write_utf16_le(static_cast<uint16_t>(0xD800u + (cp >> 10u)));
      write_utf16_le(static_cast<uint16_t>(0xDC00u + (cp & 0x3FFu)));
    }
  }
  desc[0] = static_cast<uint8_t>(out_idx);
  return CopyDescriptor(desc, out_idx, buffer, length, out_actual);
}

zx_status_t UsbPeripheral::GetDeviceQualifierDescriptor(void* buffer, size_t length,
                                                        size_t* out_actual) const {
  zx_status_t status = ValidateDualSpeedSupport("DEVICE_QUALIFIER");
  if (status != ZX_OK) {
    return status;
  }
  if (device_desc_.b_length == 0) {
    fdf::error("Device descriptor not set");
    return ZX_ERR_INTERNAL;
  }
  const uint16_t bcd_usb = le16toh(device_desc_.bcd_usb);
  uint8_t max_packet_size0 = 64;
  if (speed_ == fdescriptor::UsbSpeed::kHigh) {
    // USB 2.0 §5.5.3 / §9.6.2: When operating at High-Speed, DEVICE_QUALIFIER describes
    // Full-Speed operation, where valid bMaxPacketSize0 values are {8, 16, 32, 64}.
    switch (device_desc_.b_max_packet_size0) {
      case 8:
      case 16:
      case 32:
      case 64:
        max_packet_size0 = device_desc_.b_max_packet_size0;
        break;
      case 9:
        if (bcd_usb >= USB_3_0) {
          // USB 3.2 §9.2.6.6 / §9.6.1 (Table 9-11): Enhanced SuperSpeed encodes bMaxPacketSize0
          // as exponent 9 (2^9 = 512). Map single-descriptor USB 3.x configs to 64 in USB 2.0
          // mode per USB 2.0 §5.5.3 / §9.6.2.
          max_packet_size0 = 64;
          break;
        }
        [[fallthrough]];
      default:
        // TODO(https://fxbug.dev/592880441): Validate b_max_packet_size0 in SetDeviceDescriptor()
        // and change this fallback to fdf::error + ZX_ERR_INTERNAL.
        fdf::warn("Invalid bMaxPacketSize0 {} (bcdUSB {:#x}) for DEVICE_QUALIFIER; clamping to 64",
                  device_desc_.b_max_packet_size0, bcd_usb);
        max_packet_size0 = 64;
        break;
    }
  }
  usb_device_qualifier_descriptor_t qualifier = {
      .b_length = sizeof(usb_device_qualifier_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDeviceQualifier),
      // Clamp SuperSpeed+ revisions (>= 0x0300) to USB 2.1 (0x0210) per USB 3.2
      // §9.2.6.6 / §9.6.1, preserving USB 2.0 / LPM / USB 2.1 (0x0200, 0x0201, 0x0210).
      .bcd_usb = bcd_usb >= USB_3_0 ? htole16(USB_2_1) : device_desc_.bcd_usb,
      .b_device_class = device_desc_.b_device_class,
      .b_device_sub_class = device_desc_.b_device_sub_class,
      .b_device_protocol = device_desc_.b_device_protocol,
      .b_max_packet_size0 = max_packet_size0,
      // All configurations in configurations_ are dual-speed across High-Speed and Full-Speed,
      // with Bulk endpoint wMaxPacketSize translated dynamically by kOtherSpeedConfiguration
      // (matching Linux drivers/usb/gadget/composite.c device_qual()).
      .b_num_configurations = device_desc_.b_num_configurations,
      .b_reserved = 0,
  };
  return CopyDescriptor(&qualifier, sizeof(qualifier), buffer, length, out_actual);
}

zx_status_t UsbPeripheral::GetDescriptor(uint8_t request_type, uint16_t value, uint16_t index,
                                         void* buffer, size_t length, size_t* out_actual) {
  TRACE_DURATION("usb-peripheral", __func__, "request_type", request_type, "value", value, "index",
                 index);
  ZX_ASSERT(length == 0 || buffer != nullptr);
  if (usb_request_type(request_type) != fdescriptor::RequestType::kStandard) {
    fdf::debug("Unsupported request type: {}", request_type);
    return ZX_ERR_NOT_SUPPORTED;
  }

  auto desc_type = usb_descriptor_type_from_w_value(value);
  if (desc_type == fdescriptor::DescriptorType::kDevice && index == 0 &&
      usb_descriptor_index_from_w_value(value) == 0) {
    if (device_desc_.b_length == 0) {
      fdf::error("Device descriptor not set");
      return ZX_ERR_INTERNAL;
    }
    return CopyDescriptor(&device_desc_, sizeof(device_desc_), buffer, length, out_actual);
  }
  if ((desc_type == fdescriptor::DescriptorType::kConfiguration ||
       desc_type == fdescriptor::DescriptorType::kOtherSpeedConfiguration) &&
      index == 0) {
    return GetConfigurationDescriptor(desc_type, usb_descriptor_index_from_w_value(value), buffer,
                                      length, out_actual);
  }
  if (desc_type == fdescriptor::DescriptorType::kString) {
    return GetStringDescriptor(usb_descriptor_index_from_w_value(value), index, buffer, length,
                               out_actual);
  }
  if (desc_type == fdescriptor::DescriptorType::kDeviceQualifier &&
      usb_descriptor_index_from_w_value(value) == 0 && index == 0) {
    return GetDeviceQualifierDescriptor(buffer, length, out_actual);
  }
  if (desc_type == fdescriptor::DescriptorType::kBos &&
      usb_descriptor_index_from_w_value(value) == 0 && index == 0) {
    // USB 2.0 devices (bcdUSB < USB_2_0_1) without BOS capabilities must stall GET_DESCRIPTOR(BOS).
    if (le16toh(device_desc_.bcd_usb) < USB_2_0_1) {
      fdf::debug("BOS descriptor unsupported for bcd_usb < {:#x}: {:#x}", USB_2_0_1,
                 le16toh(device_desc_.bcd_usb));
      return ZX_ERR_NOT_SUPPORTED;
    }
    usb_bos_descriptor_t bos{
        .b_length = sizeof(usb_bos_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kBos),
        .w_total_length = htole16(sizeof(usb_bos_descriptor_t)),
        .b_num_device_caps = 0,  // No device capabilities.
    };
    return CopyDescriptor(&bos, sizeof(bos), buffer, length, out_actual);
  }

  fdf::debug("Unsupported value: {:#x} index: {}", value, index);
  return ZX_ERR_NOT_SUPPORTED;
}

// This is called by the DCI driver (via a SETUP request) when the USB host selects a configuration
// (e.g. SET_CONFIGURATION).
void UsbPeripheral::SetConfiguration(uint8_t configuration,
                                     fit::callback<void(zx_status_t)> completer) {
  TRACE_DURATION("usb-peripheral", __func__, "configuration", configuration);
  // TODO(b/355271738): Logs added to debug b/355271738. Remove when fixed.
  fdf::info("Configuration {}", configuration);

  if (IsStoppingOrClearing()) {
    if (IsIntentionalTeardown()) {
      fdf::debug("SetConfiguration({}) rejected during intentional teardown (state={}).",
                 configuration, state_);
      completer(ZX_ERR_NOT_SUPPORTED);
    } else {
      fdf::warn("SetConfiguration({}) rejected: peripheral is stopping or clearing (state={}).",
                configuration, state_);
      completer(ZX_ERR_BAD_STATE);
    }
    return;
  }
  if (configuration > configurations_.size()) {
    fdf::error("Invalid configuration value: {} (max {})", configuration, configurations_.size());
    completer(ZX_ERR_INVALID_ARGS);
    return;
  }
  if (unconfiguring_functions_ || configuring_functions_) {
    fdf::info("SetConfiguration({}) deferred: function {}configure in flight.", configuration,
              unconfiguring_functions_ ? "un" : "");
    fit::callback<void(zx_status_t)> canceled_completer;
    if (pending_set_configuration_.has_value()) {
      canceled_completer = std::move(pending_set_configuration_->completer);
    }
    pending_set_configuration_ = PendingSetConfiguration{
        .configuration = configuration,
        .completer = std::move(completer),
    };
    if (canceled_completer) {
      canceled_completer(ZX_ERR_CANCELED);
    }
    return;
  }

  // Configure/unconfigure all functions in parallel and wait for completion.
  //
  // If any function fails to configure, we report the first error we see
  // back to the caller via `completer`.
  std::vector<std::shared_ptr<UsbFunction>> functions_to_configure;
  for (const auto& config : configurations_) {
    for (auto function_index : config.functions) {
      if (function_index >= functions_.size()) {
        fdf::error("Function index {} out of bounds (size {})", function_index, functions_.size());
        completer(ZX_ERR_INVALID_ARGS);
        return;
      }
      if (functions_[function_index] == nullptr) {
        fdf::error("Function index {} is cleared", function_index);
        completer(ZX_ERR_BAD_STATE);
        return;
      }
      functions_to_configure.push_back(functions_[function_index]);
    }
  }

  configuring_functions_ = true;
  fdescriptor::UsbSpeed speed = speed_;
  std::array<uint64_t, USB_MAX_EPS> ep_reset_gen_snapshot = ep_reset_gen_;
  Ep0Session::Handle handle = ep0_session_.Track(std::move(completer));

  std::vector<fpromise::promise<void, zx_status_t>> promises;
  promises.reserve(functions_to_configure.size());
  for (const std::shared_ptr<UsbFunction>& function : functions_to_configure) {
    fpromise::bridge<void, zx_status_t> bridge;
    bool config_match = (configuration > 0) && (function->configuration() == (configuration - 1));
    if (config_match) {
      function->Configure(speed,
                          [completer = std::move(bridge.completer)](zx_status_t status) mutable {
                            if (status == ZX_OK) {
                              completer.complete_ok();
                            } else {
                              completer.complete_error(status);
                            }
                          });
    } else {
      function->Unconfigure([completer = std::move(bridge.completer)](zx_status_t) mutable {
        // Intentionally ignore unconfigure errors on non-matching functions so a failing
        // unconfigure in an inactive configuration does not block activating the new one.
        completer.complete_ok();
      });
    }
    promises.push_back(bridge.consumer.promise_or(fpromise::error(ZX_ERR_CANCELED)));
  }

  auto join_task =
      fpromise::join_promise_vector(std::move(promises))
          .then([this, configuration, ep_reset_gen_snapshot, handle = std::move(handle)](
                    fpromise::result<std::vector<fpromise::result<void, zx_status_t>>>&
                        results) mutable {
            zx_status_t final_status = ZX_OK;
            if (results.is_ok()) {
              for (auto& res : results.value()) {
                if (res.is_error()) {
                  final_status = res.error();
                  break;
                }
              }
            } else {
              final_status = ZX_ERR_CANCELED;
            }

            std::vector<uint8_t> eps_to_clear;
            std::set<uint8_t> previously_stalled_eps;
            if (!handle.is_active()) {
              fdf::debug("SetConfiguration({}) aborted after session reset (state={})",
                         configuration, state_);
            } else if (final_status != ZX_OK) {
              fdf::error("Failed to set configuration: {}", zx_status_get_string(final_status));
            } else {
              // Take this request's completer before resetting the session so other in-flight EP0
              // requests abort without aborting this SET_CONFIGURATION, and keep
              // `pending_set_configuration_` intact for `finalize`.
              Ep0Session::Completer cb = handle.Take();
              configuration_ = configuration;
              dci_inspect_.RecordSetConfiguration(configuration);

              // USB 2.0 § 9.4.7: SetConfiguration resets the halt status and data toggle of
              // each endpoint to not halted. Function drivers disable and re-configure
              // their endpoints during SetConfigured(false) -> SetConfigured(true), which
              // resets hardware toggles before RX requests are queued. Always clear any
              // endpoint still in stalled_eps_, and only issue EndpointClearStall as a
              // fallback for enabled endpoints that were neither re-initialized nor
              // explicitly cleared during the transition.
              for (uint8_t ep : stalled_eps_) {
                eps_to_clear.push_back(ep);
                previously_stalled_eps.insert(ep);
              }
              ClearAllStalledEps();

              if (configuration_ > 0) {
                for (size_t ep_idx = 1; ep_idx < std::size(endpoint_map_); ++ep_idx) {
                  if (ep_idx == 16) {
                    continue;
                  }
                  if (endpoint_map_[ep_idx].has_value() && enabled_eps_[ep_idx] &&
                      ep_reset_gen_[ep_idx] == ep_reset_gen_snapshot[ep_idx]) {
                    uint8_t ep_addr = EpIndexToAddress(static_cast<uint8_t>(ep_idx));
                    if (std::ranges::find(eps_to_clear, ep_addr) == eps_to_clear.end()) {
                      eps_to_clear.push_back(ep_addr);
                    }
                  }
                }
              }

              // USB 2.0 § 9.4.7: SetConfiguration also selects default alternate setting 0
              // for each interface.
              if (configuration_ > 0 && configuration_ <= configurations_.size()) {
                std::fill(std::begin(configurations_[configuration_ - 1].alternate_setting),
                          std::end(configurations_[configuration_ - 1].alternate_setting), 0);
              }

              ResetEp0Session(Ep0EndReason::kReconfigured);
              handle = ep0_session_.Track(std::move(cb));
            }

            // Keep configuring_functions_ = true and pending_set_configuration_ intact until
            // ClearEndpointStalls finishes so overlapping SetConfiguration calls stay serialized
            // and disconnects/teardowns can cancel pending_set_configuration_.
            auto finalize = [this, handle = std::move(handle), final_status] mutable {
              std::optional<PendingSetConfiguration> next_set_config;
              fit::callback<void(zx_status_t)> canceled_next_completer;
              zx_status_t canceled_next_status = ZX_ERR_CANCELED;
              configuring_functions_ = false;
              // Prior disconnects, FunctionUnregistered(), ClearFunctions(), and start failures
              // already discarded any queued request from older sessions. Only cancel a pending
              // request if teardown is currently active; leave it for
              // OnDisconnectUnconfigureComplete() if a disconnect unconfigure batch is still in
              // flight.
              if (pending_set_configuration_.has_value()) {
                if (IsStoppingOrClearing()) {
                  canceled_next_completer = std::move(pending_set_configuration_->completer);
                  canceled_next_status = TeardownCancelStatus();
                  pending_set_configuration_.reset();
                } else if (!unconfiguring_functions_) {
                  next_set_config = std::move(pending_set_configuration_);
                  pending_set_configuration_.reset();
                }
              }
              handle.Complete(final_status);
              if (canceled_next_completer) {
                canceled_next_completer(canceled_next_status);
              }
              if (next_set_config.has_value()) {
                SetConfiguration(next_set_config->configuration,
                                 std::move(next_set_config->completer));
              }
            };

            if (!eps_to_clear.empty()) {
              ClearEndpointStalls(std::move(eps_to_clear), std::move(previously_stalled_eps),
                                  std::move(finalize));
              return;
            }
            finalize();
          });

  executor_->schedule_task(std::move(join_task).wrap_with(scope_));
}

void UsbPeripheral::SetInterface(uint8_t interface, uint8_t alt_setting,
                                 fit::callback<void(zx_status_t)> completer) {
  TRACE_DURATION("usb-peripheral", __func__, "interface", interface, "alt_setting", alt_setting);

  if (IsStoppingOrClearing() || unconfiguring_functions_) {
    fdf::debug("SetInterface rejected during teardown (state={})", state_);
    completer(ZX_ERR_NOT_SUPPORTED);
    return;
  }
  if (configuration_ == 0) {
    fdf::error("SetInterface called before device is configured");
    completer(ZX_ERR_BAD_STATE);
    return;
  }
  if (configuration_ > configurations_.size()) {
    fdf::error("SetInterface: invalid configuration_ {}", configuration_);
    completer(ZX_ERR_BAD_STATE);
    return;
  }
  uint8_t target_config = configuration_;
  const auto& configuration = configurations_[configuration_ - 1];
  if (interface >= std::size(configuration.interface_map)) {
    fdf::error("Invalid interface index: {}", interface);
    completer(ZX_ERR_OUT_OF_RANGE);
    return;
  }

  std::shared_ptr<UsbFunction> function;
  auto function_index = configuration.interface_map[interface];
  if (function_index.has_value()) {
    if (function_index.value() >= functions_.size()) {
      fdf::error("SetInterface: function_index {} out of bounds", function_index.value());
      completer(ZX_ERR_BAD_STATE);
      return;
    }
    function = functions_[function_index.value()];
  }

  if (!function) {
    fdf::error("Function does not exist");
    completer(ZX_ERR_NOT_SUPPORTED);
    return;
  }

  auto func_idx = function->function_index();
  std::array<uint64_t, USB_MAX_EPS> ep_reset_gen_snapshot = ep_reset_gen_;
  Ep0Session::Handle handle = ep0_session_.Track(std::move(completer));
  std::weak_ptr<UsbFunction> weak_function = function;
  // Pass the handle directly (without an fpromise::bridge) so a peer-closed response completes
  // synchronously before on_fidl_error() resets the session with ZX_ERR_CANCELED.
  function->SetInterface(
      interface, alt_setting,
      [this, weak_function = std::move(weak_function), interface, alt_setting, target_config,
       func_idx, ep_reset_gen_snapshot, handle = std::move(handle)](zx_status_t status) mutable {
        if (!handle.is_active()) {
          return;
        }
        if (status != ZX_OK) {
          handle.Complete(status);
          return;
        }
        std::shared_ptr<UsbFunction> function = weak_function.lock();
        if (!function || configuration_ != target_config || configuration_ == 0 ||
            configuration_ > configurations_.size()) {
          handle.Complete(TeardownCancelStatus());
          return;
        }
        // USB 2.0 § 9.4.5: A SetInterface request for an interface resets the halt
        // status and data toggle sequence to 0 for each endpoint associated with that
        // interface.
        std::optional<std::vector<uint8_t>> iface_eps =
            function->GetEndpointsForInterface(interface, alt_setting);

        std::vector<uint8_t> eps_to_clear;
        std::set<uint8_t> previously_stalled_eps;
        configurations_[configuration_ - 1].alternate_setting[interface] = alt_setting;

        std::vector<uint8_t> candidate_eps;
        if (iface_eps.has_value()) {
          candidate_eps = std::move(*iface_eps);
        } else {
          // Fallback ONLY if descriptors are genuinely missing (e.g. mock test
          // functions). Start from ep_idx = 1 since Endpoint 0 (control pipe) is
          // never assigned to functions.
          for (size_t ep_idx = 1; ep_idx < std::size(endpoint_map_); ++ep_idx) {
            if (ep_idx != 16 && endpoint_map_[ep_idx] == func_idx) {
              candidate_eps.push_back(EpIndexToAddress(static_cast<uint8_t>(ep_idx)));
            }
          }
        }
        // Erase each endpoint from stalled_eps_ before calling DCI so USB 2.0 § 9.4.5
        // protocol halt state is cleared even if DCI fails. Always issue
        // EndpointClearStall for endpoints still in stalled_eps_, and only issue it as a
        // fallback for enabled endpoints that the function did not already re-initialize
        // (via DisableEndpoint + ConfigureEndpoint) or clear itself.
        for (uint8_t ep_addr : candidate_eps) {
          const bool was_stalled = stalled_eps_.contains(ep_addr);
          if (was_stalled) {
            previously_stalled_eps.insert(ep_addr);
          }
          ClearStalledEp(ep_addr);
          std::optional<uint8_t> ep_idx = TryEndpointAddressToIndex(ep_addr);
          if (was_stalled ||
              (ep_idx.has_value() && *ep_idx != 0 && *ep_idx != 16 && enabled_eps_[*ep_idx] &&
               ep_reset_gen_[*ep_idx] == ep_reset_gen_snapshot[*ep_idx])) {
            eps_to_clear.push_back(ep_addr);
          }
        }
        if (!eps_to_clear.empty()) {
          ClearEndpointStalls(std::move(eps_to_clear), std::move(previously_stalled_eps),
                              [handle = std::move(handle)] mutable { handle.Complete(ZX_OK); });
          return;
        }
        handle.Complete(ZX_OK);
      });
}

zx::result<size_t> UsbPeripheral::AddFunction(UsbConfiguration& config, FunctionDescriptor desc) {
  TRACE_DURATION("usb-peripheral", __func__);
  ZX_ASSERT(state_ == DeviceState::kNoConfiguration);

  auto function_index = functions_.size();
  auto function = std::make_shared<UsbFunction>(function_index, this, desc, config.index,
                                                config_generation_, dispatcher());
  functions_.emplace_back(std::move(function));

  config.functions.push_back(function_index);
  return zx::ok(function_index);
}

void UsbPeripheral::ClearFunctions(std::optional<fit::callback<void()>> callback,
                                   bool stopping_driver) {
  TRACE_DURATION("usb-peripheral", __func__);
  fdf::debug("{}", __func__);

  if (adding_functions_) {
    fdf::info(
        "UsbPeripheral::ClearFunctions: deferring until in-flight AddFunctionDevices completes "
        "(stopping={})",
        stopping_driver);
    const bool first_deferral = !pending_clear_after_add_.has_value();
    if (first_deferral) {
      pending_clear_after_add_.emplace();
      configuration_ = 0;
    }
    if (stopping_driver) {
      pending_clear_after_add_->stopping_driver = true;
    }
    if (callback) {
      pending_clear_after_add_->callbacks.push_back(std::move(*callback));
    }
    if (first_deferral) {
      auto pending_set_config = std::exchange(pending_set_configuration_, std::nullopt);
      ResetEp0Session(Ep0EndReason::kIntentionalTeardown);
      if (pending_set_config.has_value() && pending_set_config->completer) {
        pending_set_config->completer(ZX_ERR_NOT_SUPPORTED);
      }
    }
    return;
  }

  DeviceState prev_state = state_;
  if (stopping_driver) {
    SetState(DeviceState::kStoppingDriver);
    if (prev_state == DeviceState::kNoConfiguration && !clear_in_progress_ &&
        pending_endpoint_teardowns_ == 0) {
      auto pending_set_config = std::exchange(pending_set_configuration_, std::nullopt);
      ResetEp0Session(Ep0EndReason::kIntentionalTeardown);
      if (pending_set_config.has_value() && pending_set_config->completer) {
        pending_set_config->completer(ZX_ERR_NOT_SUPPORTED);
      }
      if (callback && *callback) {
        (*callback)();
      }
      return;
    }
  }

  ClearAllStalledEps();
  ClearAllEnabledEps();
  if (callback) {
    on_all_functions_cleared_.push_back(std::move(*callback));
  }
  if (clear_in_progress_ || prev_state == DeviceState::kClearingFunctions ||
      prev_state == DeviceState::kStoppingDriver) {
    fdf::info("Already in process of clearing the functions (state={})", state_);
    if (stopping_driver) {
      ResetEp0Session(Ep0EndReason::kIntentionalTeardown);
    }
    CheckAllFunctionsCleared();
    return;
  }

  if (!stopping_driver) {
    fdf::info(
        "UsbPeripheral::ClearFunctions: starting teardown (state from {} to kClearingFunctions)",
        state_);
    SetState(DeviceState::kClearingFunctions);
  }
  clear_in_progress_ = true;

  fit::callback<void(zx_status_t)> canceled_completer;
  if (pending_set_configuration_.has_value()) {
    canceled_completer = std::move(pending_set_configuration_->completer);
    pending_set_configuration_.reset();
  }

  std::vector<std::weak_ptr<UsbFunction>> to_teardown;
  for (const std::shared_ptr<UsbFunction>& function : functions_) {
    if (function) {
      to_teardown.push_back(function);
      fdf::info("UsbPeripheral::ClearFunctions: tearing down function {}",
                function->function_index());
    }
  }
  configuration_ = 0;

  // Cooperative teardown: unconfigure each function before stopping the controller and
  // removing child nodes.
  std::vector<fit::callback<void()>> immediate_callbacks;
  std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure = BeginUnconfigureFunctions(
      [this, to_teardown = std::move(to_teardown)]() mutable {
        fdf::info("All functions logical teardown complete. Stopping controller.");
        CompleteFunctionsTeardown(std::move(to_teardown));
      },
      /*prioritize_callback=*/false, &immediate_callbacks);

  ResetEp0Session(Ep0EndReason::kIntentionalTeardown);
  if (canceled_completer) {
    canceled_completer(TeardownCancelStatus());
  }

  ScheduleUnconfigureBatch(std::move(functions_to_unconfigure), std::move(immediate_callbacks));
}

void UsbPeripheral::CompleteFunctionsTeardown(std::vector<std::weak_ptr<UsbFunction>> to_teardown) {
  StopController([this, to_teardown = std::move(to_teardown)](zx_status_t status) mutable {
    if (status != ZX_OK) {
      fdf::error("Failed to stop controller during teardown: {}", zx_status_get_string(status));
    }

    fit::callback<void(zx_status_t)> canceled_completer;
    if (pending_set_configuration_.has_value()) {
      canceled_completer = std::move(pending_set_configuration_->completer);
      pending_set_configuration_.reset();
    }
    configurations_.clear();
    std::vector<EndpointTeardownTarget> endpoints_to_teardown;
    for (size_t i = 0; i < std::size(endpoint_map_); i++) {
      if (endpoint_map_[i].has_value() && i != 0 && i != 16) {
        const uint8_t ep_index = static_cast<uint8_t>(i);
        endpoints_to_teardown.push_back({
            .ep_index = ep_index,
            .ep_address = EpIndexToAddress(ep_index),
            .owner_function = endpoint_map_[i],
            .disconnect = true,
            .cancel_on_not_supported = true,
        });
      }
      endpoint_map_[i].reset();
    }
    ClearAllStalledEps();
    ClearAllEnabledEps();
    // Drop function-owned strings. Keep the device identity (VID, manufacturer, serial and the
    // other base fields) so GetConfiguration() can still report it while unconfigured, but reset
    // the PID, product string and configuration count, which describe the cleared functions.
    for (StringDescriptor& str : strings_) {
      if (str.function_index.has_value()) {
        str = {};
      }
    }
    if (device_desc_.i_product != 0 && device_desc_.i_product <= strings_.size()) {
      strings_[device_desc_.i_product - 1] = {};
    }
    device_desc_.b_length = 0;
    device_desc_.b_descriptor_type = 0;
    device_desc_.i_product = 0;
    device_desc_.id_product = 0;
    device_desc_.b_num_configurations = 0;
    while (!strings_.empty() && !strings_.back().allocated) {
      strings_.pop_back();
    }

    if (canceled_completer) {
      canceled_completer(TeardownCancelStatus());
    }

    auto finish_removal = [this, to_teardown = std::move(to_teardown)]() {
      for (const std::weak_ptr<UsbFunction>& weak_function : to_teardown) {
        if (std::shared_ptr<UsbFunction> function = weak_function.lock()) {
          fdf::info("UsbPeripheral: Requesting removal for function index {}",
                    function->function_index());
          function->RequestRemoval();
        }
      }

      // If no functions remain (e.g. to_teardown was empty or all functions were already unbound),
      // trigger completion immediately.
      clear_in_progress_ = false;
      if (HasActiveFunctions()) {
        return;
      }
      CheckAllFunctionsCleared();
    };

    // Disconnect all endpoints that were allocated to functions, falling back to UsbDciCancelAll()
    // only when the DCI does not support DisconnectEndpoint().
    // EP0 is managed directly by the controller driver and is reset in StopController().
    // We avoid sweeping unallocated endpoints because controller drivers like dwc3 return
    // ZX_ERR_INVALID_ARGS when DisconnectEndpoint or CancelAll is called on endpoints that are not
    // allocated. Disconnecting here cancels and drains in-flight transfers and unbinds any active
    // endpoint channels (including endpoints handed off to another process) even though
    // endpoint_map_ is cleared before child removal.
    TeardownEndpoints(endpoints_to_teardown, "teardown");
    if (pending_endpoint_teardowns_ > 0) {
      pending_endpoint_teardown_callbacks_.push_back(std::move(finish_removal));
      return;
    }
    finish_removal();
  });
}

void UsbPeripheral::CheckAllFunctionsCleared() {
  if (HasActiveFunctions() || clear_in_progress_) {
    return;
  }
  if (adding_functions_) {
    check_functions_cleared_after_add_ = true;
    return;
  }
  if (pending_endpoint_teardowns_ > 0) {
    check_all_functions_cleared_pending_ = true;
    return;
  }
  check_functions_cleared_after_add_ = false;
  check_all_functions_cleared_pending_ = false;
  for (EndpointTeardownEntry& entry : endpoint_teardown_) {
    ZX_DEBUG_ASSERT(entry.state != EndpointTeardownState::kDisconnecting);
    ZX_DEBUG_ASSERT(entry.disconnect_waiters.empty());
    entry.state = EndpointTeardownState::kIdle;
    entry.owner_function.reset();
    entry.disconnect_status = ZX_OK;
  }
  functions_.clear();
  resource_release_generations_.clear();
  config_generation_++;  // Increment configuration generation fence.
  const bool intentional_teardown = IsIntentionalTeardown();
  if (state_ != DeviceState::kStoppingDriver) {
    if (configurations_.empty() || !on_all_functions_cleared_.empty()) {
      SetState(DeviceState::kNoConfiguration);
    } else if (state_ != DeviceState::kUnregisteringFunction) {
      SetState(DeviceState::kWaitForFunctionBind);
    }
  }
  ResetEp0Session(intentional_teardown ? Ep0EndReason::kIntentionalTeardown
                                       : Ep0EndReason::kUnexpectedUnbind);
  bool send_event = listener_.is_valid();
  std::vector<fit::callback<void()>> callbacks = std::move(on_all_functions_cleared_);
  on_all_functions_cleared_.clear();

  if (send_event) {
    fdf::info("UsbPeripheral: Sending FunctionsCleared event");
    if (fidl::Status status = listener_->FunctionsCleared(); !status.ok()) {
      fdf::error("Failed to send FunctionsCleared request: {}", status.status_string());
    }
  }

  for (auto& callback : callbacks) {
    if (callback) {
      callback();
    }
  }
}

void UsbPeripheral::FunctionCleared(size_t function_index, uint64_t config_generation) {
  // Note: When a function's node unbinds (`OnNodeControllerUnbound`), `CloseFunctionInterface()`
  // is called prior to `FunctionCleared()`, which invokes `FunctionUnregistered()` to transition
  // the peripheral through `kUnregisteringFunction`, drain `SetConfigured(false)` across remaining
  // functions, and stop the controller.
  std::shared_ptr<UsbFunction> deferred_destroy;

  fdf::info("UsbPeripheral: FunctionCleared called for index {} (generation {}).", function_index,
            config_generation);

  if (config_generation < config_generation_) {
    fdf::info(
        "UsbPeripheral: Discarding stale unbind callback from old config generation {} (current {})",
        config_generation, config_generation_);
    return;
  }

  if (function_index < functions_.size() && functions_[function_index] != nullptr) {
    fdf::info("UsbPeripheral: Removing function object for index {} from active list.",
              function_index);
    deferred_destroy = std::move(functions_[function_index]);
    functions_[function_index] = nullptr;
    ReleaseResources(function_index);
  }

  deferred_destroy.reset();
  CheckAllFunctionsCleared();
}

void UsbPeripheral::AddFunctionDevices(fit::callback<void(zx_status_t)> on_complete) {
  TRACE_DURATION("usb-peripheral", __func__);
  fdf::debug("{}", __func__);
  ZX_ASSERT(!adding_functions_);

  std::vector<size_t> function_indices;
  for (const auto& configuration : configurations_) {
    for (auto function_index : configuration.functions) {
      if (function_index >= functions_.size() || functions_[function_index] == nullptr) {
        continue;
      }
      function_indices.push_back(function_index);
    }
  }

  if (function_indices.empty()) {
    on_complete(ZX_OK);
    return;
  }

  adding_functions_ = true;
  pending_add_children_ = function_indices.size();
  pending_add_functions_completer_ = std::move(on_complete);

  for (size_t function_index : function_indices) {
    auto& function = GetFunction(function_index);
    function.AddChild(
        child_node_, outgoing(), mac_address_metadata_, serial_number_metadata_,
        [this, function_index](zx::result<> result) {
          if (result.is_ok()) {
            IncrementActiveFunctions();
          } else if (result.status_value() != ZX_ERR_ALREADY_BOUND) {
            const std::string name =
                (function_index < functions_.size() && functions_[function_index] != nullptr)
                    ? functions_[function_index]->name()
                    : "<removed>";
            fdf::error("Failed to add child {}: {}; Continuing on to next.", name, result);
          }
          ZX_ASSERT(pending_add_children_ > 0);
          if (--pending_add_children_ == 0) {
            FinishAddFunctionDevices();
          }
        });
  }
}

void UsbPeripheral::FinishAddFunctionDevices() {
  adding_functions_ = false;
  auto completer = std::exchange(pending_add_functions_completer_, nullptr);

  if (pending_clear_after_add_.has_value()) {
    check_functions_cleared_after_add_ = false;
    PendingClearFunctions pending = std::move(*pending_clear_after_add_);
    pending_clear_after_add_.reset();

    if (completer) {
      completer(ZX_ERR_CANCELED);
    }

    fit::callback<void()> combined_cb = [callbacks = std::move(pending.callbacks)]() mutable {
      for (auto& cb : callbacks) {
        if (cb) {
          cb();
        }
      }
    };
    ClearFunctions(std::move(combined_cb), pending.stopping_driver);
    return;
  }

  if (completer) {
    completer(ZX_OK);
  }
  if (std::exchange(check_functions_cleared_after_add_, false)) {
    CheckAllFunctionsCleared();
  }
}

void UsbPeripheral::DispatchControlToFunctions(const fdescriptor::wire::UsbSetup& setup,
                                               std::vector<uint8_t> write_data,
                                               std::vector<std::weak_ptr<UsbFunction>> functions,
                                               size_t index, bool is_device_recipient,
                                               Ep0Session::Handle handle) {
  std::shared_ptr<UsbFunction> function;
  while (index < functions.size()) {
    function = functions[index].lock();
    if (function) {
      break;
    }
    ++index;
  }
  if (!function) {
    if (is_device_recipient) {
      fdf::debug(
          "CommonControl: USB_RECIP_DEVICE request {:#02X} (req: {:#02X}) not handled by any function",
          setup.bm_request_type, setup.b_request);
    }
    handle.Complete(zx::error(ZX_ERR_NOT_SUPPORTED));
    return;
  }

  std::vector<uint8_t> next_write_data;
  if (is_device_recipient && index + 1 < functions.size()) {
    next_write_data = write_data;
  }
  // Pass the handle and weak pointers directly (without an fpromise::bridge) so a peer-closed
  // response completes synchronously before on_fidl_error() resets the session, and the FIDL
  // ResponseContext never extends a UsbFunction's lifetime.
  function->Control(
      setup, write_data,
      [this, setup, write_data = std::move(next_write_data), functions = std::move(functions),
       index, is_device_recipient,
       handle = std::move(handle)](UsbFunction::ControlResult outcome) mutable {
        if (!handle.is_active()) {
          return;
        }
        // Stop on fatal FIDL transport errors (including peer-close epitaphs) because FIDL runs
        // ReleaseResponseContexts() before on_fidl_error() resets the session; otherwise a failed
        // function interface would forward to the next function or collapse into
        // ZX_ERR_NOT_SUPPORTED.
        if (outcome.result.is_ok() || !is_device_recipient || outcome.transport_error) {
          handle.Complete(std::move(outcome.result));
          return;
        }
        DispatchControlToFunctions(setup, std::move(write_data), std::move(functions), index + 1,
                                   is_device_recipient, std::move(handle));
      });
}

void UsbPeripheral::CommonControl(const fdescriptor::wire::UsbSetup& setup,
                                  std::span<const uint8_t> write_buffer,
                                  fit::callback<void(zx::result<std::vector<uint8_t>>)> completer) {
  uint8_t request_type = setup.bm_request_type;
  uint8_t direction = request_type & fdescriptor::kEndpointDirectionMask;
  uint8_t request = setup.b_request;
  uint16_t value = le16toh(setup.w_value);
  uint16_t index = le16toh(setup.w_index);
  uint16_t length = le16toh(setup.w_length);

  TRACE_DURATION("usb-peripheral", __func__, "request_type", request_type, "value", value, "index",
                 index);

  if (direction == fdescriptor::EndpointDirection::kOut && length > write_buffer.size()) {
    fdf::warn("CommonControl: write buffer too small (length: {}, buffer size: {})", length,
              write_buffer.size());
    completer(zx::error(ZX_ERR_BUFFER_TOO_SMALL));
    return;
  }
  if (write_buffer.size() > 0 && write_buffer.data() == nullptr) {
    fdf::error("CommonControl: write buffer data is null but size is {}", write_buffer.size());
    completer(zx::error(ZX_ERR_INVALID_ARGS));
    return;
  }

  fdf::debug("usb_dev_control type={:#02X}, req={}, value={}, index={}, length={}", request_type,
             request, value, index, length);

  switch (request_type & fdescriptor::kRequestRecipientMask) {
    case fidl::ToUnderlying(fdescriptor::RequestRecipient::kDevice): {
      // handle standard device requests
      if (request_type == kStandardDeviceIn &&
          request == fdescriptor::StandardRequest::kGetDescriptor) {
        std::vector<uint8_t> read_data_vec(length);
        size_t out_read_actual = 0;
        zx_status_t status = GetDescriptor(request_type, value, index, read_data_vec.data(), length,
                                           &out_read_actual);
        if (status == ZX_OK) {
          read_data_vec.resize(out_read_actual);
          completer(zx::ok(std::move(read_data_vec)));
        } else {
          completer(zx::error(status));
        }
        return;
      }
      if (request_type == kStandardDeviceOut &&
          request == fdescriptor::StandardRequest::kSetConfiguration && length == 0) {
        SetConfiguration(static_cast<uint8_t>(value),
                         [completer = std::move(completer)](zx_status_t status) mutable {
                           if (status == ZX_OK) {
                             completer(zx::ok(std::vector<uint8_t>()));
                           } else {
                             completer(zx::error(status));
                           }
                         });
        return;
      }
      if (request_type == kStandardDeviceIn &&
          request == fdescriptor::StandardRequest::kGetConfiguration && length > 0) {
        completer(zx::ok(std::vector<uint8_t>{configuration_}));
        return;
      }
      // Per USB 2.0 Spec Section 9.4.5 / USB 3.0 Spec Section 9.4.5, GET_STATUS to
      // RequestRecipient::kDevice returns a
      // 16-bit status word containing two feature flags:
      //   Bit 0: Self Powered (1 = self-powered, 0 = bus-powered)
      //   Bit 1: Remote Wakeup (1 = remote wakeup enabled, 0 = disabled)
      // All other bits are reserved and must be zero.
      // TODO(https://fxbug.dev/533013195): Add an API to get the current config (power and remote
      // wakeup) from the system or active peripheral configuration, and update these status flags
      // dynamically rather than returning static feature bits.
      if (request_type == kStandardDeviceIn &&
          request == fdescriptor::StandardRequest::kGetStatus) {
        if (value != 0 || index != 0 || length != 2) {
          completer(zx::error(ZX_ERR_INVALID_ARGS));
          return;
        }
        std::vector<uint8_t> read_data_vec(length, 0);
        read_data_vec[0] = static_cast<uint8_t>(fdescriptor::kDeviceStatusSelfPowered);
        completer(zx::ok(std::move(read_data_vec)));
        return;
      }
      // Delegate to one of the function drivers.
      // RequestRecipient::kDevice should
      // only be used when there is a single active interface. But just to be conservative, try all
      // the available interfaces.
      if (configuration_ == 0) {
        completer(zx::error((IsStoppingOrClearing() || unconfiguring_functions_)
                                ? ZX_ERR_NOT_SUPPORTED
                                : ZX_ERR_BAD_STATE));
        return;
      }
      if (configuration_ > configurations_.size()) {
        fdf::error("CommonControl: invalid configuration_ {}", configuration_);
        completer(zx::error(ZX_ERR_BAD_STATE));
        return;
      }
      std::vector<std::weak_ptr<UsbFunction>> funcs_to_call;
      const auto& configuration = configurations_[configuration_ - 1];
      for (size_t function_index : configuration.functions) {
        if (function_index < functions_.size() && functions_[function_index]) {
          funcs_to_call.push_back(functions_[function_index]);
        }
      }

      DispatchControlToFunctions(setup,
                                 std::vector<uint8_t>(write_buffer.begin(), write_buffer.end()),
                                 std::move(funcs_to_call), 0, /*is_device_recipient=*/true,
                                 ep0_session_.Track(std::move(completer)));
      return;
    }
    case fidl::ToUnderlying(fdescriptor::RequestRecipient::kInterface): {
      uint8_t interface_num = static_cast<uint8_t>(index & 0xFF);
      if (request_type == kStandardInterfaceOut &&
          request == fdescriptor::StandardRequest::kSetInterface && length == 0) {
        SetInterface(interface_num, static_cast<uint8_t>(value),
                     [completer = std::move(completer)](zx_status_t status) mutable {
                       if (status == ZX_OK) {
                         completer(zx::ok(std::vector<uint8_t>()));
                       } else {
                         completer(zx::error(status));
                       }
                     });
        return;
      }

      if (configuration_ == 0) {
        if (IsStoppingOrClearing() || unconfiguring_functions_) {
          fdf::debug("Control request received for interface during teardown (state={})", state_);
          completer(zx::error(ZX_ERR_NOT_SUPPORTED));
        } else {
          fdf::error("Control request received for interface before configuration");
          completer(zx::error(ZX_ERR_BAD_STATE));
        }
        return;
      }
      if (configuration_ > configurations_.size()) {
        fdf::error("CommonControl: invalid configuration_ {}", configuration_);
        completer(zx::error(ZX_ERR_BAD_STATE));
        return;
      }
      const auto& configuration = configurations_[configuration_ - 1];
      const auto& interface_map = configuration.interface_map;
      if (interface_num >= std::size(interface_map) || !interface_map[interface_num].has_value()) {
        fdf::warn(
            "CommonControl: USB_RECIP_INTERFACE index {} (interface {}) out of range or unassigned (max {})",
            index, interface_num, std::size(interface_map));
        completer(zx::error(ZX_ERR_OUT_OF_RANGE));
        return;
      }
      uint8_t alt_setting = configuration.alternate_setting[interface_num];
      std::shared_ptr<UsbFunction> function;
      auto function_index = interface_map[interface_num];
      if (function_index.has_value() && function_index.value() < functions_.size()) {
        function = functions_[function_index.value()];
      }
      if (request_type == kStandardInterfaceIn &&
          request == fdescriptor::StandardRequest::kGetStatus) {
        if (value != 0 || (index & 0xFF00u) != 0 || length != 2) {
          completer(zx::error(ZX_ERR_INVALID_ARGS));
          return;
        }
        std::vector<uint8_t> read_data_vec(length, 0);
        completer(zx::ok(std::move(read_data_vec)));
        return;
      }
      if (request_type == kStandardInterfaceIn &&
          request == fdescriptor::StandardRequest::kGetInterface && length == 1) {
        completer(zx::ok(std::vector<uint8_t>{alt_setting}));
        return;
      }

      if (function) {
        DispatchControlToFunctions(
            setup, std::vector<uint8_t>(write_buffer.begin(), write_buffer.end()), {function}, 0,
            /*is_device_recipient=*/false, ep0_session_.Track(std::move(completer)));
        return;
      }
      break;
    }
    case fidl::ToUnderlying(fdescriptor::RequestRecipient::kEndpoint): {
      if ((index & 0xFF00u) != 0) {
        fdf::warn("CommonControl: USB_RECIP_ENDPOINT invalid wIndex {:#04x}", index);
        completer(zx::error(ZX_ERR_INVALID_ARGS));
        return;
      }
      uint8_t ep_addr = static_cast<uint8_t>(index);
      std::optional<uint8_t> ep_index = TryEndpointAddressToIndex(ep_addr);
      if (!ep_index.has_value()) {
        fdf::warn("CommonControl: USB_RECIP_ENDPOINT reserved bits set in ep_addr {:#02x}",
                  ep_addr);
        completer(zx::error(ZX_ERR_INVALID_ARGS));
        return;
      }
      bool is_ep0 = (*ep_index == 0 || *ep_index == 16);
      std::shared_ptr<UsbFunction> function;
      if (!is_ep0) {
        if (configuration_ == 0) {
          completer(zx::error((IsStoppingOrClearing() || unconfiguring_functions_)
                                  ? ZX_ERR_NOT_SUPPORTED
                                  : ZX_ERR_BAD_STATE));
          return;
        }
        auto function_index = endpoint_map_[*ep_index];
        if (!function_index.has_value()) {
          fdf::warn("CommonControl: USB_RECIP_ENDPOINT ep index {} not allocated (raw index: {})",
                    *ep_index, index);
          completer(zx::error(ZX_ERR_NOT_FOUND));
          return;
        }
        if (function_index.value() < functions_.size()) {
          function = functions_[function_index.value()];
        }
      }

      if (request_type == kStandardEndpointIn &&
          request == fdescriptor::StandardRequest::kGetStatus) {
        if (value != 0 || length != 2) {
          completer(zx::error(ZX_ERR_INVALID_ARGS));
          return;
        }
        uint16_t status = 0;
        if (!is_ep0 && stalled_eps_.contains(ep_addr)) {
          status = fdescriptor::kEndpointStatusHalted;
        }
        std::vector<uint8_t> read_data_vec = {static_cast<uint8_t>(status & 0xFF),
                                              static_cast<uint8_t>(status >> 8)};
        completer(zx::ok(std::move(read_data_vec)));
        return;
      }
      if (request_type == kStandardEndpointOut &&
          request == fdescriptor::StandardRequest::kSetFeature) {
        if (value != fdescriptor::FeatureSelector::kEndpointHalt || length != 0) {
          completer(zx::error(ZX_ERR_INVALID_ARGS));
          return;
        }
        if (is_ep0) {
          completer(zx::error(ZX_ERR_NOT_SUPPORTED));
          return;
        }
        Ep0Session::Handle handle = ep0_session_.Track(std::move(completer));
        UsbDciEndpointSetStall(ep_addr, [handle = std::move(handle)](zx_status_t status) mutable {
          handle.Complete(status);
        });
        return;
      }
      if (request_type == kStandardEndpointOut &&
          request == fdescriptor::StandardRequest::kClearFeature) {
        if (value != fdescriptor::FeatureSelector::kEndpointHalt || length != 0) {
          completer(zx::error(ZX_ERR_INVALID_ARGS));
          return;
        }
        if (!is_ep0) {
          Ep0Session::Handle handle = ep0_session_.Track(std::move(completer));
          UsbDciEndpointClearStall(
              ep_addr, [this, ep_addr, handle = std::move(handle)](zx_status_t status) mutable {
                if (status != ZX_OK) {
                  if (IsIntentionalTeardownFor(handle.end_reason()) && IsDciTeardownError(status)) {
                    fdf::debug(
                        "CommonControl: EndpointClearStall(0x{:02x}) aborted during intentional "
                        "teardown: {}",
                        ep_addr, zx_status_get_string(status));
                  } else {
                    fdf::error("CommonControl: EndpointClearStall(0x{:02x}) failed: {}", ep_addr,
                               zx_status_get_string(status));
                  }
                }
                handle.Complete(status);
              });
          return;
        }
        completer(zx::ok(std::vector<uint8_t>()));
        return;
      }
      if (usb_request_type(request_type) == fdescriptor::RequestType::kStandard) {
        break;
      }
      // delegate to the function driver for the endpoint
      if (function) {
        DispatchControlToFunctions(
            setup, std::vector<uint8_t>(write_buffer.begin(), write_buffer.end()), {function}, 0,
            /*is_device_recipient=*/false, ep0_session_.Track(std::move(completer)));
        return;
      }
      break;
    }
    default:
      break;
  }

  fdf::debug(
      "CommonControl: Unhandled request (type: {:#02X}, req: {:#02X}, value: {:#04X}, index: {:#04X})",
      request_type, request, value, index);
  completer(zx::error(ZX_ERR_NOT_SUPPORTED));
}

void UsbPeripheral::OnHostConnectionChanged(bool connected, fit::callback<void()> on_complete) {
  TRACE_DURATION("usb-peripheral", __func__);

  fdf::info("OnHostConnectionChanged: current_state={} connected={}", state_, connected);
  dci_inspect_.UpdateConnectionStatus(connected, speed_);

  connected_ = connected;

  if (connected) {
    // Allow transition from kStarting as well, because DCI may deliver SetConnected(true) while
    // the async StartController() call is still in flight.
    if (state_ == DeviceState::kPeripheralReady || state_ == DeviceState::kStarting) {
      SetState(DeviceState::kHostConnected);
    } else if (state_ == DeviceState::kHostConnected && unconfiguring_functions_) {
      fdf::info("Host reconnected while function unconfigure is in flight; remaining connected.");
    } else {
      fdf::info("Host connected event ignored in state {}", state_);
    }
    if (on_complete) {
      on_complete();
    }
    return;
  }

  // Disconnect event.
  fit::callback<void(zx_status_t)> canceled_completer;
  if (pending_set_configuration_.has_value()) {
    canceled_completer = std::move(pending_set_configuration_->completer);
    pending_set_configuration_.reset();
  }

  // Only unconfigure functions when in `kHostConnected` or `kPeripheralReady`, or when an
  // unconfigure batch is already in flight (`unconfiguring_functions_ == true`).
  // In particular, if `IsStoppingOrClearing()` is true (`kUnregisteringFunction`,
  // `kClearingFunctions`, or `kStoppingDriver`) and `unconfiguring_functions_` is false,
  // all functions have already finished unconfiguring (e.g. `Dwc2::StopController()` calling
  // `SetConnected(false)` during controller stop); we reply immediately without scheduling a
  // redundant unconfigure batch.
  if (!(unconfiguring_functions_ || state_ == DeviceState::kHostConnected ||
        state_ == DeviceState::kPeripheralReady)) {
    fdf::info("Host disconnected event ignored in state {}", state_);
    if (canceled_completer) {
      canceled_completer(TeardownCancelStatus());
    }
    if (on_complete) {
      on_complete();
    }
    return;
  }

  configuration_ = 0;
  // When a host disconnects, we must NOT transition the state to kPeripheralReady
  // immediately. If we do, parent regulator or PHY drivers are permitted to cut the
  // controller power rails and gate internal bus and PHY clocks.
  // To prevent unconfigure/endpoint-disable calls from executing on powered-down hardware, we
  // keep the driver state in kHostConnected while function unconfigurations are executing.
  // This guarantees a powered, live core for a clean teardown. Once all unconfigure promises
  // resolve, we cleanly transition to kPeripheralReady.
  std::vector<fit::callback<void()>> immediate_callbacks;
  std::vector<std::shared_ptr<UsbFunction>> functions_to_unconfigure = BeginUnconfigureFunctions(
      [this, on_complete = std::move(on_complete)]() mutable {
        OnDisconnectUnconfigureComplete(std::move(on_complete));
      },
      /*prioritize_callback=*/true, &immediate_callbacks);

  ResetEp0Session(IsIntentionalTeardown() ? Ep0EndReason::kIntentionalTeardown
                                          : Ep0EndReason::kDisconnected);
  if (canceled_completer) {
    canceled_completer(TeardownCancelStatus());
  }

  ScheduleUnconfigureBatch(std::move(functions_to_unconfigure), std::move(immediate_callbacks));
}

void UsbPeripheral::OnDisconnectUnconfigureComplete(fit::callback<void()> on_complete) {
  if (state_ == DeviceState::kHostConnected || state_ == DeviceState::kPeripheralReady) {
    ClearAllStalledEps();
    ClearAllEnabledEps();
    if (!connected_) {
      fdf::info("All functions unconfigured on disconnect. Transitioning to kPeripheralReady.");
      configuration_ = 0;
      SetState(DeviceState::kPeripheralReady);
    } else {
      fdf::info("Host reconnected during async teardown. Remaining in kHostConnected.");
      SetState(DeviceState::kHostConnected);
    }
  }

  std::optional<PendingSetConfiguration> pending_set_config;
  fit::callback<void(zx_status_t)> canceled_task_completer;
  if (pending_set_configuration_.has_value()) {
    if (state_ == DeviceState::kHostConnected && connected_) {
      pending_set_config = std::move(pending_set_configuration_);
    } else {
      canceled_task_completer = std::move(pending_set_configuration_->completer);
    }
    pending_set_configuration_.reset();
  }

  if (on_complete) {
    on_complete();
  }

  if (canceled_task_completer) {
    canceled_task_completer(TeardownCancelStatus());
  }

  if (pending_set_config.has_value()) {
    fdf::info("Executing deferred SetConfiguration({}) after disconnect teardown.",
              pending_set_config->configuration);
    SetConfiguration(pending_set_config->configuration, std::move(pending_set_config->completer));
  }
}

// This is called by management components to define the initial configuration of the
// USB peripheral device.
void UsbPeripheral::SetConfiguration(SetConfigurationRequestView request,
                                     SetConfigurationCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);

  if (IsStoppingOrClearing()) {
    fdf::error("Cannot set configuration while peripheral is stopping (state={})", state_);
    completer.ReplyError(ZX_ERR_BAD_STATE);
    return;
  }
  if (state_ != DeviceState::kNoConfiguration) {
    fdf::error("Cannot set configuration while functions are bound (state={})", state_);
    completer.ReplyError(ZX_ERR_ALREADY_BOUND);
    return;
  }

  if (request->config_descriptors.empty()) {
    fdf::error("Cannot set configuration with no configurations");
    completer.ReplyError(ZX_ERR_INVALID_ARGS);
    return;
  }
  for (const auto& func_descs : request->config_descriptors) {
    if (func_descs.empty()) {
      fdf::error("Cannot set configuration with no functions");
      completer.ReplyError(ZX_ERR_INVALID_ARGS);
      return;
    }
  }

  zx_status_t status = SetDeviceDescriptor(request->device_desc);
  if (status != ZX_OK) {
    fdf::error("Failed to set device descriptor: {}", status);
    completer.ReplyError(status);
    return;
  }

  uint8_t index = 0;
  for (auto& func_descs : request->config_descriptors) {
    auto& descriptor = configurations_.emplace_back(index);
    for (auto func_desc : func_descs) {
      auto result = AddFunction(descriptor, func_desc);
      if (result.is_error()) {
        fdf::error("Failed to add function: {}", result);
      }
    }
    index++;
  }

  SetState(DeviceState::kWaitForFunctionBind);
  AddFunctionDevices([this, completer = completer.ToAsync()](zx_status_t status) mutable {
    if (status != ZX_OK) {
      completer.ReplyError(status);
      return;
    }

    completer.ReplySuccess();

    // This can trigger a synchronous fidl call to the listener (which can be the same client who
    // invoked SetConfiguration). So we do this after the reply.
    CheckAndStartController([](zx_status_t start_status) {
      if (start_status != ZX_OK) {
        fdf::error("CheckAndStartController failed: {}", zx_status_get_string(start_status));
      }
    });
  });
}

zx_status_t UsbPeripheral::SetDeviceDescriptor(DeviceDescriptor desc) {
  TRACE_DURATION("usb-peripheral", __func__);

  if (desc.b_num_configurations == 0) {
    fdf::error("bNumConfigurations must be non-zero");
    return ZX_ERR_INVALID_ARGS;
  } else {
    device_desc_.b_length = sizeof(usb_device_descriptor_info_t);
    device_desc_.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
    device_desc_.bcd_usb = desc.bcd_usb;
    device_desc_.b_device_class = desc.b_device_class;
    device_desc_.b_device_sub_class = desc.b_device_sub_class;
    device_desc_.b_device_protocol = desc.b_device_protocol;
    device_desc_.b_max_packet_size0 = desc.b_max_packet_size0;
    device_desc_.id_vendor = desc.id_vendor;
    device_desc_.id_product = desc.id_product;
    device_desc_.bcd_device = desc.bcd_device;

    // Release the previous device strings, which are kept across ClearFunctions().
    for (StringDescriptor& str : strings_) {
      if (str.allocated && !str.function_index.has_value()) {
        str = {};
      }
    }
    while (!strings_.empty() && !strings_.back().allocated) {
      strings_.pop_back();
    }
    zx_status_t status = AllocStringDesc(
        std::nullopt, std::string(desc.manufacturer.data(), desc.manufacturer.size()),
        &device_desc_.i_manufacturer);
    if (status != ZX_OK) {
      return status;
    }
    status = AllocStringDesc(std::nullopt, std::string(desc.product.data(), desc.product.size()),
                             &device_desc_.i_product);
    if (status != ZX_OK) {
      return status;
    }
    status = AllocStringDesc(std::nullopt, std::string(desc.serial.data(), desc.serial.size()),
                             &device_desc_.i_serial_number);
    if (status != ZX_OK) {
      return status;
    }
    device_desc_.b_num_configurations = desc.b_num_configurations;
    return ZX_OK;
  }
}

void UsbPeripheral::ClearFunctions(ClearFunctionsCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);

  fdf::debug("{}", __func__);
  auto on_complete = [completer = completer.ToAsync()]() mutable { completer.Reply(); };
  ClearFunctions(std::move(on_complete));
}

void UsbPeripheral::GetConfiguration(GetConfigurationCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);

  // While no configuration is active (for example after ClearFunctions()), this reports the kept
  // device identity with PID 0, no product string and an empty configuration list.
  fidl::Arena arena;

  fperipheral::wire::DeviceDescriptor dev_desc{
      .bcd_usb = device_desc_.bcd_usb,
      .b_device_class = device_desc_.b_device_class,
      .b_device_sub_class = device_desc_.b_device_sub_class,
      .b_device_protocol = device_desc_.b_device_protocol,
      .b_max_packet_size0 = device_desc_.b_max_packet_size0,
      .id_vendor = device_desc_.id_vendor,
      .id_product = device_desc_.id_product,
      .bcd_device = device_desc_.bcd_device,
      .manufacturer = fidl::StringView(arena, ""),
      .product = fidl::StringView(arena, ""),
      .serial = fidl::StringView(arena, ""),
      .b_num_configurations = device_desc_.b_num_configurations,
  };

  if (device_desc_.i_manufacturer != 0 && device_desc_.i_manufacturer <= strings_.size() &&
      strings_[device_desc_.i_manufacturer - 1].allocated) {
    dev_desc.manufacturer = fidl::StringView(arena, strings_[device_desc_.i_manufacturer - 1].text);
  }
  if (device_desc_.i_product != 0 && device_desc_.i_product <= strings_.size() &&
      strings_[device_desc_.i_product - 1].allocated) {
    dev_desc.product = fidl::StringView(arena, strings_[device_desc_.i_product - 1].text);
  }
  if (device_desc_.i_serial_number != 0 && device_desc_.i_serial_number <= strings_.size() &&
      strings_[device_desc_.i_serial_number - 1].allocated) {
    dev_desc.serial = fidl::StringView(arena, strings_[device_desc_.i_serial_number - 1].text);
  }

  fidl::VectorView<fidl::VectorView<fperipheral::wire::FunctionDescriptor>> configs(
      arena, configurations_.size());

  size_t config_idx = 0;
  for (const auto& config : configurations_) {
    fidl::VectorView<fperipheral::wire::FunctionDescriptor> funcs(arena, config.functions.size());
    size_t func_idx = 0;
    for (size_t function_index : config.functions) {
      if (function_index < functions_.size() && functions_[function_index] != nullptr) {
        const auto& desc = functions_[function_index]->GetFunctionDescriptor();
        funcs[func_idx].interface_class = desc.interface_class;
        funcs[func_idx].interface_subclass = desc.interface_subclass;
        funcs[func_idx].interface_protocol = desc.interface_protocol;
        func_idx++;
      }
    }
    funcs.set_size(func_idx);
    configs[config_idx++] = funcs;
  }
  configs.set_size(config_idx);

  completer.ReplySuccess(dev_desc, configs);
}

void UsbPeripheral::SetStateChangeListener(SetStateChangeListenerRequestView request,
                                           SetStateChangeListenerCompleter::Sync& completer) {
  TRACE_DURATION("usb-peripheral", __func__);
  listener_ =
      fidl::WireSharedClient<fperipheral::Events>(std::move(request->listener), dispatcher());
}

void UsbPeripheral::handle_unknown_method(fidl::UnknownMethodMetadata<fperipheral::Device> metadata,
                                          fidl::UnknownMethodCompleter::Sync& completer) {
  fdf::error("UsbPeripheral: unknown method ordinal={}", metadata.method_ordinal);
}

void UsbPeripheral::Stop(fdf::StopCompleter completer) {
  TRACE_DURATION("usb-peripheral", __func__);

  fdf::info("UsbPeripheral::Stop: started");

  stop_completer_.emplace(std::move(completer));
  fit::callback<void()> on_complete = [this]() {
    intf_srv_.Stop();
    fdf::info("UsbPeripheral::Stop: Functions cleared, replying to completer");
    CompleteStop(zx::ok());
  };
  ClearFunctions(std::move(on_complete), /*stopping_driver=*/true);
}

void UsbPeripheral::SetDefaultConfig(const std::vector<FunctionDescriptor>& functions,
                                     fit::callback<void(zx_status_t)> on_complete) {
  TRACE_DURATION("usb-peripheral", __func__);

  if (IsStoppingOrClearing()) {
    on_complete(ZX_ERR_BAD_STATE);
    return;
  }
  if (state_ != DeviceState::kNoConfiguration) {
    on_complete(ZX_ERR_ALREADY_BOUND);
    return;
  }

  auto& descriptor = configurations_.emplace_back(static_cast<uint8_t>(0));
  device_desc_.b_length = sizeof(usb_device_descriptor_info_t);
  device_desc_.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice);
  device_desc_.b_num_configurations = 1;

  for (const auto& function : functions) {
    auto result = AddFunction(descriptor, function);
    if (result.is_error()) {
      fdf::error("Failed to add function: ({}:{}:{}) status: {}", function.interface_class,
                 function.interface_subclass, function.interface_protocol, result);
      on_complete(result.status_value());
      return;
    }
  }

  SetState(DeviceState::kWaitForFunctionBind);
  AddFunctionDevices([this, on_complete = std::move(on_complete)](zx_status_t status) mutable {
    if (status != ZX_OK) {
      on_complete(status);
      return;
    }
    if (active_functions_count_ == 0 && state_ == DeviceState::kWaitForFunctionBind) {
      fit::callback<void()> clear_cb = [on_complete = std::move(on_complete)]() mutable {
        on_complete(ZX_OK);
      };
      ClearFunctions(std::move(clear_cb));
      return;
    }
    CheckAndStartController([](zx_status_t start_status) {
      if (start_status != ZX_OK) {
        fdf::error("CheckAndStartController failed: {}", zx_status_get_string(start_status));
      }
    });
    on_complete(ZX_OK);
  });
}

UsbFunction& UsbPeripheral::GetFunction(size_t index) {
  TRACE_DURATION("usb-peripheral", __func__, "index", index);

  ZX_ASSERT_MSG(index < functions_.size(), "Function %lu does not exist (functions_.size() = %lu)",
                index, functions_.size());
  auto& function = functions_[index];
  ZX_ASSERT(function != nullptr);
  return *function;
}

const UsbFunction& UsbPeripheral::GetFunction(size_t index) const {
  TRACE_DURATION("usb-peripheral", __func__);

  ZX_ASSERT_MSG(index < functions_.size(), "Function %lu does not exist", index);
  const auto& function = functions_[index];
  ZX_ASSERT(function != nullptr);
  return *function;
}

void UsbPeripheral::ReleaseResources(size_t function_index) {
  TRACE_DURATION("usb-peripheral", __func__, "function_index", function_index);

  if (function_index >= resource_release_generations_.size()) {
    resource_release_generations_.resize(function_index + 1, 0);
  }
  resource_release_generations_[function_index]++;

  // Clear entries in interface_map for all configurations.
  for (auto& config : configurations_) {
    for (auto& intf : config.interface_map) {
      if (intf == function_index) {
        intf.reset();
      }
    }
  }

  // Clear entries in endpoint_map_.
  std::vector<EndpointTeardownTarget> endpoints_to_teardown;
  for (size_t i = 0; i < std::size(endpoint_map_); i++) {
    if (endpoint_map_[i] == function_index) {
      const uint8_t ep_index = static_cast<uint8_t>(i);
      const uint8_t ep_addr = EpIndexToAddress(ep_index);
      if (i != 0 && i != 16) {
        // Leave `owner_function` unset: the releasing client is gone, so a newly connected
        // `UsbFunction` client must receive ZX_ERR_NOT_FOUND for addresses it did not allocate.
        endpoints_to_teardown.push_back({
            .ep_index = ep_index,
            .ep_address = ep_addr,
            .owner_function = std::nullopt,
            .disconnect = true,
            .cancel_on_not_supported = false,
        });
      }
      endpoint_map_[i].reset();
      ClearStalledEp(ep_addr);
      ClearEnabledEp(ep_addr);
    }
  }

  // Clear entries in strings_.
  for (auto& str : strings_) {
    if (str.function_index == function_index) {
      str.text.clear();
      str.function_index.reset();
      str.allocated = false;
    }
  }

  // If there are trailing empty strings, we can truncate the vector.
  while (!strings_.empty() && !strings_.back().allocated) {
    strings_.pop_back();
  }

  TeardownEndpoints(endpoints_to_teardown, "release");
}

UsbPeripheral::ResourceAllocations UsbPeripheral::GetResourceAllocations(size_t function_index) {
  ResourceAllocations allocations;

  for (const auto& config : configurations_) {
    for (size_t i = 0; i < std::size(config.interface_map); i++) {
      if (config.interface_map[i] == function_index) {
        allocations.interface_nums.push_back(static_cast<uint8_t>(i));
      }
    }
  }

  for (size_t i = 0; i < std::size(endpoint_map_); i++) {
    if (endpoint_map_[i] == function_index) {
      allocations.endpoint_addrs.push_back(EpIndexToAddress(static_cast<uint8_t>(i)));
    }
  }

  for (size_t i = 0; i < strings_.size(); i++) {
    if (strings_[i].function_index == function_index) {
      allocations.string_indices.push_back(static_cast<uint8_t>(i + 1));
    }
  }

  return allocations;
}

}  // namespace usb_peripheral
FUCHSIA_DRIVER_EXPORT2(usb_peripheral::UsbPeripheral);
