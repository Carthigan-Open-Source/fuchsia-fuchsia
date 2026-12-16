// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb-midi-source.h"

#include <lib/driver/logging/cpp/logger.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fit/defer.h>
#include <zircon/assert.h>
#include <zircon/status.h>

#include <algorithm>
#include <cstring>
#include <string>
#include <utility>

#include "midi.h"

namespace audio {
namespace usb {

size_t UsbMidiSource::InFlightUsbCount() {
  const size_t out_of_pool = ep_.GetInFlightCount();
  ZX_DEBUG_ASSERT(out_of_pool >= completed_reads_.size());
  return out_of_pool >= completed_reads_.size() ? out_of_pool - completed_reads_.size() : 0;
}

zx_status_t UsbMidiSource::ValidateReadTransfer(const ::usb::FidlRequest& req,
                                                size_t transfer_size) const {
  if (!req->data().has_value() || req->data()->size() != 1) {
    return ZX_ERR_IO_INVALID;
  }
  if (transfer_size > max_packet_size_ || transfer_size > req.length()) {
    return ZX_ERR_IO_OVERRUN;
  }
  return ZX_OK;
}

zx::result<UsbMidiSource::DecodedMidiEvent> UsbMidiSource::DecodeMidiPacket(::usb::FidlRequest& req,
                                                                            size_t offset,
                                                                            size_t transfer_size) {
  ZX_DEBUG_ASSERT(ValidateReadTransfer(req, transfer_size) == ZX_OK);

  DecodedMidiEvent event{};
  if (offset >= transfer_size) {
    return zx::ok(event);
  }

  const size_t packet_bytes = std::min<size_t>(kUsbMidiEventPacketSize, transfer_size - offset);
  // USB-MIDI event packets begin with a 1-byte cable/CIN header followed by up to 3 MIDI bytes.
  if (packet_bytes <= 1) {
    return zx::ok(event);
  }

  std::array<uint8_t, kUsbMidiEventPacketSize> packet{};
  std::vector<size_t> copied = req.CopyFrom(offset, packet.data(), packet_bytes, ep_.GetMapped());
  if (copied.size() != 1 || copied[0] != packet_bytes) {
    return zx::error(ZX_ERR_IO_INVALID);
  }

  const size_t available = packet_bytes - 1;
  const uint8_t cin = packet[0] & 0x0F;
  size_t midi_len = 0;
  // USB-MIDI 1.0 Table 4-1: SysEx continuation/end packets carry data bytes (< 0x80) at byte 1.
  switch (cin) {
    case 0x4:  // SysEx starts or continues (3 bytes).
    case 0x7:  // SysEx ends with 3 bytes.
      midi_len = 3;
      break;
    case 0x5:  // Single-byte System Common or SysEx ends with 1 byte.
      midi_len = 1;
      break;
    case 0x6:  // SysEx ends with 2 bytes.
      midi_len = 2;
      break;
    default: {
      const int len = get_midi_message_length(packet[1]);
      midi_len = len > 0 ? static_cast<size_t>(len) : 0;
      break;
    }
  }

  event.length = std::min(available, midi_len);
  std::memcpy(event.data.data(), packet.data() + 1, event.length);
  return zx::ok(event);
}

template <typename Completer>
void UsbMidiSource::ReplyDecodedRead(const zx::result<DecodedMidiEvent>& decoded,
                                     size_t transfer_size, Completer& completer) {
  if (decoded.is_ok()) {
    // FromExternal takes a non-const pointer even though FIDL wire encoding only reads the view.
    completer.ReplySuccess(fidl::VectorView<uint8_t>::FromExternal(
        const_cast<uint8_t*>(decoded->data.data()), decoded->length));
  } else {
    fdf::warn("UsbMidiSource failed to decode MIDI packet (transfer_size={}): {}", transfer_size,
              decoded.status_string());
    completer.ReplyError(decoded.status_value());
  }
}

zx_status_t UsbMidiSource::QueueFreeReads() {
  if (!lifecycle_.is_active() || !binding_.has_value()) {
    return ZX_OK;
  }

  std::vector<::usb::FidlRequest> batch;
  std::vector<::usb::FidlRequest> rejected;
  while (std::optional<::usb::FidlRequest> req = ep_.GetRequest()) {
    req->reset_buffers(ep_.GetMapped());
    if (req->length() != max_packet_size_) {
      fdf::warn("UsbMidiSource IN request reset to length {} (expected {})", req->length(),
                max_packet_size_);
      rejected.push_back(std::move(*req));
      continue;
    }
    batch.push_back(std::move(*req));
  }

  for (auto& req : rejected) {
    ep_.PutRequest(std::move(req));
  }

  if (batch.empty()) {
    return rejected.empty() ? ZX_OK : ZX_ERR_IO_INVALID;
  }

  fidl::OneWayStatus status = ep_.QueueRequests(std::move(batch));
  if (!status.ok()) {
    fdf::warn("UsbMidiSource QueueRequests failed: {}", status.FormatDescription());
    return status.status();
  }
  return ZX_OK;
}

void UsbMidiSource::ReturnCompletedReads() {
  while (!completed_reads_.empty()) {
    ep_.PutRequest(std::move(completed_reads_.front().request));
    completed_reads_.pop_front();
  }
}

void UsbMidiSource::FailPendingReads(zx_status_t status) {
  std::deque<ReadCompleter::Async> reads = std::move(pending_reads_);
  pending_reads_.clear();
  for (auto& completer : reads) {
    completer.ReplyError(status);
  }
}

void UsbMidiSource::ReadComplete(
    std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
  bool should_requeue = false;

  for (auto& completion : completions) {
    if (!completion.request().has_value()) {
      fdf::error("UsbMidiSource completion missing request");
      continue;
    }
    ::usb::FidlRequest req(std::move(*completion.request()));
    const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
    const size_t transfer_size = completion.transfer_size().value_or(0);

    if (lifecycle_.is_stopping()) {
      ep_.PutRequest(std::move(req));
      continue;
    }

    if (status == ZX_ERR_IO_NOT_PRESENT) {
      const bool first_disconnect = lifecycle_.MarkDisconnected();
      if (first_disconnect && binding_.has_value()) {
        fdf::warn("UsbMidiSource read completed with ZX_ERR_IO_NOT_PRESENT");
      } else {
        fdf::debug("UsbMidiSource read completed with ZX_ERR_IO_NOT_PRESENT");
      }
      if (stale_halted_in_flight_ > 0) {
        --stale_halted_in_flight_;
        if (stale_halted_in_flight_ == 0) {
          stale_halted_status_.reset();
        }
      }
      ep_.PutRequest(std::move(req));
      continue;
    }

    if (stale_halted_in_flight_ > 0) {
      const std::optional<zx_status_t> stale_status = stale_halted_status_;
      --stale_halted_in_flight_;
      if (stale_halted_in_flight_ == 0) {
        stale_halted_status_.reset();
      }
      const bool is_stale_error = stale_status.has_value() &&
                                  (status == *stale_status || (*stale_status == ZX_ERR_IO_REFUSED &&
                                                               status == ZX_ERR_CANCELED));
      if (is_stale_error) {
        fdf::debug("UsbMidiSource ignoring pre-reset read completion ({})",
                   zx_status_get_string(status));
        ep_.PutRequest(std::move(req));
        if (binding_.has_value()) {
          should_requeue = true;
        }
        continue;
      }
    }

    if (IsHaltedTransferError(status)) {
      const bool first_halt = lifecycle_.MarkHalted(status);
      if (first_halt && binding_.has_value()) {
        fdf::warn("UsbMidiSource read completed with {}, parking request",
                  zx_status_get_string(status));
      } else {
        fdf::debug("UsbMidiSource read completed with {}, parking request",
                   zx_status_get_string(status));
      }
      ep_.PutRequest(std::move(req));
      continue;
    }

    if (!binding_.has_value()) {
      ep_.PutRequest(std::move(req));
      continue;
    }

    if (status != ZX_OK || transfer_size == 0) {
      if (status != ZX_OK) {
        fdf::warn("UsbMidiSource transient read error: {}", zx_status_get_string(status));
      }
      ep_.PutRequest(std::move(req));
      should_requeue = true;
      continue;
    }

    if (zx_status_t valid = ValidateReadTransfer(req, transfer_size); valid != ZX_OK) {
      fdf::warn("UsbMidiSource rejecting invalid completion (transfer_size={}): {}", transfer_size,
                zx_status_get_string(valid));
      ep_.PutRequest(std::move(req));
      if (!pending_reads_.empty()) {
        ReadCompleter::Async completer = std::move(pending_reads_.front());
        pending_reads_.pop_front();
        completer.ReplyError(valid);
      }
      should_requeue = true;
      continue;
    }

    if (zx_status_t cache_status = req.CacheFlushInvalidate(ep_.GetMapped(), 0, transfer_size);
        cache_status != ZX_OK) {
      fdf::warn("UsbMidiSource cache invalidate failed (transfer_size={}): {}", transfer_size,
                zx_status_get_string(cache_status));
      ep_.PutRequest(std::move(req));
      if (!pending_reads_.empty()) {
        ReadCompleter::Async completer = std::move(pending_reads_.front());
        pending_reads_.pop_front();
        completer.ReplyError(cache_status);
      }
      should_requeue = true;
      continue;
    }

    size_t offset = 0;
    bool decode_failed = false;
    while (offset < transfer_size && !pending_reads_.empty()) {
      zx::result<DecodedMidiEvent> decoded = DecodeMidiPacket(req, offset, transfer_size);
      offset += kUsbMidiEventPacketSize;
      ReadCompleter::Async completer = std::move(pending_reads_.front());
      pending_reads_.pop_front();
      ReplyDecodedRead(decoded, transfer_size, completer);
      if (decoded.is_error()) {
        decode_failed = true;
        break;
      }
    }

    if (decode_failed || offset >= transfer_size) {
      ep_.PutRequest(std::move(req));
      should_requeue = true;
    } else {
      completed_reads_.push_back(CompletedRead{
          .request = std::move(req),
          .transfer_size = transfer_size,
          .offset = offset,
      });
    }
  }

  if (lifecycle_.is_stopping()) {
    FailPendingReads(ZX_ERR_CANCELED);
  } else if (lifecycle_.is_disconnected()) {
    FailPendingReads(ZX_ERR_IO_NOT_PRESENT);
  } else if (std::optional<zx_status_t> halted = lifecycle_.halted_status();
             halted.has_value() && completed_reads_.empty()) {
    FailPendingReads(*halted);
  } else if (should_requeue && lifecycle_.is_active()) {
    const zx_status_t status = QueueFreeReads();
    if (completed_reads_.empty() && InFlightUsbCount() == 0) {
      FailPendingReads(status != ZX_OK ? status : ZX_ERR_IO);
    }
  }
}

void UsbMidiSource::OnEndpointUnbind(fidl::UnbindInfo info) {
  const bool was_stopping = lifecycle_.is_stopping();
  lifecycle_.MarkDisconnected();
  if (was_stopping || info.is_user_initiated() ||
      (!binding_.has_value() && info.is_peer_closed())) {
    fdf::debug("UsbMidiSource endpoint unbound: {}", info.FormatDescription());
  } else {
    fdf::warn("UsbMidiSource endpoint unbound: {}", info.FormatDescription());
  }
  FailPendingReads(was_stopping ? ZX_ERR_CANCELED : ZX_ERR_IO_NOT_PRESENT);
}

void UsbMidiSource::Stop(fit::callback<void()> completer) {
  lifecycle_.MarkStopping();

  // Unregister devfs node and prevent new connections.
  child_.reset();
  controller_bindings_.CloseAll(ZX_ERR_PEER_CLOSED);
  FailPendingReads(ZX_ERR_CANCELED);
  ReturnCompletedReads();

  CancelEndpointForStop(ep_, "UsbMidiSource");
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

void UsbMidiSource::Serve(fidl::ServerEnd<fuchsia_hardware_midi::Controller> server) {
  controller_bindings_.AddBinding(dispatcher_, std::move(server), this,
                                  fidl::kIgnoreBindingClosure);
}

void UsbMidiSource::OpenSession(OpenSessionRequestView request,
                                OpenSessionCompleter::Sync& completer) {
  if (lifecycle_.is_stopping()) {
    request->session.Close(ZX_ERR_CANCELED);
    return;
  }
  if (binding_.has_value()) {
    request->session.Close(ZX_ERR_ALREADY_BOUND);
    return;
  }

  ZX_DEBUG_ASSERT(completed_reads_.empty());
  if (const std::optional<zx_status_t> cleared =
          ResetEndpointOnSessionOpen(usb_client_, ep_addr_, lifecycle_, "UsbMidiSource")) {
    // Ignore matching error completions from requests queued before session recovery while
    // preserving valid ZX_OK MIDI packets and distinct new errors on active requests.
    stale_halted_in_flight_ = ep_.GetInFlightCount();
    stale_halted_status_ = stale_halted_in_flight_ > 0 ? cleared : std::nullopt;
  }
  binding_ = Binding{
      .binding = fidl::BindServer(dispatcher_, std::move(request->session), this,
                                  [](UsbMidiSource* self, fidl::UnbindInfo,
                                     fidl::ServerEnd<fuchsia_hardware_midi::Device>) {
                                    std::optional opt = std::exchange(self->binding_, {});
                                    ZX_ASSERT(opt.has_value());
                                    self->FailPendingReads(ZX_ERR_CANCELED);
                                    self->ReturnCompletedReads();
                                    Binding& binding = opt.value();
                                    if (binding.stop_completer.has_value()) {
                                      binding.stop_completer.value()();
                                    }
                                  }),
  };

  QueueFreeReads();
}

void UsbMidiSource::GetInfo(GetInfoCompleter::Sync& completer) {
  fuchsia_hardware_midi::wire::Info info = {
      .is_sink = false,
      .is_source = true,
  };
  completer.Reply(info);
}

void UsbMidiSource::Read(ReadCompleter::Sync& completer) {
  if (lifecycle_.is_stopping()) {
    completer.ReplyError(ZX_ERR_CANCELED);
    return;
  }

  if (!completed_reads_.empty()) {
    CompletedRead& front = completed_reads_.front();
    const size_t transfer_size = front.transfer_size;
    zx::result<DecodedMidiEvent> decoded =
        DecodeMidiPacket(front.request, front.offset, transfer_size);
    front.offset += kUsbMidiEventPacketSize;
    if (decoded.is_error() || front.offset >= transfer_size) {
      ::usb::FidlRequest req = std::move(front.request);
      completed_reads_.pop_front();
      ep_.PutRequest(std::move(req));
      QueueFreeReads();
    }
    ReplyDecodedRead(decoded, transfer_size, completer);
    return;
  }

  if (lifecycle_.is_disconnected()) {
    completer.ReplyError(ZX_ERR_IO_NOT_PRESENT);
    return;
  }

  if (std::optional<zx_status_t> halted = lifecycle_.halted_status()) {
    completer.ReplyError(*halted);
    return;
  }

  if (pending_reads_.size() >= kMaxPendingReads) {
    completer.ReplyError(ZX_ERR_SHOULD_WAIT);
    return;
  }

  if (InFlightUsbCount() == 0) {
    zx_status_t status = QueueFreeReads();
    if (status != ZX_OK) {
      completer.ReplyError(status);
      return;
    }
    if (InFlightUsbCount() == 0) {
      completer.ReplyError(ZX_ERR_IO);
      return;
    }
  }

  pending_reads_.push_back(completer.ToAsync());
}

void UsbMidiSource::Write(WriteRequestView request, WriteCompleter::Sync& completer) {
  completer.ReplyError(ZX_ERR_NOT_SUPPORTED);
}

zx::result<std::unique_ptr<UsbMidiSource>> UsbMidiSource::Create(
    fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
    fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_client, int index, uint8_t ep_addr,
    size_t max_packet_size) {
  auto dev = std::make_unique<UsbMidiSource>();
  zx_status_t status = dev->Init(parent, usb_client, index, ep_addr, max_packet_size);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(std::move(dev));
}

zx_status_t UsbMidiSource::Init(fidl::UnownedClientEnd<fuchsia_driver_framework::Node> parent,
                                fidl::ClientEnd<fuchsia_hardware_usb::Usb>& usb_client, int index,
                                uint8_t ep_addr, size_t max_packet_size) {
  if (max_packet_size == 0) {
    fdf::error("UsbMidiSource endpoint 0x{:02x} has zero max packet size", ep_addr);
    return ZX_ERR_INVALID_ARGS;
  }

  max_packet_size_ = max_packet_size;
  dispatcher_ = fdf::Dispatcher::GetCurrent()->async_dispatcher();
  usb_client_ = usb_client.borrow();
  ep_addr_ = ep_addr;

  auto close_ep_on_error = fit::defer([this] { ep_.Close(); });
  ep_.SetOnUnbind([this](fidl::UnbindInfo info) { OnEndpointUnbind(info); });

  zx_status_t status = ep_.Init(ep_addr, usb_client, dispatcher_);
  if (status != ZX_OK) {
    fdf::error("UsbMidiSource failed to init endpoint 0x{:02x}: {}", ep_addr,
               zx_status_get_string(status));
    return status;
  }

  if (ep_.AddRequests(kReadReqCount, max_packet_size_) != kReadReqCount) {
    fdf::error("UsbMidiSource failed to register {} requests on endpoint 0x{:02x}", kReadReqCount,
               ep_addr);
    return ZX_ERR_NO_MEMORY;
  }

  // Clean and invalidate newly allocated IN buffers once before their first DMA write.
  std::vector<::usb::FidlRequest> reqs;
  reqs.reserve(kReadReqCount);
  auto return_reqs = fit::defer([this, &reqs] {
    for (auto& r : reqs) {
      ep_.PutRequest(std::move(r));
    }
  });
  while (std::optional<::usb::FidlRequest> req = ep_.GetRequest()) {
    status = req->CacheFlushInvalidate(ep_.GetMapped());
    reqs.push_back(std::move(*req));
    if (status != ZX_OK) {
      return status;
    }
  }
  return_reqs.call();

  std::string name = "usb-midi-source-" + std::to_string(index);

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
