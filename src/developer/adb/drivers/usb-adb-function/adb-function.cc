// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "adb-function.h"

#include <lib/driver/compat/cpp/compat.h>
#include <lib/driver/logging/cpp/structured_logger.h>
#include <lib/zx/vmar.h>
#include <zircon/assert.h>
#include <zircon/syscalls.h>

#include <algorithm>
#include <cstdint>
#include <cstring>
#include <optional>
#include <utility>

#include <usb/peripheral.h>

#include "zircon/status.h"

namespace usb_adb_function {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace ffunction = fuchsia_hardware_usb_function;

namespace {

constexpr bool IsTeardownStatus(zx_status_t status) {
  return status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_CANCELED || status == ZX_ERR_BAD_STATE;
}

// CompleterType follows fidl::internal::WireCompleter<RequestType>::Async
template <typename CompleterType>
void CompleteTxn(CompleterType& completer, zx_status_t status) {
  if (status == ZX_OK) {
    completer.Reply(fit::ok());
  } else {
    completer.Reply(fit::error(status));
  }
}

bool IsHandshakeResponseCommand(uint32_t command) {
  return command == kAdbCommandConnect || command == kAdbCommandAuth || command == kAdbCommandStls;
}

// Checks an adb packet header the way adb itself does.
template <typename HeaderType>
bool IsValidAdbHeader(const HeaderType& header) {
  return header.magic == (header.command ^ 0xffffffff) && header.data_length <= kMaxAdbPayload;
}

bool IsPeerClosed(const zx::unowned_channel& channel) {
  if (!channel->is_valid()) {
    return true;
  }
  zx_signals_t observed = 0;
  return channel->wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), &observed) == ZX_OK &&
         (observed & ZX_CHANNEL_PEER_CLOSED) != 0;
}

bool HasClosedStartAdbPeer(
    const fidl::ServerEnd<fadb::UsbAdbImpl>& interface,
    const fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>& bulk_out,
    const fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>& bulk_in) {
  if (IsPeerClosed(interface.channel().borrow())) {
    return true;
  }
  if (bulk_out.is_valid() &&
      (IsPeerClosed(bulk_out.channel().borrow()) || IsPeerClosed(bulk_in.channel().borrow()))) {
    return true;
  }
  return false;
}

}  // namespace

void UsbAdbDevice::PurgeOfflineQueues() {
  const size_t rx_count = rx_requests_.size();
  const size_t reply_count = pending_replies_.size();
  const size_t tx_count = tx_pending_reqs_.size();
  if (rx_count > 0 || reply_count > 0 || tx_count > 0) {
    zxlogf(INFO, "Purging queues (rx_requests: %zu, pending_replies: %zu, tx_pending_reqs: %zu)",
           rx_count, reply_count, tx_count);
  } else {
    zxlogf(DEBUG, "Purging empty queues (rx_requests: 0, pending_replies: 0, tx_pending_reqs: 0)");
  }
  while (!rx_requests_.empty()) {
    rx_requests_.front().Reply(fit::error(ZX_ERR_BAD_STATE));
    rx_requests_.pop();
  }
  while (!pending_replies_.empty()) {
    if (!BulkOutHandedOff() && pending_replies_.front().request().has_value()) {
      bulk_out_ep_.PutRequest(
          usb::FidlRequest(std::move(pending_replies_.front().request().value())));
    }
    pending_replies_.pop();
  }
  while (!tx_pending_reqs_.empty()) {
    CompleteTxn(tx_pending_reqs_.front().completer, ZX_ERR_CANCELED);
    tx_pending_reqs_.pop_front();
  }
  rx_remaining_payload_bytes_ = 0;
  tx_remaining_payload_bytes_ = 0;
  awaiting_new_session_tx_ = false;
  UpdateQueueStats();
}

void UsbAdbDevice::ResetAdbBinding() {
  adb_channel_ = zx::unowned_channel{};
  adb_binding_.reset();
}

void UsbAdbDevice::SetEndpointOwnership(EndpointOwnership& field, inspect::StringProperty& prop,
                                        std::string_view ep_name, EndpointOwnership new_ownership) {
  if (field == new_ownership) {
    return;
  }
  field = new_ownership;
  const std::string_view ownership_str = EndpointOwnershipToString(new_ownership);
  if (component_inspector_.has_value()) {
    prop.Set(std::string(ownership_str));
    RecordEvent(std::string("endpoint_ownership_changed: ") + std::string(ep_name) + "=" +
                std::string(ownership_str));
  }
}

zx::result<> UsbAdbDevice::DisconnectEndpointSync(uint8_t ep_addr, const char* context) {
  fidl::WireResult res = function_.wire_sync()->DisconnectEndpoint(ep_addr);
  if (!res.ok()) {
    zxlogf(WARNING, "Failed to disconnect endpoint 0x%x (%s): %s", ep_addr, context,
           res.FormatDescription().c_str());
    return zx::error(res.status());
  }
  if (res->is_error()) {
    zxlogf(WARNING, "Failed to disconnect endpoint 0x%x (%s): %s", ep_addr, context,
           zx_status_get_string(res->error_value()));
    return zx::error(res->error_value());
  }
  return zx::ok();
}

void UsbAdbDevice::DisconnectExternalEndpoints() {
  if (bulk_out_ownership_ == EndpointOwnership::kExternalConnected &&
      DisconnectEndpointSync(bulk_out_addr(), "external teardown").is_ok()) {
    SetEndpointOwnership(bulk_out_ownership_, bulk_out_ownership_prop_, "bulk_out",
                         EndpointOwnership::kExternalDisconnected);
  }
  if (bulk_in_ownership_ == EndpointOwnership::kExternalConnected &&
      DisconnectEndpointSync(bulk_in_addr(), "external teardown").is_ok()) {
    SetEndpointOwnership(bulk_in_ownership_, bulk_in_ownership_prop_, "bulk_in",
                         EndpointOwnership::kExternalDisconnected);
  }
}

zx::result<> UsbAdbDevice::ConnectExternalEndpoints(
    fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out,
    fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in) {
  auto prepare_endpoint = [this](uint8_t ep_addr, usb::EndpointClient<UsbAdbDevice>& ep,
                                 EndpointOwnership& ownership, inspect::StringProperty& prop,
                                 std::string_view ep_name, bool purge_queues) -> zx::result<> {
    if (ownership == EndpointOwnership::kExternalDisconnected) {
      return zx::ok();
    }
    const bool was_internal = (ownership == EndpointOwnership::kInternal);
    zx::result<> res =
        DisconnectEndpointSync(ep_addr, was_internal ? "internal handoff" : "stale external");
    if (res.is_error()) {
      return res;
    }
    if (was_internal) {
      if (purge_queues) {
        PurgeOfflineQueues();
      }
      ep.SetOnUnbind(nullptr);
      ep.Close();
    }
    SetEndpointOwnership(ownership, prop, ep_name, EndpointOwnership::kExternalDisconnected);
    return zx::ok();
  };

  if (zx::result<> res = prepare_endpoint(bulk_out_addr(), bulk_out_ep_, bulk_out_ownership_,
                                          bulk_out_ownership_prop_, "bulk_out", true);
      res.is_error()) {
    return res;
  }
  if (zx::result<> res = prepare_endpoint(bulk_in_addr(), bulk_in_ep_, bulk_in_ownership_,
                                          bulk_in_ownership_prop_, "bulk_in", false);
      res.is_error()) {
    return res;
  }
  ZX_DEBUG_ASSERT(bulk_out_ownership_ == EndpointOwnership::kExternalDisconnected);
  ZX_DEBUG_ASSERT(bulk_in_ownership_ == EndpointOwnership::kExternalDisconnected);

  auto connect_external =
      [this](uint8_t ep_addr,
             fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> ep) -> zx::result<> {
    fidl::WireResult res = function_.wire_sync()->ConnectToEndpoint(ep_addr, std::move(ep));
    if (!res.ok() || res->is_error()) {
      return zx::error(res.ok() ? res->error_value() : res.status());
    }
    return zx::ok();
  };

  if (zx::result<> res = connect_external(bulk_out_addr(), std::move(bulk_out)); res.is_error()) {
    return res;
  }
  SetEndpointOwnership(bulk_out_ownership_, bulk_out_ownership_prop_, "bulk_out",
                       EndpointOwnership::kExternalConnected);

  if (zx::result<> res = connect_external(bulk_in_addr(), std::move(bulk_in)); res.is_error()) {
    if (DisconnectEndpointSync(bulk_out_addr(), "connect rollback").is_ok()) {
      SetEndpointOwnership(bulk_out_ownership_, bulk_out_ownership_prop_, "bulk_out",
                           EndpointOwnership::kExternalDisconnected);
    }
    return res;
  }
  SetEndpointOwnership(bulk_in_ownership_, bulk_in_ownership_prop_, "bulk_in",
                       EndpointOwnership::kExternalConnected);
  return zx::ok();
}

void UsbAdbDevice::ResetUsbAndStop() {
  if ((state_ == State::kOnline && !usb_disconnect_observed_) ||
      post_stop_action_ == PostStopAction::kReconfigure) {
    post_stop_action_ = PostStopAction::kResetUsb;
    RecordEvent("reset_usb_on_stop");
  }
  ResetOrStopUsb(State::kStoppingForReconnect);
}

void UsbAdbDevice::OnAdbClientUnbound() {
  ResetAdbBinding();
  if (state_ == State::kAwaitingUsbConnection) {
    PurgeOfflineQueues();
    DisconnectExternalEndpoints();
    return;
  }
  ResetUsbAndStop();
}

void UsbAdbDevice::StartAdb(StartAdbRequestView request, StartAdbCompleter::Sync& completer) {
  if (!request->interface.is_valid() ||
      request->bulk_out.is_valid() != request->bulk_in.is_valid()) {
    completer.ReplyError(ZX_ERR_INVALID_ARGS);
    return;
  }

  if (state_ == State::kStoppingForUnbind) {
    zxlogf(WARNING, "ADB connected while stopping for unbind");
    completer.ReplyError(ZX_ERR_BAD_STATE);
    return;
  }

  if (adb_binding_.has_value()) {
    if (IsPeerClosed(adb_channel_->borrow())) {
      zxlogf(INFO, "Retiring peer-closed UsbAdbImpl binding on StartAdb");
      RecordEvent("adb_client_disconnected: unbind");
      OnAdbClientUnbound();
    } else {
      zxlogf(WARNING, "ADB already connected");
      completer.ReplyError(ZX_ERR_ALREADY_BOUND);
      return;
    }
  }

  if (pending_start_adb_.has_value()) {
    if (HasClosedStartAdbPeer(pending_start_adb_->interface, pending_start_adb_->bulk_out,
                              pending_start_adb_->bulk_in)) {
      pending_start_adb_->completer.ReplyError(ZX_ERR_CANCELED);
      pending_start_adb_.reset();
    } else {
      zxlogf(WARNING, "ADB start already pending during stop");
      completer.ReplyError(ZX_ERR_ALREADY_BOUND);
      return;
    }
  }

  if (!request->bulk_out.is_valid() && !IsInternalEndpoints()) {
    completer.ReplyError(ZX_ERR_BAD_STATE);
    return;
  }

  if (state_ == State::kOnline && request->bulk_out.is_valid() &&
      (!BulkOutHandedOff() || !BulkInHandedOff())) {
    if (HasClosedStartAdbPeer(request->interface, request->bulk_out, request->bulk_in)) {
      completer.ReplyError(ZX_ERR_CANCELED);
      return;
    }
    ResetUsbAndStop();
  }

  PendingStartAdb pending{
      .interface = std::move(request->interface),
      .bulk_out = std::move(request->bulk_out),
      .bulk_in = std::move(request->bulk_in),
      .completer = completer.ToAsync(),
  };
  if (state_ == State::kStoppingForReconnect) {
    RecordEvent("adb_client_connected_during_stop");
    pending_start_adb_.emplace(std::move(pending));
    return;
  }

  CompleteStartAdb(std::move(pending));
}

void UsbAdbDevice::CompleteStartAdb(PendingStartAdb pending) {
  if (HasClosedStartAdbPeer(pending.interface, pending.bulk_out, pending.bulk_in)) {
    pending.completer.ReplyError(ZX_ERR_CANCELED);
    return;
  }
  if (pending.bulk_out.is_valid()) {
    if (zx::result<> res =
            ConnectExternalEndpoints(std::move(pending.bulk_out), std::move(pending.bulk_in));
        res.is_error()) {
      pending.completer.ReplyError(res.error_value());
      return;
    }
  } else {
    ZX_DEBUG_ASSERT(IsInternalEndpoints());
  }
  if (state_ == State::kOnline) {
    // We're already online, so send the status change immediately.
    if (auto result =
            fidl::WireSendEvent(pending.interface)->OnStatusChanged(fadb::StatusFlags::kOnline);
        !result.ok()) {
      zxlogf(ERROR, "Could not call UsbAdbImpl.OnStatusChanged.");
    }
  }
  zxlogf(INFO, "ADB client connected");
  RecordEvent("adb_client_connected");

  // Note: adb_binding_ is a fidl::ServerBinding (owning handle). Destroying or replacing
  // adb_binding_ synchronously cancels any pending unbind tasks in the FIDL runtime, so connection
  // ID tracking is not required here.
  adb_channel_ = pending.interface.channel().borrow();
  adb_binding_.emplace(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                       std::move(pending.interface), this, [this](fidl::UnbindInfo info) {
                         zxlogf(INFO, "Device closed with reason '%s'",
                                info.FormatDescription().c_str());
                         RecordEvent("adb_client_disconnected: unbind");
                         OnAdbClientUnbound();
                       });
  pending.completer.ReplySuccess();
}

void UsbAdbDevice::StopAdb(StopAdbCompleter::Sync& completer) {
  zxlogf(INFO, "ADB client requested disconnect.");
  RecordEvent("adb_client_disconnected: StopAdb");
  if (pending_start_adb_.has_value()) {
    pending_start_adb_->completer.ReplyError(ZX_ERR_CANCELED);
    pending_start_adb_.reset();
  }
  if (adb_binding_.has_value()) {
    auto result = fidl::WireSendEvent(*adb_binding_)->OnStatusChanged(fadb::StatusFlags(0));
    if (!result.ok()) {
      zxlogf(ERROR, "Could not call UsbAdbImpl.OnStatusChanged.");
    }
    ResetAdbBinding();
  }

  if (state_ == State::kAwaitingUsbConnection) {
    PurgeOfflineQueues();
    DisconnectExternalEndpoints();
    completer.ReplySuccess();
    return;
  }

  stop_completers_.push_back(completer.ToAsync());
  ResetUsbAndStop();
}

void UsbAdbDevice::SetState(State new_state) {
  zxlogf(INFO, "state_ = State::%s", StateToString(new_state).c_str());
  state_ = new_state;
  if (component_inspector_.has_value()) {
    function_inspect_.SetState(StateToString(state_));
    function_inspect_.SetOnline(state_ == State::kOnline);
    RecordEvent(std::string("state_changed: ") + StateToString(state_));
    UpdateQueueStats();
  }
}

void UsbAdbDevice::ResetOrStopUsb(State stop_state) {
  switch (state_) {
    case State::kStoppingForUnbind:
      zxlogf(INFO, "Stop requested, but already stopping for unbind");
      return;
    case State::kStoppingForReconnect:
      if (stop_state == State::kStoppingForUnbind) {
        zxlogf(INFO, "Stop for unbind requested while already stopping for reconnect");
        PurgeOfflineQueues();
        // Update state to kStoppingForUnbind so CheckUsbStopComplete will perform unbind
        // teardown once in-flight requests complete, then return immediately to avoid
        // re-issuing duplicate CancelAll or Deconfigure FIDL calls.
        SetState(stop_state);
        CheckUsbStopComplete();
        return;
      }
      zxlogf(INFO, "Stop requested, but already stopping for reconnect");
      PurgeOfflineQueues();
      CheckUsbStopComplete();
      return;
    case State::kOnline:
      zxlogf(INFO, "Stopping USB");
      break;
    case State::kAwaitingUsbConnection:
      zxlogf(INFO, "Stop requested during USB startup");
      break;
  }

  // Purge any requests from internal queues.
  PurgeOfflineQueues();

  bulk_in_cancelled_ = false;
  bulk_out_cancelled_ = false;

  const bool was_online = (state_ == State::kOnline);
  SetState(stop_state);

  // Cancel in-flight bulk endpoint requests.
  zxlogf(INFO, "Canceling all bulk endpoint requests");
  if (!BulkInHandedOff() && !bulk_in_endpoint_dead_ && bulk_in_ep_.client().is_valid()) {
    bulk_in_ep_->CancelAll().Then([this](auto& result) {
      bulk_in_cancelled_ = true;
      bulk_in_inspect_.OnCancelAllComplete();
      if (result.is_error()) {
        if (result.error_value().is_domain_error() &&
            result.error_value().domain_error() == ZX_ERR_IO_NOT_PRESENT) {
          zxlogf(INFO,
                 "CancelAll on bulk_in_ep_: hardware endpoint is inactive, request cleanup "
                 "complete");
        } else {
          zxlogf(WARNING, "CancelAll on bulk_in_ep_ failed: %s",
                 result.error_value().FormatDescription().c_str());
        }
      }
      CheckUsbStopComplete();
    });
  } else {
    bulk_in_cancelled_ = true;
    bulk_in_inspect_.SetCancelled(true);
  }

  if (!BulkOutHandedOff() && !bulk_out_endpoint_dead_ && bulk_out_ep_.client().is_valid()) {
    bulk_out_ep_->CancelAll().Then([this](auto& result) {
      bulk_out_cancelled_ = true;
      bulk_out_inspect_.OnCancelAllComplete();
      if (result.is_error()) {
        if (result.error_value().is_domain_error() &&
            result.error_value().domain_error() == ZX_ERR_IO_NOT_PRESENT) {
          zxlogf(INFO,
                 "CancelAll on bulk_out_ep_: hardware endpoint is inactive, request cleanup "
                 "complete");
        } else {
          zxlogf(WARNING, "CancelAll on bulk_out_ep_ failed: %s",
                 result.error_value().FormatDescription().c_str());
        }
      }
      CheckUsbStopComplete();
    });
  } else {
    bulk_out_cancelled_ = true;
    bulk_out_inspect_.SetCancelled(true);
  }

  // Disconnect USB by disabling endpoints if previously online.
  // TODO(b/417808660): Replace logs with Inspect once the bug is fixed.
  disable_endpoints_status_ = ZX_OK;
  if (was_online || pending_endpoint_disable_) {
    zxlogf(INFO, "Disconnecting from USB by disabling endpoints");
    pending_disable_endpoints_ += 2;
    for (const uint8_t ep_addr : {bulk_out_addr(), bulk_in_addr()}) {
      function_->DisableEndpoint({ep_addr}).Then(
          [this, ep_addr](fidl::Result<ffunction::UsbFunction::DisableEndpoint>& result) {
            if (result.is_error()) {
              const zx_status_t error = result.error_value().is_framework_error()
                                            ? result.error_value().framework_error().status()
                                            : result.error_value().domain_error();
              if (error == ZX_ERR_PEER_CLOSED || error == ZX_ERR_CANCELED ||
                  error == ZX_ERR_IO_NOT_PRESENT) {
                zxlogf(INFO,
                       "DisableEndpoint on 0x%x: hardware endpoint is inactive during teardown",
                       ep_addr);
              } else {
                zxlogf(WARNING, "Failed to disable endpoint 0x%x: %s", ep_addr,
                       result.error_value().FormatDescription().c_str());
                if (disable_endpoints_status_ == ZX_OK) {
                  disable_endpoints_status_ = error;
                }
              }
            }
            ZX_ASSERT(pending_disable_endpoints_ > 0);
            if (--pending_disable_endpoints_ == 0) {
              RecordEvent("DisableEndpoints complete");
              CheckUsbStopComplete();
            }
          });
    }
    return;
  }

  CheckUsbStopComplete();
}

void UsbAdbDevice::SendQueued() {
  // Early return if not online. In kAwaitingUsbConnection (offline), QueueTx calls
  // SendQueued to buffer outgoing transactions in `tx_pending_reqs_`, which will be
  // flushed when transitioning to kOnline in EnableEndpoints.
  if (state_ != State::kOnline) {
    return;
  }

  for (auto it = tx_pending_reqs_.begin(); it != tx_pending_reqs_.end();) {
    if (it->status != ZX_OK) {
      // A chunk of this transaction already failed while other chunks remain in flight.
      // Wait for those in-flight chunks to drain in TxComplete() rather than queueing more
      // chunks for a failed transfer or sending subsequent transfers out of stream order.
      return;
    }
    if (it->start == it->request.data().size()) {
      ++it;
      continue;
    }

    std::vector<usb::FidlRequest> requests;
    std::vector<uint64_t> queued_vmo_ids;
    bool copy_failed = false;
    while (it->start < it->request.data().size()) {
      auto req = bulk_in_ep_.GetRequest();
      if (!req) {
        break;
      }
      // Reset request buffers before copying new payload data.
      req->clear_buffers();

      size_t to_copy = std::min(it->request.data().size() - it->start, bulk_tx_vmo_size_);
      zx::result<std::vector<size_t>> actual = req->CachedCopyTo(
          0, it->request.data().data() + it->start, to_copy, bulk_in_ep_.GetMapped());
      if (actual.is_error() || actual->size() != (*req)->data()->size()) {
        zxlogf(ERROR, "CachedCopyTo failed or size mismatch");
        bulk_in_ep_.PutRequest(std::move(req.value()));
        copy_failed = true;
        break;
      }
      size_t actual_total = 0;
      for (size_t i = 0; i < actual->size(); i++) {
        // Fill in size of data.
        (*req)->data()->at(i).size((*actual)[i]);
        actual_total += (*actual)[i];
      }

      queued_vmo_ids.push_back((*req)->data()->at(0).vmo_id().value());
      requests.emplace_back(std::move(*req));
      it->start += actual_total;
    }

    if (requests.empty()) {
      if (copy_failed) {
        it->status = ZX_ERR_INTERNAL;
        it->start = it->request.data().size();
        if (it->in_flight_vmo_ids.empty()) {
          CompleteTxn(it->completer, it->status);
          it = tx_pending_reqs_.erase(it);
          UpdateQueueStats();
          continue;
        }
        return;
      }
      // Out of hardware request descriptors; return until in-flight completions return descriptors.
      return;
    }

    fidl::OneWayStatus result = bulk_in_ep_.QueueRequests(std::move(requests));
    if (!result.ok()) {
      zxlogf(ERROR, "Failed to QueueRequests %s", result.FormatDescription().c_str());
      it->status = ZX_ERR_IO;
      it->start = it->request.data().size();
      if (it->in_flight_vmo_ids.empty()) {
        CompleteTxn(it->completer, it->status);
        tx_pending_reqs_.erase(it);
        UpdateQueueStats();
      }
      return;
    }
    if (host_data_received_) {
      host_session_started_ = true;
    }

    it->in_flight_vmo_ids.insert(it->in_flight_vmo_ids.end(), queued_vmo_ids.begin(),
                                 queued_vmo_ids.end());
    if (copy_failed) {
      it->status = ZX_ERR_INTERNAL;
      it->start = it->request.data().size();
      return;
    }

    if (it->start < it->request.data().size()) {
      // Transaction was partially queued due to descriptor exhaustion.
      // Return and wait for in-flight requests to complete before queueing remaining bytes.
      return;
    }
    ++it;
  }
}

void UsbAdbDevice::ReceiveQueued() {
  // Defensive safeguard to ensure we only process RX completions and pending replies
  // when the driver state is kOnline.
  if (state_ != State::kOnline) {
    return;
  }

  while (!pending_replies_.empty() && !rx_requests_.empty()) {
    auto completion = std::move(pending_replies_.front());
    pending_replies_.pop();

    zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
    const bool is_teardown = IsTeardownStatus(status);
    auto req = usb::FidlRequest(std::move(completion.request().value()));

    if (status != ZX_OK) {
      zx_status_t reply_status = is_teardown ? ZX_ERR_CANCELED : ZX_ERR_INTERNAL;
      if (is_teardown) {
        zxlogf(INFO, "RxComplete called with teardown status: %s.", zx_status_get_string(status));
      } else {
        zxlogf(ERROR, "RxComplete called with error %s.", zx_status_get_string(status));
      }
      bulk_out_inspect_.AddFailedRxBytes(req.length());
      rx_requests_.front().Reply(fit::error(reply_status));
    } else {
      // This should always be true because when we registered VMOs, we only registered one per
      // request.
      ZX_ASSERT(req->data()->size() == 1);
      std::optional<usb::MappedVmo> mapped = bulk_out_ep_.GetMappedRegion(req.request(), 0);
      if (!mapped.has_value()) {
        zxlogf(ERROR, "Failed to get mapped");
        rx_requests_.front().Reply(fit::error(ZX_ERR_INTERNAL));
        rx_requests_.pop();
        UpdateQueueStats();
        // Return the request to the pool instead of re-queueing it with an unresolvable buffer.
        bulk_out_ep_.PutRequest(std::move(req));
        continue;
      }
      auto flush_status = req.CacheFlushInvalidate(bulk_out_ep_.GetMapped());
      if (flush_status != ZX_OK) {
        zxlogf(ERROR, "Cache flush and invalidate failed %s", zx_status_get_string(flush_status));
      }
      size_t rx_bytes = completion.transfer_size().value_or(0);
      if (rx_bytes > kVmoDataSize) {
        zxlogf(ERROR, "USB completion transfer_size %zu exceeds VMO size %zu", rx_bytes,
               kVmoDataSize);
      }
      rx_bytes = std::min(rx_bytes, kVmoDataSize);
      const uint8_t* data = reinterpret_cast<const uint8_t*>(mapped->addr);
      rx_remaining_payload_bytes_ =
          PayloadRemainingAfter(rx_remaining_payload_bytes_, data, rx_bytes);
      rx_requests_.front().Reply(fit::ok(std::vector<uint8_t>(data, data + rx_bytes)));
      bulk_out_inspect_.AddRxBytes(rx_bytes);
    }
    rx_requests_.pop();
    UpdateQueueStats();
    req.reset_buffers(bulk_out_ep_.GetMapped());

    // Do not re-queue requests onto the hardware endpoint if the completion failed due to
    // disconnect, cancellation, or disabled endpoint state; return the request to the pool instead.
    if (is_teardown) {
      bulk_out_ep_.PutRequest(std::move(req));
      continue;
    }

    fidl::OneWayStatus result = bulk_out_ep_.QueueRequest(std::move(req));
    if (!result.ok()) {
      zxlogf(ERROR, "Failed to QueueRequests %s", result.FormatDescription().c_str());
      return;
    }
  }
}

void UsbAdbDevice::QueueTx(QueueTxRequest& request, QueueTxCompleter::Sync& completer) {
  size_t length = request.data().size();
  if (length == 0) {
    zxlogf(INFO, "Invalid argument - Length = 0");
    completer.Reply(fit::error(ZX_ERR_INVALID_ARGS));
    return;
  }
  if (!IsInternalEndpoints()) {
    completer.Reply(fit::error(ZX_ERR_BAD_STATE));
    return;
  }

  switch (state_) {
    case State::kStoppingForUnbind:
    case State::kStoppingForReconnect:
      // Return early during shutdown or reconnect teardown.
      completer.Reply(fit::error(ZX_ERR_BAD_STATE));
      return;
    case State::kAwaitingUsbConnection:
      tx_pending_reqs_.push_back(
          txn_req_t{.request = std::move(request), .start = 0, .completer = completer.ToAsync()});
      UpdateQueueStats();
      SendQueued();
      break;
    case State::kOnline:
      if (IsStaleTx(request.data())) {
        // This is recorded for every dropped transfer, so keep it out of the function's event
        // history, where it could push out how the CNXN was handled.
        bulk_in_inspect_.RecordEvent("dropped_stale_tx_for_new_session");
        completer.Reply(fit::ok());
        return;
      }
      tx_pending_reqs_.push_back(
          txn_req_t{.request = std::move(request), .start = 0, .completer = completer.ToAsync()});
      UpdateQueueStats();
      SendQueued();
      break;
  }
}

size_t UsbAdbDevice::PayloadRemainingAfter(size_t remaining, const uint8_t* data, size_t length) {
  while (length > 0) {
    if (remaining > 0) {
      const size_t consumed = std::min(remaining, length);
      remaining -= consumed;
      data += consumed;
      length -= consumed;
      continue;
    }
    // A header split across two transfers can't be parsed.
    if (length < kAdbHeaderSize) {
      return 0;
    }
    AdbHeader header = AdbHeader::FromBytes(data);
    if (!IsValidAdbHeader(header)) {
      return 0;
    }
    remaining = header.data_length;
    data += kAdbHeaderSize;
    length -= kAdbHeaderSize;
  }
  return remaining;
}

bool UsbAdbDevice::IsStaleTx(const std::vector<uint8_t>& data) {
  if (awaiting_new_session_tx_) {
    // After an in-place session reset, the client's first packet for the new session answers the
    // CNXN (with CNXN, AUTH or STLS), so it starts with a header and is queued only after the whole
    // CNXN has been delivered. Anything else belongs to the previous session. That includes any
    // payload after a dropped header, which may be partly missing: adbd cancels its queued writes
    // when it receives the CNXN.
    if (rx_remaining_payload_bytes_ > 0 || !pending_replies_.empty() ||
        data.size() != kAdbHeaderSize) {
      return true;
    }
    AdbHeader header = AdbHeader::FromBytes(data.data());
    if (!IsValidAdbHeader(header) || !IsHandshakeResponseCommand(header.command)) {
      return true;
    }
    awaiting_new_session_tx_ = false;
  }
  tx_remaining_payload_bytes_ =
      PayloadRemainingAfter(tx_remaining_payload_bytes_, data.data(), data.size());
  return false;
}

void UsbAdbDevice::Receive(ReceiveCompleter::Sync& completer) {
  if (!IsInternalEndpoints()) {
    completer.Reply(fit::error(ZX_ERR_BAD_STATE));
    return;
  }
  switch (state_) {
    case State::kStoppingForUnbind:
    case State::kStoppingForReconnect:
      // Return early during shutdown or reconnect teardown.
      completer.Reply(fit::error(ZX_ERR_BAD_STATE));
      return;
    case State::kAwaitingUsbConnection:
      rx_requests_.emplace(completer.ToAsync());
      UpdateQueueStats();
      break;
    case State::kOnline:
      rx_requests_.emplace(completer.ToAsync());
      UpdateQueueStats();
      ReceiveQueued();
      break;
  }
}

void UsbAdbDevice::RxComplete(std::vector<fendpoint::Completion> completions) {
  std::vector<usb::FidlRequest> requeue_requests;
  for (auto& completion : completions) {
    // This should always be true because when we registered VMOs, we only registered one per
    // request.
    ZX_ASSERT(completion.request()->data()->size() == 1);

    switch (state_) {
      case State::kAwaitingUsbConnection:
        ZX_PANIC("Completion arrived before we sent any requests?");
      case State::kStoppingForUnbind:
      case State::kStoppingForReconnect:
        if (!BulkOutHandedOff()) {
          bulk_out_ep_.PutRequest(usb::FidlRequest(std::move(completion.request().value())));
        }
        CheckUsbStopComplete();
        break;
      case State::kOnline: {
        if (BulkOutHandedOff()) {
          break;
        }
        const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
        if (status == ZX_ERR_IO_REFUSED) {
          usb::FidlRequest req(std::move(completion.request().value()));
          bulk_out_inspect_.AddFailedRxBytes(req.length());
          req.reset_buffers(bulk_out_ep_.GetMapped());
          requeue_requests.emplace_back(std::move(req));
          UpdateQueueStats();
          break;
        }
        if (IsTeardownStatus(status)) {
          if (status == ZX_ERR_IO_NOT_PRESENT && !usb_disconnect_observed_) {
            usb_disconnect_observed_ = true;
            RecordEvent("usb_disconnect_observed: RxComplete");
          }
          zxlogf(INFO, "RxComplete called with teardown status: %s.", zx_status_get_string(status));
          bulk_out_ep_.PutRequest(usb::FidlRequest(std::move(completion.request().value())));
          if (!rx_requests_.empty()) {
            rx_requests_.front().Reply(fit::error(ZX_ERR_CANCELED));
            rx_requests_.pop();
          }
          UpdateQueueStats();
          break;
        }
        if ((host_session_started_ || rx_remaining_payload_bytes_ > 0) &&
            IsAdbConnect(completion)) {
          // The host started a new adb session without a USB disconnect, e.g. because its adb
          // server was restarted. If nothing is in flight in either direction, the client handles
          // the CNXN on its existing connection, so reset the session in place. Otherwise, restart
          // USB as if the cable had been replugged: this flushes both directions, makes the client
          // start over, and makes the host reconnect to a clean device.
          //
          // Bulk OUT is busy if the client holds part of a packet or hasn't read everything sent.
          const size_t transfer_size = completion.transfer_size().value_or(0);
          const bool rx_busy = rx_remaining_payload_bytes_ > 0 || !pending_replies_.empty() ||
                               transfer_size > kAdbHeaderSize;
          // Bulk IN is busy if data for the previous session is being sent. The new host connection
          // may already have read some of it ahead of its CNXN, and sent data can't be withdrawn.
          // The same goes for the client's answer to a previous CNXN that it hasn't sent yet.
          const bool tx_busy = !bulk_in_ep_.RequestsFull() || !tx_pending_reqs_.empty() ||
                               tx_remaining_payload_bytes_ > 0 || awaiting_new_session_tx_;
          if (!rx_busy && !tx_busy) {
            zxlogf(INFO,
                   "Received adb CNXN during an existing host session with nothing in flight; "
                   "resetting the session without restarting USB");
            RecordEvent("host_reconnected: CNXN in-place");
            // Until the client answers the CNXN, anything it queues belongs to the previous
            // session (see IsStaleTx()).
            awaiting_new_session_tx_ = true;
          } else {
            zxlogf(WARNING,
                   "Received adb CNXN during an existing host session with data in flight (bulk "
                   "OUT: %zu payload bytes to deliver, %zu undelivered transfers, %zu stale bytes; "
                   "bulk IN: %zu requests in flight, %zu queued transfers, %zu payload bytes to "
                   "queue%s); restarting USB",
                   rx_remaining_payload_bytes_, pending_replies_.size(),
                   transfer_size - kAdbHeaderSize, bulk_in_ep_.GetInFlightCount(),
                   tx_pending_reqs_.size(), tx_remaining_payload_bytes_,
                   awaiting_new_session_tx_ ? ", answer to a previous CNXN not sent yet" : "");
            RecordEvent(rx_busy ? "host_reconnected: CNXN rx-busy"
                                : "host_reconnected: CNXN tx-busy");
            bulk_out_ep_.PutRequest(usb::FidlRequest(std::move(completion.request().value())));

            // Only an explicit USB reset (Deconfigure() + StartUsb()) makes the host re-enumerate
            // and tears down the client's session. If a bus disconnect is already in progress, the
            // SetConfigured(false) that follows handles it instead.
            ResetUsbAndStop();
            break;
          }
        }

        if (status == ZX_OK) {
          host_data_received_ = true;
        }
        pending_replies_.push(std::move(completion));
        UpdateQueueStats();
        ReceiveQueued();
        break;
      }
    }
  }

  if (!requeue_requests.empty()) {
    if (state_ == State::kOnline) {
      fidl::OneWayStatus result = bulk_out_ep_.QueueRequests(std::move(requeue_requests));
      if (!result.ok()) {
        zxlogf(ERROR, "Failed to re-queue RX requests after IO_REFUSED: %s",
               result.FormatDescription().c_str());
      }
    } else {
      for (auto& req : requeue_requests) {
        bulk_out_ep_.PutRequest(std::move(req));
      }
      CheckUsbStopComplete();
    }
    UpdateQueueStats();
  }
}

bool UsbAdbDevice::IsAdbConnect(const fendpoint::Completion& completion) {
  if (completion.status().value_or(ZX_ERR_INTERNAL) != ZX_OK || !completion.request().has_value()) {
    return false;
  }

  // The host sends a CNXN header as a single short packet. Normally it fills a request on its own.
  // But if the previous host session was killed in the middle of a transfer, the request may
  // already hold some whole packets of that transfer, and the CNXN then completes the request after
  // them. Packets before the final short packet are always full-sized, so the CNXN can only start
  // at a multiple of the max packet size (512 bytes at high speed; 1024 at SuperSpeed is also a
  // multiple of 512).
  const size_t transfer_size = completion.transfer_size().value_or(0);
  if (transfer_size < kAdbHeaderSize || transfer_size > kVmoDataSize ||
      (transfer_size - kAdbHeaderSize) % kBulkMaxPacket != 0) {
    return false;
  }

  std::optional<usb::MappedVmo> mapped = bulk_out_ep_.GetMappedRegion(*completion.request(), 0);
  if (!mapped.has_value()) {
    return false;
  }

  auto header = AdbHeader::FromVaddr(mapped->addr + transfer_size - kAdbHeaderSize);

  return (header.command == kAdbCommandConnect &&
          header.magic == (kAdbCommandConnect ^ 0xffffffff) && header.data_length <= kVmoDataSize &&
          header.arg0 >= kAdbProtocolVersionMin);
}

void UsbAdbDevice::TxComplete(std::vector<fendpoint::Completion> completions) {
  for (auto& completion : completions) {
    switch (state_) {
      case State::kAwaitingUsbConnection:
        ZX_PANIC("Completion arrived before we sent any requests?");
      case State::kStoppingForUnbind:
      case State::kStoppingForReconnect:
        if (!BulkInHandedOff()) {
          bulk_in_ep_.PutRequest(usb::FidlRequest(std::move(completion.request().value())));
        }
        CheckUsbStopComplete();
        break;
      case State::kOnline: {
        if (BulkInHandedOff()) {
          break;
        }
        zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
        if (status == ZX_ERR_IO_NOT_PRESENT) {
          if (!usb_disconnect_observed_) {
            usb_disconnect_observed_ = true;
            RecordEvent("usb_disconnect_observed: TxComplete");
          }
        }
        usb::FidlRequest req(std::move(completion.request().value()));
        std::optional<uint64_t> completed_vmo_id;
        if (req->data().has_value() && !req->data()->empty() &&
            req->data()->at(0).vmo_id().has_value()) {
          completed_vmo_id = req->data()->at(0).vmo_id().value();
        }
        size_t size = req.length();
        if (status == ZX_OK) {
          bulk_in_inspect_.AddTxBytes(completion.transfer_size().value_or(0));
        } else {
          bulk_in_inspect_.AddFailedTxBytes(size);
        }
        bulk_in_ep_.PutRequest(std::move(req));

        if (completed_vmo_id.has_value()) {
          for (auto it = tx_pending_reqs_.begin(); it != tx_pending_reqs_.end(); ++it) {
            auto vmo_it = std::find(it->in_flight_vmo_ids.begin(), it->in_flight_vmo_ids.end(),
                                    *completed_vmo_id);
            if (vmo_it != it->in_flight_vmo_ids.end()) {
              it->in_flight_vmo_ids.erase(vmo_it);
              if (status != ZX_OK && it->status == ZX_OK) {
                it->status = status;
              }
              if ((it->start == it->request.data().size() || it->status != ZX_OK) &&
                  it->in_flight_vmo_ids.empty()) {
                CompleteTxn(it->completer, it->status);
                tx_pending_reqs_.erase(it);
              }
              break;
            }
          }
        }
        UpdateQueueStats();

        // Do not queue requests if status is ZX_ERR_IO_NOT_PRESENT, ZX_ERR_CANCELED, or
        // ZX_ERR_BAD_STATE, as the underlying connection could be disconnected or USB_RESET is
        // being processed. Calling adb_send_locked in such scenario will deadlock and crash the
        // driver (see https://fxbug.dev/42174506).
        if (!IsTeardownStatus(status)) {
          SendQueued();
        }
        break;
      }
    }
  }
}

void UsbAdbDevice::Control(ControlRequest& request, ControlCompleter::Sync& completer) {
  completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
}

zx::result<> UsbAdbDevice::EnableEndpoints() {
  switch (state_) {
    case State::kOnline:
      zxlogf(INFO, "USB endpoints already enabled");
      function_inspect_.OnConfigured();
      return zx::ok();
    case State::kStoppingForUnbind:
      zxlogf(WARNING, "Received request to enable endpoints while unbinding driver");
      return zx::error(ZX_ERR_BAD_STATE);
    case State::kStoppingForReconnect:
      if (post_stop_action_ != PostStopAction::kResetUsb) {
        zxlogf(
            INFO,
            "Enabling endpoints requested while stopping for reconnect; queuing reconfiguration");
        post_stop_action_ = PostStopAction::kReconfigure;
      }
      return zx::ok();
    case State::kAwaitingUsbConnection:
      zxlogf(INFO, "Enabling USB endpoints");
      break;
  }

  if (pending_endpoint_disable_) {
    zx_status_t disable_error = ZX_OK;
    for (const uint8_t ep_addr : {bulk_out_addr(), bulk_in_addr()}) {
      fidl::WireResult result = function_.wire_sync()->DisableEndpoint(ep_addr);
      if (!result.ok() || result->is_error()) {
        const zx_status_t error = result.ok() ? result->error_value() : result.status();
        if (error != ZX_ERR_PEER_CLOSED && error != ZX_ERR_CANCELED &&
            error != ZX_ERR_IO_NOT_PRESENT) {
          zxlogf(WARNING, "Failed to retry DisableEndpoint on 0x%x: %s", ep_addr,
                 zx_status_get_string(error));
          if (disable_error == ZX_OK) {
            disable_error = error;
          }
        }
      }
    }
    if (disable_error != ZX_OK) {
      return zx::error(disable_error);
    }
    pending_endpoint_disable_ = false;
  }

  if ((!BulkOutHandedOff() && (bulk_out_endpoint_dead_ || !bulk_out_ep_.client().is_valid())) ||
      (!BulkInHandedOff() && (bulk_in_endpoint_dead_ || !bulk_in_ep_.client().is_valid()))) {
    zxlogf(ERROR, "Cannot enable ADB endpoints while internal endpoint is dead or invalid");
    const bool dead = (!BulkOutHandedOff() && bulk_out_endpoint_dead_) ||
                      (!BulkInHandedOff() && bulk_in_endpoint_dead_);
    return zx::error(dead ? ZX_ERR_PEER_CLOSED : ZX_ERR_INTERNAL);
  }

  fidl::Arena arena;
  auto configure_ep = [&](const usb_endpoint_info_descriptor_t& ep,
                          const char* name) -> zx::result<> {
    auto ep_config = ffunction::wire::EndpointConfiguration::Builder(arena)
                         .descriptor(ffunction::wire::EndpointDescriptor{
                             .bm_attributes = ep.bm_attributes,
                             .w_max_packet_size = le16toh(ep.w_max_packet_size),
                             .b_interval = ep.b_interval,
                         })
                         .Build();
    fidl::WireResult result =
        function_.wire_sync()->ConfigureEndpoint(ep.b_endpoint_address, ep_config);
    if (!result.ok() || result->is_error()) {
      zx_status_t status = result.ok() ? result->error_value() : result.status();
      zxlogf(WARNING, "Failed to Config %s ep: %s", name, zx_status_get_string(status));
      return zx::error(status);
    }
    return zx::ok();
  };
  if (zx::result<> result = configure_ep(descriptors_.bulk_out_ep, "BULK OUT"); result.is_error()) {
    return result;
  }
  if (zx::result<> result = configure_ep(descriptors_.bulk_in_ep, "BULK IN"); result.is_error()) {
    fidl::WireResult disable_res =
        function_.wire_sync()->DisableEndpoint(descriptors_.bulk_out_ep.b_endpoint_address);
    if (!disable_res.ok() || disable_res->is_error()) {
      const zx_status_t err = disable_res.ok() ? disable_res->error_value() : disable_res.status();
      if (err != ZX_ERR_PEER_CLOSED && err != ZX_ERR_CANCELED && err != ZX_ERR_IO_NOT_PRESENT) {
        pending_endpoint_disable_ = true;
      }
    }
    return result;
  }

  bulk_out_inspect_.SetCancelled(false);
  bulk_in_inspect_.SetCancelled(false);
  bulk_out_inspect_.SnapshotTransferStats();
  bulk_in_inspect_.SnapshotTransferStats();
  function_inspect_.OnConfigured();

  if (!BulkOutHandedOff()) {
    // queue RX requests
    std::vector<usb::FidlRequest> requests;
    while (auto req = bulk_out_ep_.GetRequest()) {
      req->reset_buffers(bulk_out_ep_.GetMapped());
      auto status = req->CacheFlushInvalidate(bulk_out_ep_.GetMapped());
      if (status != ZX_OK) {
        zxlogf(ERROR, "Cache flush and invalidate failed %s", zx_status_get_string(status));
        bulk_out_ep_.PutRequest(std::move(req.value()));
        continue;
      }

      requests.emplace_back(std::move(*req));
    }

    fidl::OneWayStatus result = bulk_out_ep_.QueueRequests(std::move(requests));
    if (!result.ok()) {
      zxlogf(ERROR, "Failed to QueueRequests %s", result.FormatDescription().c_str());
    }
  }

  if (adb_binding_.has_value()) {
    auto result = fidl::WireSendEvent(*adb_binding_)->OnStatusChanged(fadb::StatusFlags::kOnline);
    if (!result.ok()) {
      zxlogf(ERROR, "Could not call UsbAdbImpl.OnStatusChanged.");
    }
  }

  usb_disconnect_observed_ = false;
  host_data_received_ = false;
  host_session_started_ = false;
  rx_remaining_payload_bytes_ = 0;
  // Transfers queued while offline weren't tracked by IsStaleTx(), and are sent next.
  tx_remaining_payload_bytes_ = 0;
  for (const txn_req_t& txn : tx_pending_reqs_) {
    tx_remaining_payload_bytes_ = PayloadRemainingAfter(
        tx_remaining_payload_bytes_, txn.request.data().data(), txn.request.data().size());
  }
  awaiting_new_session_tx_ = false;
  SetState(State::kOnline);

  if (IsInternalEndpoints()) {
    SendQueued();
    ReceiveQueued();
  }
  return zx::ok();
}

void UsbAdbDevice::SetConfigured(SetConfiguredRequest& request,
                                 SetConfiguredCompleter::Sync& completer) {
  zxlogf(INFO, "configured? - %d", request.configured());
  if (request.configured()) {
    if (zx::result<> result = EnableEndpoints(); result.is_error()) {
      completer.Reply(result.take_error());
      return;
    }
    completer.Reply(zx::ok());
    return;
  }

  post_stop_action_ = PostStopAction::kNone;
  switch (state_) {
    case State::kAwaitingUsbConnection:
      if (pending_endpoint_disable_) {
        set_configured_completers_.push_back(completer.ToAsync());
        ResetOrStopUsb(State::kStoppingForReconnect);
        return;
      }
      // It's normal to receive SetConfigured(false) while the connection is
      // starting up - reply immediately.
      completer.Reply(zx::ok());
      return;
    case State::kOnline:
      RecordEvent("usb_bus_disconnected: SetConfigured(false)");
      function_inspect_.OnUnconfigureStart();
      set_configured_completers_.push_back(completer.ToAsync());
      ResetOrStopUsb(State::kStoppingForReconnect);
      return;
    case State::kStoppingForUnbind:
    case State::kStoppingForReconnect:
      zxlogf(INFO, "Received SetConfigured(false) while already stopping; coalescing completer.");
      set_configured_completers_.push_back(completer.ToAsync());
      CheckUsbStopComplete();
      return;
  }
}

void UsbAdbDevice::SetInterface(SetInterfaceRequest& request,
                                SetInterfaceCompleter::Sync& completer) {
  zxlogf(INFO, "SetInterface called");
  uint8_t interface = request.interface();
  uint8_t alt_setting = request.alt_setting();

  if (interface != descriptors_.adb_intf.b_interface_number || alt_setting != 0) {
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
    return;
  }
  completer.Reply(zx::ok());
}

void UsbAdbDevice::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_usb_function::UsbFunctionInterface> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  zxlogf(WARNING, "Unknown method %ld", metadata.method_ordinal);
}

void UsbAdbDevice::CheckUsbStopComplete() {
  if (state_ != State::kStoppingForUnbind && state_ != State::kStoppingForReconnect) {
    return;
  }

  // Teardown barrier: do not reply to held `SetConfigured(false)` / `StopAdb()` completers or tear
  // down `usb_function_binding_` until DWC3 has returned every in-flight bulk IN/OUT request VMO
  // (`AllRequestsReturned()`), acknowledged both endpoint `CancelAll()` calls
  // (`CancelAllCompleted()`), and completed both `DisableEndpoint()` calls
  // (`DisableEndpointsCompleted()`).
  if (!AllRequestsReturned() || !CancelAllCompleted() || !DisableEndpointsCompleted()) {
    // Still waiting for outstanding USB requests, CancelAll calls, or DisableEndpoint calls.
    // TODO(b/417808660): Replace logs with Inspect once the bug is fixed.
    zxlogf(
        INFO,
        "Not all USB stop steps complete (in_inflight:%zu/%zu out_inflight:%zu/%zu cancel_in:%d cancel_out:%d pending_disable:%u)",
        bulk_in_ep_.GetInFlightCount(), bulk_in_ep_.GetTotalCount(),
        bulk_out_ep_.GetInFlightCount(), bulk_out_ep_.GetTotalCount(), bulk_in_cancelled_,
        bulk_out_cancelled_, pending_disable_endpoints_);
    return;
  }

  zxlogf(INFO, "Completing USB stop.");
  if (function_inspect_.is_unconfiguring()) {
    function_inspect_.OnUnconfigureComplete();
  } else {
    function_inspect_.SetConfigured(false);
  }
  usb_disconnect_observed_ = false;
  // Passive host bus resets and cable disconnects keep `usb_function_binding_` intact in
  // `usb-peripheral` (`should_deconfigure_usb == false`), avoiding controller bounce loops while
  // unplugging. `Deconfigure()` is strictly reserved for explicit daemon stops
  // (`PostStopAction::kResetUsb`) and driver unbind (`kStoppingForUnbind`).
  const PostStopAction post_stop_action = std::exchange(post_stop_action_, PostStopAction::kNone);
  const bool should_deconfigure_usb =
      (state_ == State::kStoppingForUnbind) || (post_stop_action == PostStopAction::kResetUsb);

  if (adb_binding_.has_value() && IsPeerClosed(adb_channel_->borrow())) {
    zxlogf(INFO, "Retiring peer-closed UsbAdbImpl binding on USB stop completion");
    RecordEvent("adb_client_disconnected: unbind");
    ResetAdbBinding();
  }

  if (adb_binding_.has_value()) {
    auto result = fidl::WireSendEvent(*adb_binding_)->OnStatusChanged(fadb::StatusFlags(0));
    if (!result.ok()) {
      zxlogf(ERROR, "Could not call UsbAdbImpl.OnStatusChanged.");
    }
    if (should_deconfigure_usb) {
      ResetAdbBinding();
    }
  }

  // Disconnect caller-owned endpoints before replying to held `SetConfigured(false)` completers
  // so `usb-peripheral` sees `DisconnectEndpoint` before tearing down endpoint allocations.
  if (!adb_binding_.has_value()) {
    DisconnectExternalEndpoints();
  }

  // Reply to held `SetConfigured(false)` completers BEFORE calling `Deconfigure()` and closing
  // `usb_function_binding_` so `usb-peripheral` observes `ZX_OK` even during driver unbind.
  // TODO(b/417808660): Replace logs with Inspect once the bug is fixed.
  zxlogf(INFO, "Calling set_configured_completers_");
  const zx_status_t set_configured_status = disable_endpoints_status_;
  disable_endpoints_status_ = ZX_OK;
  pending_endpoint_disable_ = (set_configured_status != ZX_OK);
  while (!set_configured_completers_.empty()) {
    set_configured_completers_.back().Reply(zx::make_result(set_configured_status));
    set_configured_completers_.pop_back();
  }

  if (should_deconfigure_usb && usb_function_binding_.has_value()) {
    fidl::WireResult deconfigure = function_.wire_sync()->Deconfigure();
    if (!deconfigure.ok()) {
      zxlogf(WARNING, "Failed to deconfigure: %s", deconfigure.FormatDescription().c_str());
    } else if (deconfigure->is_error()) {
      zxlogf(ERROR, "Failed to deconfigure: %s", zx_status_get_string(deconfigure->error_value()));
    } else {
      pending_endpoint_disable_ = false;
    }
    usb_function_binding_.reset();
  }

  // Is this a proper shutdown, an ADB-requested USB reset, or a host/bus unconfigure?
  if (state_ == State::kStoppingForUnbind) {
    bulk_out_ep_.SetOnUnbind(nullptr);
    bulk_in_ep_.SetOnUnbind(nullptr);
    bulk_out_ep_.Close();
    bulk_in_ep_.Close();
    while (!stop_completers_.empty()) {
      stop_completers_.back().Reply(zx::ok());
      stop_completers_.pop_back();
    }
    if (pending_start_adb_.has_value()) {
      pending_start_adb_->completer.ReplyError(ZX_ERR_BAD_STATE);
      pending_start_adb_.reset();
    }
    zxlogf(INFO, "Shutting down driver.");
    if (shutdown_callback_.has_value()) {
      shutdown_callback_.value()(zx::ok());
      shutdown_callback_.reset();
    }
    return;
  }

  if (should_deconfigure_usb) {
    zxlogf(INFO, "Restarting USB connection.");
    if (zx::result<> result = StartUsb(); result.is_error()) {
      zxlogf(WARNING, "Restarting USB connection failed: %s", result.status_string());
      RecordEvent("restarting_usb_connection_failed");
      SetState(State::kAwaitingUsbConnection);
    }
  } else {
    SetState(State::kAwaitingUsbConnection);
  }

  // Reply to `StopAdb()` and complete any queued `StartAdb()` before applying a pending
  // reconfiguration so external endpoints are connected prior to `EnableEndpoints()` and the next
  // session never connects while USB is resetting.
  while (!stop_completers_.empty()) {
    stop_completers_.back().Reply(zx::ok());
    stop_completers_.pop_back();
  }
  if (pending_start_adb_.has_value()) {
    PendingStartAdb pending = std::move(*pending_start_adb_);
    pending_start_adb_.reset();
    CompleteStartAdb(std::move(pending));
  }

  if (!should_deconfigure_usb && post_stop_action == PostStopAction::kReconfigure) {
    zxlogf(INFO, "Applying pending reconfiguration after stop complete");
    if (zx::result<> result = EnableEndpoints(); result.is_error()) {
      zxlogf(ERROR, "Failed to apply pending reconfiguration: %s", result.status_string());
    }
  }
}

void UsbAdbDevice::Stop(fdf::StopCompleter completer) {
  RecordEvent("driver_stopped");
  if (throughput_tracker_) {
    throughput_tracker_->Stop();
  }
  shutdown_callback_.emplace(std::move(completer));
  ResetOrStopUsb(State::kStoppingForUnbind);
}

namespace {

size_t ProbeBulkTxVmoSize(
    fidl::UnownedClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> endpoint_client) {
  fidl::Result info_result = fidl::Call(endpoint_client)->GetInfo();
  if (info_result.is_ok() && info_result->info().Which() == fendpoint::EndpointInfo::Tag::kBulk &&
      info_result->info().bulk()->supports_scatter_gather().value_or(false)) {
    return kScatterGatherBulkTxVmoSize;
  }
  return kVmoDataSize;
}

}  // namespace

zx_status_t UsbAdbDevice::InitEndpoint(
    fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> endpoint_client,
    usb::EndpointClient<UsbAdbDevice>& ep, uint32_t req_count, size_t vmo_data_size) {
  zx_status_t status = ep.Init(std::move(endpoint_client), dispatcher());
  if (status != ZX_OK) {
    zxlogf(ERROR, "Failed to init UsbEndpoint %s", zx_status_get_string(status));
    return status;
  }

  // TODO(127854): When we support active pinning of VMOs, adb may want to use VMOs that are not
  // perpetually pinned.
  auto actual = ep.AddRequests(req_count, vmo_data_size);
  if (actual != req_count) {
    zxlogf(ERROR, "Wanted %u requests, only got %zu requests", req_count, actual);
  }
  return actual == 0 ? ZX_ERR_INTERNAL : ZX_OK;
}

zx::result<> UsbAdbDevice::Start(fdf::DriverContext context) {
  auto client =
      context.incoming().Connect<fuchsia_hardware_usb_function::UsbFunctionService::Device>();

  if (client.is_error()) {
    zxlogf(ERROR, "Failed to connect fidl protocol");
    return client.take_error();
  }

  zx::result bulk_out_endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  if (bulk_out_endpoints.is_error()) {
    return bulk_out_endpoints.take_error();
  }
  zx::result bulk_in_endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  if (bulk_in_endpoints.is_error()) {
    return bulk_in_endpoints.take_error();
  }

  std::vector<ffunction::EndpointResource> resources;
  resources.push_back(ffunction::EndpointResource(
      fdescriptor::EndpointDirection::kOut, std::move(bulk_out_endpoints->server),
      fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk({}), kBulkMaxPacket));
  resources.push_back(ffunction::EndpointResource(
      fdescriptor::EndpointDirection::kIn, std::move(bulk_in_endpoints->server),
      fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk({}), kBulkMaxPacket));

  fidl::Request<ffunction::UsbFunction::AllocResources> alloc_req;
  alloc_req.interface_count(1);
  alloc_req.endpoints(std::move(resources));

  fidl::Result alloc_result = fidl::Call(*client)->AllocResources(std::move(alloc_req));
  if (alloc_result.is_error()) {
    zxlogf(ERROR, "AllocResources failed: %s",
           alloc_result.error_value().FormatDescription().c_str());
    return zx::error(alloc_result.error_value().is_framework_error()
                         ? alloc_result.error_value().framework_error().status()
                         : alloc_result.error_value().domain_error());
  }
  function_.Bind(std::move(*client), dispatcher());

  auto& response = alloc_result.value();
  descriptors_.adb_intf.b_interface_number = response.interface_nums()[0];
  descriptors_.bulk_out_ep.b_endpoint_address = response.endpoint_addrs()[0];
  descriptors_.bulk_in_ep.b_endpoint_address = response.endpoint_addrs()[1];

  zx_status_t status =
      InitEndpoint(std::move(bulk_out_endpoints->client), bulk_out_ep_, kBulkRxCount, kVmoDataSize);
  if (status != ZX_OK) {
    zxlogf(ERROR, "InitEndpoint failed - %s.", zx_status_get_string(status));
    return zx::error(status);
  }
  bulk_out_ep_.SetOnUnbind([this] {
    if (BulkOutHandedOff()) {
      return;
    }
    bulk_out_endpoint_dead_ = true;
    bulk_out_cancelled_ = true;
    CheckUsbStopComplete();
  });
  bulk_tx_vmo_size_ = ProbeBulkTxVmoSize(bulk_in_endpoints->client.borrow());
  status = InitEndpoint(std::move(bulk_in_endpoints->client), bulk_in_ep_, kBulkTxCount,
                        bulk_tx_vmo_size_);
  if (status != ZX_OK) {
    bulk_out_ep_.SetOnUnbind(nullptr);
    bulk_out_ep_.Close();
    zxlogf(ERROR, "InitEndpoint failed - %s.", zx_status_get_string(status));
    return zx::error(status);
  }
  bulk_in_ep_.SetOnUnbind([this] {
    if (BulkInHandedOff()) {
      return;
    }
    bulk_in_endpoint_dead_ = true;
    bulk_in_cancelled_ = true;
    CheckUsbStopComplete();
  });
  auto serve_result = outgoing()->AddService<fadb::Service>(fadb::Service::InstanceHandler({
      .adb = device_bindings_.CreateHandler(this, fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                                            fidl::kIgnoreBindingClosure),
  }));
  if (serve_result.is_error()) {
    bulk_out_ep_.SetOnUnbind(nullptr);
    bulk_in_ep_.SetOnUnbind(nullptr);
    bulk_out_ep_.Close();
    bulk_in_ep_.Close();
    zxlogf(ERROR, "Failed to add Device service %s", serve_result.status_string());
    return serve_result.take_error();
  }

  component_inspector_ = context.CreateInspector(this);
  if (component_inspector_.has_value()) {
    inspect_node_ = component_inspector_->root().CreateChild("usb-adb-function");
    constexpr size_t kEventCapacity = 64;
    function_inspect_.Init(inspect_node_, StateToString(state_), kEventCapacity);
    bulk_out_ownership_prop_ = inspect_node_.CreateString(
        "bulk_out_ownership", std::string(EndpointOwnershipToString(bulk_out_ownership_)));
    bulk_in_ownership_prop_ = inspect_node_.CreateString(
        "bulk_in_ownership", std::string(EndpointOwnershipToString(bulk_in_ownership_)));
    bulk_in_inspect_.Init(inspect_node_, "bulk_in", kEventCapacity);
    bulk_in_inspect_.SetPoolCountsCallback([this]() { return bulk_in_ep_.GetPoolCounts(); });
    bulk_out_inspect_.Init(inspect_node_, "bulk_out", kEventCapacity);
    bulk_out_inspect_.SetPoolCountsCallback([this]() { return bulk_out_ep_.GetPoolCounts(); });

    RecordEvent("driver_started");
    throughput_tracker_.emplace(dispatcher(), [this](zx::duration delta) {
      bulk_in_inspect_.MeasureThroughput(delta);
      bulk_out_inspect_.MeasureThroughput(delta);
      UpdateQueueStats();
    });
    throughput_tracker_->Start();
  } else {
    zxlogf(WARNING, "Failed to initialize inspector");
  }

  zx::result<> start_usb_result = StartUsb();
  if (start_usb_result.is_error()) {
    bulk_out_ep_.Close();
    bulk_in_ep_.Close();
    return start_usb_result.take_error();
  }
  return zx::ok();
}

zx::result<> UsbAdbDevice::StartUsb() {
  zx::result iface_endpoints =
      fidl::CreateEndpoints<fuchsia_hardware_usb_function::UsbFunctionInterface>();
  if (iface_endpoints.is_error()) {
    zxlogf(ERROR, "CreateEndpoints failed %s", iface_endpoints.status_string());
    return iface_endpoints.take_error();
  }
  usb_function_binding_.emplace(
      dispatcher(), std::move(iface_endpoints->server), this, [this](fidl::UnbindInfo info) {
        zxlogf(INFO, "usb_function_binding_ successfully and fully unbound: %s",
               info.FormatDescription().c_str());
        RecordEvent("usb_function_disconnected: unbind");
      });

  fidl::WireResult config_res = function_.wire_sync()->Configure(
      fidl::VectorView<uint8_t>::FromExternal(reinterpret_cast<uint8_t*>(&descriptors_),
                                              sizeof(descriptors_)),
      std::move(iface_endpoints->client));
  if (!config_res.ok() || config_res->is_error()) {
    zx_status_t status = config_res.ok() ? config_res->error_value() : config_res.status();
    zxlogf(WARNING, "Configure failed: %s", zx_status_get_string(status));
    usb_function_binding_.reset();
    return zx::error(status);
  }

  SetState(State::kAwaitingUsbConnection);
  bulk_in_cancelled_ = false;
  bulk_out_cancelled_ = false;
  return zx::ok();
}

}  // namespace usb_adb_function

FUCHSIA_DRIVER_EXPORT2(usb_adb_function::UsbAdbDevice);
