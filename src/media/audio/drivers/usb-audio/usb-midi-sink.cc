// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb-midi-sink.h"

#include <lib/driver/logging/cpp/logger.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fit/defer.h>
#include <zircon/assert.h>
#include <zircon/status.h>

#include <array>
#include <string>
#include <utility>

#include "midi.h"

namespace audio {
namespace usb {

namespace {

bool ValidateMidiData(std::span<const uint8_t> data) {
  size_t offset = 0;
  while (offset < data.size()) {
    const int message_length = get_midi_message_length(data[offset]);
    if (message_length < 1 || static_cast<size_t>(message_length) > data.size() - offset) {
      return false;
    }
    offset += static_cast<size_t>(message_length);
  }
  return true;
}

// USB-MIDI 1.0 Table 4-1 Code Index Number for a validated MIDI status byte.
uint8_t GetCodeIndexNumber(uint8_t status_byte) {
  if (status_byte < 0xF0) {
    return static_cast<uint8_t>((status_byte & 0xF0) >> 4);
  }
  switch (status_byte) {
    case 0xF1:
    case 0xF3:
      return 0x2;  // Two-byte System Common message.
    case 0xF2:
      return 0x3;  // Three-byte System Common message.
    case 0xF6:
      return 0x5;  // Single-byte System Common message.
    default:
      return 0xF;  // Single byte (System Real-Time or raw byte).
  }
}

}  // namespace

void UsbMidiSink::WriteComplete(
    std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
  for (auto& completion : completions) {
    if (!completion.request().has_value()) {
      fdf::error("UsbMidiSink completion missing request");
      continue;
    }
    ::usb::FidlRequest req(std::move(*completion.request()));
    const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
    ep_.PutRequest(std::move(req));

    if (lifecycle_.is_stopping()) {
      continue;
    }

    if (status == ZX_ERR_IO_NOT_PRESENT) {
      const bool first_disconnect = lifecycle_.MarkDisconnected();
      if (first_disconnect && binding_.has_value()) {
        fdf::warn("UsbMidiSink write completed with ZX_ERR_IO_NOT_PRESENT");
      } else {
        fdf::debug("UsbMidiSink write completed with ZX_ERR_IO_NOT_PRESENT");
      }
      if (stale_in_flight_ > 0) {
        --stale_in_flight_;
      }
      if (stale_stall_reset_count_ > 0) {
        --stale_stall_reset_count_;
      }
      continue;
    }

    if (stale_in_flight_ > 0) {
      const bool was_stall_reset = stale_stall_reset_count_ > 0;
      if (stale_stall_reset_count_ > 0) {
        --stale_stall_reset_count_;
      }
      --stale_in_flight_;
      if (status != ZX_ERR_IO_REFUSED || was_stall_reset) {
        if (status != ZX_OK) {
          fdf::debug("UsbMidiSink prior-session write completed with {}",
                     zx_status_get_string(status));
        }
        continue;
      }
    }

    if (IsHaltedTransferError(status)) {
      const bool first_halt = lifecycle_.MarkHalted(status);
      if (first_halt && binding_.has_value()) {
        fdf::warn("UsbMidiSink write completed with {}", zx_status_get_string(status));
      } else {
        fdf::debug("UsbMidiSink write completed with {}", zx_status_get_string(status));
      }
      continue;
    }

    if (!binding_.has_value()) {
      if (status != ZX_OK) {
        fdf::debug("UsbMidiSink closed-session write completed with {}",
                   zx_status_get_string(status));
      }
      continue;
    }

    if (status != ZX_OK) {
      fdf::warn("UsbMidiSink write completed with error: {}", zx_status_get_string(status));
    }
  }

  if (std::optional<zx_status_t> error = lifecycle_.inactive_error()) {
    FailPendingWrites(*error);
  } else {
    DrainPendingWrites();
  }
}

void UsbMidiSink::OnEndpointUnbind(fidl::UnbindInfo info) {
  const bool was_stopping = lifecycle_.is_stopping();
  lifecycle_.MarkDisconnected();
  if (was_stopping || info.is_user_initiated() ||
      (!binding_.has_value() && info.is_peer_closed())) {
    fdf::debug("UsbMidiSink endpoint unbound: {}", info.FormatDescription());
  } else {
    fdf::warn("UsbMidiSink endpoint unbound: {}", info.FormatDescription());
  }
  FailPendingWrites(was_stopping ? ZX_ERR_CANCELED : ZX_ERR_IO_NOT_PRESENT);
}

void UsbMidiSink::Stop(fit::callback<void()> completer) {
  lifecycle_.MarkStopping();

  // Unregister devfs node and prevent new connections.
  child_.reset();
  controller_bindings_.CloseAll(ZX_ERR_PEER_CLOSED);
  FailPendingWrites(ZX_ERR_CANCELED);

  CancelEndpointForStop(ep_, "UsbMidiSink");
  ep_.Close();

  if (binding_.has_value()) {
    Binding& binding = binding_.value();
    ZX_ASSERT(!binding.stop_completer.has_value());
    binding.stop_completer.emplace(std::move(completer));
    binding.binding.Unbind();
  } else {
    completer();
  }
}

void UsbMidiSink::Serve(fidl::ServerEnd<fuchsia_hardware_midi::Controller> server) {
  controller_bindings_.AddBinding(dispatcher_, std::move(server), this,
                                  fidl::kIgnoreBindingClosure);
}

void UsbMidiSink::OpenSession(OpenSessionRequestView request,
                              OpenSessionCompleter::Sync& completer) {
  if (lifecycle_.is_stopping()) {
    request->session.Close(ZX_ERR_CANCELED);
    return;
  }
  if (binding_.has_value()) {
    request->session.Close(ZX_ERR_ALREADY_BOUND);
    return;
  }
  const std::optional<zx_status_t> cleared =
      ResetEndpointOnSessionOpen(usb_client_, ep_addr_, lifecycle_, "UsbMidiSink");
  // Track prior-session bulk OUT requests still in flight so non-stall errors (and pre-reset
  // STALL completions cleared by ResetEndpointOnSessionOpen) do not fail the new session, while
  // unreset hardware STALLs still mark the endpoint halted.
  stale_in_flight_ = ep_.GetInFlightCount();
  if (cleared == ZX_ERR_IO_REFUSED) {
    stale_stall_reset_count_ = stale_in_flight_;
  }
  binding_ = Binding{
      .binding = fidl::BindServer(
          dispatcher_, std::move(request->session), this,
          [](UsbMidiSink* self, fidl::UnbindInfo, fidl::ServerEnd<fuchsia_hardware_midi::Device>) {
            std::optional opt = std::exchange(self->binding_, {});
            ZX_ASSERT(opt.has_value());
            self->FailPendingWrites(ZX_ERR_CANCELED);
            Binding& binding = opt.value();
            if (binding.stop_completer.has_value()) {
              binding.stop_completer.value()();
            }
          }),
  };
}

zx::result<> UsbMidiSink::QueueMidiMessages(std::span<const uint8_t> data, size_t* offset) {
  std::vector<::usb::FidlRequest> batch;
  while (*offset < data.size()) {
    std::optional<::usb::FidlRequest> req = ep_.GetRequest();
    if (!req.has_value()) {
      break;
    }

    const int message_length_int = get_midi_message_length(data[*offset]);
    ZX_DEBUG_ASSERT(message_length_int >= 1 &&
                    static_cast<size_t>(message_length_int) <= data.size() - *offset);
    const size_t message_length = static_cast<size_t>(message_length_int);

    std::array<uint8_t, kUsbMidiEventPacketSize> buffer = {
        GetCodeIndexNumber(data[*offset]),
        data[*offset],
        message_length > 1 ? data[*offset + 1] : static_cast<uint8_t>(0),
        message_length > 2 ? data[*offset + 2] : static_cast<uint8_t>(0),
    };

    req->clear_buffers();
    zx::result<std::vector<size_t>> copied =
        req->CachedCopyTo(0, buffer.data(), buffer.size(), ep_.GetMapped());
    if (copied.is_error() || copied->size() != 1 || (*copied)[0] != buffer.size()) {
      ep_.PutRequest(std::move(*req));
      for (auto& queued : batch) {
        ep_.PutRequest(std::move(queued));
      }
      return zx::error(copied.is_error() ? copied.status_value() : ZX_ERR_IO);
    }

    batch.push_back(std::move(*req));
    *offset += message_length;
  }

  if (batch.empty()) {
    return zx::ok();
  }

  fidl::OneWayStatus status = ep_.QueueRequests(std::move(batch));
  if (!status.ok()) {
    fdf::warn("UsbMidiSink QueueRequests failed: {}", status.FormatDescription());
    return zx::error(status.status());
  }
  return zx::ok();
}

void UsbMidiSink::DrainPendingWrites() {
  while (!pending_writes_.empty() && lifecycle_.is_active()) {
    PendingWrite& front = pending_writes_.front();
    if (front.offset < front.data.size()) {
      zx::result<> status = QueueMidiMessages(front.data, &front.offset);
      if (status.is_error()) {
        FailPendingWrites(status.status_value());
        return;
      }
      if (front.offset < front.data.size()) {
        break;
      }
    }
    WriteCompleter::Async completer = std::move(front.completer);
    pending_writes_.pop_front();
    completer.ReplySuccess();
  }
}

void UsbMidiSink::FailPendingWrites(zx_status_t status) {
  std::deque<PendingWrite> writes = std::move(pending_writes_);
  pending_writes_.clear();
  for (auto& pending : writes) {
    pending.completer.ReplyError(status);
  }
}

void UsbMidiSink::GetInfo(GetInfoCompleter::Sync& completer) {
  fuchsia_hardware_midi::wire::Info info = {
      .is_sink = true,
      .is_source = false,
  };
  completer.Reply(info);
}

void UsbMidiSink::Read(ReadCompleter::Sync& completer) {
  completer.ReplyError(ZX_ERR_NOT_SUPPORTED);
}

void UsbMidiSink::Write(WriteRequestView request, WriteCompleter::Sync& completer) {
  if (std::optional<zx_status_t> error = lifecycle_.inactive_error()) {
    completer.ReplyError(*error);
    return;
  }

  std::span<const uint8_t> data(request->data.data(), request->data.size());
  if (!ValidateMidiData(data)) {
    completer.ReplyError(ZX_ERR_INVALID_ARGS);
    return;
  }

  if (!pending_writes_.empty()) {
    if (pending_writes_.size() >= kMaxPendingWrites) {
      completer.ReplyError(ZX_ERR_SHOULD_WAIT);
      return;
    }
    pending_writes_.push_back(PendingWrite{
        .data = std::vector<uint8_t>(data.begin(), data.end()),
        .offset = 0,
        .completer = completer.ToAsync(),
    });
    return;
  }

  size_t offset = 0;
  zx::result<> status = QueueMidiMessages(data, &offset);
  if (status.is_error()) {
    completer.ReplyError(status.status_value());
    return;
  }
  if (offset == data.size()) {
    completer.ReplySuccess();
    return;
  }

  std::span<const uint8_t> remaining = data.subspan(offset);
  pending_writes_.push_back(PendingWrite{
      .data = std::vector<uint8_t>(remaining.begin(), remaining.end()),
      .offset = 0,
      .completer = completer.ToAsync(),
  });
}

zx::result<std::unique_ptr<UsbMidiSink>> UsbMidiSink::Create(
    fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
    fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_client, int index, uint8_t ep_addr,
    size_t max_packet_size) {
  auto dev = std::make_unique<UsbMidiSink>();
  zx_status_t status = dev->Init(parent, usb_client, index, ep_addr, max_packet_size);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(std::move(dev));
}

zx_status_t UsbMidiSink::Init(fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
                              fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_client, int index,
                              uint8_t ep_addr, size_t max_packet_size) {
  if (max_packet_size < kUsbMidiEventPacketSize) {
    fdf::error("UsbMidiSink endpoint 0x{:02x} max packet size {} < {}", ep_addr, max_packet_size,
               kUsbMidiEventPacketSize);
    return ZX_ERR_INVALID_ARGS;
  }

  dispatcher_ = fdf::Dispatcher::GetCurrent()->async_dispatcher();
  usb_client_ = usb_client.borrow();
  ep_addr_ = ep_addr;

  auto close_ep_on_error = fit::defer([this] { ep_.Close(); });
  ep_.SetOnUnbind([this](fidl::UnbindInfo info) { OnEndpointUnbind(info); });

  zx_status_t status = ep_.Init(ep_addr, usb_client, dispatcher_);
  if (status != ZX_OK) {
    fdf::error("UsbMidiSink failed to init endpoint 0x{:02x}: {}", ep_addr,
               zx_status_get_string(status));
    return status;
  }

  if (ep_.AddRequests(kWriteReqCount, max_packet_size) != kWriteReqCount) {
    fdf::error("UsbMidiSink failed to register {} requests on endpoint 0x{:02x}", kWriteReqCount,
               ep_addr);
    return ZX_ERR_NO_MEMORY;
  }

  std::string name = "usb-midi-sink-" + std::to_string(index);

  zx::result connector = devfs_connector_.Bind(dispatcher_);
  if (connector.is_error()) {
    fdf::error("Failed to bind devfs connector: {}", connector);
    return connector.status_value();
  }

  fuchsia_driver_framework::DevfsAddArgs devfs_args{{
      .connector = std::move(connector.value()),
      .class_name{kClassName},
  }};

  zx::result child = fdf::AddOwnedChild(parent, *fdf::Logger::GlobalInstance(), name, devfs_args);
  if (child.is_error()) {
    fdf::error("Failed to add owned child: {}", child);
    return child.status_value();
  }
  child_.emplace(std::move(child.value()));

  close_ep_on_error.cancel();
  return ZX_OK;
}

}  // namespace usb
}  // namespace audio
