// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/adb/bin/adb/usb-session.h"

#include <lib/async/cpp/task.h>
#include <lib/fit/defer.h>
#include <lib/syslog/cpp/macros.h>

#include <algorithm>
#include <cstring>
#include <optional>
#include <utility>

namespace adb {

namespace {

static_assert(kAdbHeaderSize == sizeof(amessage));

bool IsHandshakeResponseCommand(uint32_t command) {
  return command == A_CNXN || command == A_AUTH || command == A_STLS;
}

bool IsValidAdbHeader(const amessage& header, size_t max_payload = MAX_PAYLOAD) {
  return header.magic == (header.command ^ 0xffffffff) && header.data_length <= max_payload;
}

bool IsDisconnectStatus(zx_status_t status) {
  return status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_BAD_STATE || status == ZX_ERR_PEER_CLOSED;
}

}  // namespace

size_t QueryBulkSlotSize(fidl::UnownedClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> ep,
                         bool writable) {
  auto info = fidl::WireCall(ep)->GetInfo();
  if (info.ok() && info->is_ok() && info->value()->info.is_bulk() &&
      info->value()->info.bulk().has_supports_scatter_gather() &&
      info->value()->info.bulk().supports_scatter_gather()) {
    return writable ? kScatterGatherTxSlotSize : kScatterGatherRxSlotSize;
  }
  return kDefaultBulkSlotSize;
}

bool IsAdbConnectPacket(std::span<const uint8_t> data, size_t max_slot_size) {
  if (data.size() < sizeof(amessage) || data.size() > max_slot_size ||
      (data.size() - sizeof(amessage)) % kBulkMaxPacketSize != 0) {
    return false;
  }

  amessage header{};
  memcpy(&header, data.data() + data.size() - sizeof(amessage), sizeof(amessage));
  return header.command == A_CNXN && header.magic == (A_CNXN ^ 0xffffffff) &&
         header.data_length <= MAX_PAYLOAD_V1 && header.arg0 >= A_VERSION_MIN;
}

UsbSessionInspect::UsbSessionInspect(inspect::Node& parent, std::string_view name)
    : node_(parent.CreateChild(std::string(name))), online_(node_.CreateBool("online", false)) {
  bulk_out_.Init(node_, "bulk_out", kEventCapacity);
  bulk_out_.SetPoolCountsCallback([this]() -> std::pair<size_t, size_t> {
    return {rx_in_flight_.load(std::memory_order_relaxed),
            rx_total_.load(std::memory_order_relaxed)};
  });
  bulk_in_.Init(node_, "bulk_in", kEventCapacity);
  bulk_in_.SetPoolCountsCallback([this]() -> std::pair<size_t, size_t> {
    return {tx_in_flight_.load(std::memory_order_relaxed),
            tx_total_.load(std::memory_order_relaxed)};
  });
}

uint64_t UsbSessionInspect::BeginSession() {
  std::lock_guard<std::mutex> lock(state_mutex_);
  const uint64_t session_id = ++next_session_id_;
  active_session_id_ = session_id;
  online_.Set(false);
  rx_in_flight_.store(0, std::memory_order_relaxed);
  rx_total_.store(0, std::memory_order_relaxed);
  tx_in_flight_.store(0, std::memory_order_relaxed);
  tx_total_.store(0, std::memory_order_relaxed);
  return session_id;
}

void UsbSessionInspect::EndSession(uint64_t session_id) {
  std::lock_guard<std::mutex> lock(state_mutex_);
  if (active_session_id_ != session_id) {
    return;
  }
  active_session_id_ = 0;
  online_.Set(false);
  rx_in_flight_.store(0, std::memory_order_relaxed);
  rx_total_.store(0, std::memory_order_relaxed);
  tx_in_flight_.store(0, std::memory_order_relaxed);
  tx_total_.store(0, std::memory_order_relaxed);
}

void UsbSessionInspect::SetOnline(uint64_t session_id, bool online) {
  std::lock_guard<std::mutex> lock(state_mutex_);
  if (active_session_id_ != session_id) {
    return;
  }
  online_.Set(online);
}

void UsbSessionInspect::UpdateRxPool(uint64_t session_id, std::pair<size_t, size_t> counts) {
  std::lock_guard<std::mutex> lock(state_mutex_);
  if (active_session_id_ != session_id) {
    return;
  }
  rx_in_flight_.store(counts.first, std::memory_order_relaxed);
  rx_total_.store(counts.second, std::memory_order_relaxed);
}

void UsbSessionInspect::UpdateTxPool(uint64_t session_id, std::pair<size_t, size_t> counts) {
  std::lock_guard<std::mutex> lock(state_mutex_);
  if (active_session_id_ != session_id) {
    return;
  }
  tx_in_flight_.store(counts.first, std::memory_order_relaxed);
  tx_total_.store(counts.second, std::memory_order_relaxed);
}

UsbSession::UsbSession(Delegate* delegate, size_t rx_slot_size, size_t tx_slot_size,
                       std::shared_ptr<libsync::Completion> teardown_complete,
                       std::shared_ptr<UsbSessionInspect> inspect)
    : teardown_signaler_{std::move(teardown_complete)},
      rx_slot_size_(rx_slot_size),
      tx_slot_size_(tx_slot_size),
      inspect_(std::move(inspect)),
      inspect_session_id_(inspect_ ? inspect_->BeginSession() : 0),
      delegate_(delegate) {}

UsbSession::~UsbSession() {
  bulk_out_ep_.Close();
  bulk_in_ep_.Close();
  if (inspect_) {
    inspect_->EndSession(inspect_session_id_);
  }
}

zx_status_t UsbSession::Init(
    fidl::ClientEnd<fuchsia_hardware_adb::UsbAdbImpl> impl_client,
    fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out_client,
    fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in_client,
    async_dispatcher_t* dispatcher, std::shared_ptr<libsync::Completion> impl_teardown) {
  auto fail_cleanup = fit::defer([this, &impl_teardown]() {
    BeginTeardown();
    if (impl_teardown) {
      impl_teardown->Signal();
    }
  });

  if (!impl_client.is_valid() || !bulk_out_client.is_valid() || !bulk_in_client.is_valid() ||
      dispatcher == nullptr || rx_slot_size_ == 0 || tx_slot_size_ == 0) {
    FX_LOGS(ERROR) << "Invalid UsbSession::Init arguments";
    return ZX_ERR_INVALID_ARGS;
  }

  std::shared_ptr<UsbSession> self = shared_from_this();
  {
    std::lock_guard<std::mutex> lock(mutex_);
    if (lifecycle_ == Lifecycle::kStopping) {
      return ZX_ERR_CANCELED;
    }
    dispatcher_ = dispatcher;
  }
  if (zx_status_t status = bulk_out_ep_.Init(std::move(bulk_out_client), dispatcher);
      status != ZX_OK) {
    FX_PLOGS(ERROR, status) << "Failed to initialize bulk OUT endpoint";
    return status;
  }
  bulk_in_ep_.SetOnUnbind([weak_self = std::weak_ptr<UsbSession>(self)]() {
    if (auto s = weak_self.lock()) {
      s->OnBulkInUnbound();
    }
  });
  if (zx_status_t status = bulk_in_ep_.Init(std::move(bulk_in_client), dispatcher);
      status != ZX_OK) {
    FX_PLOGS(ERROR, status) << "Failed to initialize bulk IN endpoint";
    return status;
  }

  // TODO(https://fxbug.dev/42078432): Unregister VMOs while USB is offline and re-register them on
  // ONLINE transitions so scatter-gather DMA buffers (up to 80 KiB across RX and TX) do not remain
  // pinned while disconnected.
  if (bulk_out_ep_.AddRequests(1, rx_slot_size_) != 1 ||
      bulk_in_ep_.AddRequests(1, tx_slot_size_) != 1) {
    FX_LOGS(ERROR) << "Failed to register USB endpoint VMOs";
    return ZX_ERR_INTERNAL;
  }
  if (inspect_) {
    inspect_->UpdateRxPool(inspect_session_id_, bulk_out_ep_.GetPoolCounts());
    inspect_->UpdateTxPool(inspect_session_id_, bulk_in_ep_.GetPoolCounts());
  }

  // Clean and invalidate the RX slot once on init so stale cache lines cannot corrupt the first
  // DMA transfer; subsequent completions invalidate `[0, transfer_size)` before reading.
  if (std::optional<usb::FidlRequest> rx_req = bulk_out_ep_.GetRequest(); rx_req.has_value()) {
    rx_req->reset_buffers(bulk_out_ep_.GetMapped());
    if (zx_status_t flush_status = rx_req->CacheFlushInvalidate(bulk_out_ep_.GetMapped());
        flush_status != ZX_OK) {
      FX_PLOGS(WARNING, flush_status) << "CacheFlushInvalidate failed on bulk OUT init";
    }
    bulk_out_ep_.PutRequest(std::move(*rx_req));
  }

  std::lock_guard<std::mutex> lock(mutex_);
  if (lifecycle_ == Lifecycle::kStopping) {
    return ZX_ERR_CANCELED;
  }
  lifecycle_ = Lifecycle::kRunning;
  impl_ = fidl::WireSharedClient<fuchsia_hardware_adb::UsbAdbImpl>(
      std::move(impl_client), dispatcher, this,
      fidl::ObserveTeardown([impl_teardown = std::move(impl_teardown), keep_alive = self]() {
        if (impl_teardown) {
          impl_teardown->Signal();
        }
      }));
  fail_cleanup.cancel();
  return ZX_OK;
}

void UsbSession::BeginTeardown() {
  fidl::WireSharedClient<fuchsia_hardware_adb::UsbAdbImpl> old_impl;
  {
    std::lock_guard<std::mutex> lock(mutex_);
    if (lifecycle_ == Lifecycle::kStopping) {
      return;
    }
    lifecycle_ = Lifecycle::kStopping;
    online_ = false;
    tx_offline_ = true;
    delegate_ = nullptr;
    host_session_state_ = HostSessionState::kIdle;
    ResetRxStateLocked();
    tx_remaining_payload_bytes_ = 0;
    tx_chunk_in_flight_ = false;
    tx_has_more_chunks_ = false;
    tx_done_ = true;
    tx_status_ = ZX_ERR_CANCELED;
    old_impl = std::move(impl_);
  }
  tx_cv_.notify_all();
  bulk_out_ep_.Close();
  bulk_in_ep_.Close();
  if (inspect_) {
    inspect_->EndSession(inspect_session_id_);
  }
  if (old_impl.is_valid()) {
    old_impl.AsyncTeardown();
  }
}

void UsbSession::OnStatusChanged(
    fidl::WireEvent<fuchsia_hardware_adb::UsbAdbImpl::OnStatusChanged>* event) {
  const bool is_online =
      static_cast<bool>(event->status & fuchsia_hardware_adb::wire::StatusFlags::kOnline);
  bool should_queue = false;
  bool status_changed = false;
  Delegate* delegate_for_offline = nullptr;
  {
    std::lock_guard<std::mutex> lock(mutex_);
    if (lifecycle_ != Lifecycle::kRunning) {
      return;
    }
    if (!is_online) {
      tx_offline_ = true;
    }
    if (online_ != is_online) {
      online_ = is_online;
      status_changed = true;
      online_epoch_++;
      tx_epoch_++;
      host_session_state_ = HostSessionState::kIdle;
      ResetRxStateLocked();
      consecutive_rx_errors_ = 0;
      tx_remaining_payload_bytes_ = 0;
      tx_has_more_chunks_ = false;
      if (is_online) {
        rx_halted_ = false;
        tx_offline_ = false;
        should_queue = true;
      } else {
        delegate_for_offline = delegate_;
      }
    }
  }
  if (status_changed && inspect_) {
    inspect_->SetOnline(inspect_session_id_, is_online);
    if (is_online) {
      inspect_->bulk_out().SetCancelled(false);
      inspect_->bulk_in().SetCancelled(false);
      inspect_->bulk_out().RecordEvent("online");
      inspect_->bulk_in().SnapshotTransferStats();
    } else {
      inspect_->bulk_out().RecordEvent("offline");
      inspect_->bulk_in().SnapshotTransferStats();
    }
  }
  if (delegate_for_offline != nullptr) {
    delegate_for_offline->OnOfflineOnDispatcher();
  }
  if (should_queue) {
    QueueReadRequest();
  }
}

void UsbSession::on_fidl_error(fidl::UnbindInfo info) {
  if (info.reason() == fidl::Reason::kDispatcherError) {
    return;
  }
  Delegate* delegate = nullptr;
  {
    std::lock_guard<std::mutex> lock(mutex_);
    if (lifecycle_ != Lifecycle::kRunning) {
      return;
    }
    online_ = false;
    tx_offline_ = true;
    delegate = delegate_;
  }
  if (inspect_) {
    inspect_->SetOnline(inspect_session_id_, false);
  }
  if (delegate != nullptr) {
    delegate->OnImplError(shared_from_this(), info);
  }
}

size_t UsbSession::PayloadRemainingAfter(size_t remaining, std::span<const uint8_t> data) {
  const uint8_t* ptr = data.data();
  size_t length = data.size();
  while (length > 0) {
    if (remaining > 0) {
      const size_t consumed = std::min(remaining, length);
      remaining -= consumed;
      ptr += consumed;
      length -= consumed;
      continue;
    }
    if (length < sizeof(amessage)) {
      return 0;
    }
    amessage header{};
    memcpy(&header, ptr, sizeof(amessage));
    if (!IsValidAdbHeader(header)) {
      return 0;
    }
    remaining = header.data_length;
    ptr += sizeof(amessage);
    length -= sizeof(amessage);
  }
  return remaining;
}

void UsbSession::ResetRxStateLocked() {
  rx_pending_packet_.reset();
  rx_pending_copied_ = 0;
}

void UsbSession::ParseRxPayloadLocked(std::span<const uint8_t> data, size_t max_payload,
                                      std::vector<std::unique_ptr<apacket>>* out_packets) {
  size_t offset = 0;
  while (offset < data.size()) {
    if (!rx_pending_packet_) {
      rx_pending_packet_ = std::make_unique<apacket>();
      rx_pending_copied_ = 0;
    }

    if (rx_pending_copied_ < sizeof(amessage)) {
      const size_t header_need = sizeof(amessage) - rx_pending_copied_;
      const size_t copy_len = std::min(header_need, data.size() - offset);
      memcpy(reinterpret_cast<uint8_t*>(&rx_pending_packet_->msg) + rx_pending_copied_,
             data.data() + offset, copy_len);
      rx_pending_copied_ += copy_len;
      offset += copy_len;
      if (rx_pending_copied_ < sizeof(amessage)) {
        return;
      }

      if (!IsValidAdbHeader(rx_pending_packet_->msg, max_payload)) {
        FX_LOGS(ERROR) << "Invalid ADB header received (command=" << rx_pending_packet_->msg.command
                       << ", data_length=" << rx_pending_packet_->msg.data_length
                       << ", max_payload=" << max_payload << ")";
        ResetRxStateLocked();
        return;
      }
      if (rx_pending_packet_->msg.command == A_CNXN) {
        tx_offline_ = false;
        tx_epoch_++;
      }
      rx_pending_packet_->payload.resize(rx_pending_packet_->msg.data_length);
    }

    const size_t payload_copied = rx_pending_copied_ - sizeof(amessage);
    const size_t payload_need = rx_pending_packet_->msg.data_length - payload_copied;
    if (payload_need > 0) {
      if (offset == data.size()) {
        return;
      }
      const size_t copy_len = std::min(payload_need, data.size() - offset);
      memcpy(rx_pending_packet_->payload.data() + payload_copied, data.data() + offset, copy_len);
      rx_pending_copied_ += copy_len;
      offset += copy_len;
    }

    if (rx_pending_copied_ == sizeof(amessage) + rx_pending_packet_->msg.data_length) {
      out_packets->push_back(std::move(rx_pending_packet_));
      rx_pending_copied_ = 0;
    }
  }
}

bool UsbSession::ShouldDropStaleTxLocked(std::span<const uint8_t> data) const {
  if (host_session_state_ != HostSessionState::kAwaitingNewSessionTx) {
    return false;
  }
  // After an in-place CNXN reset, the first outgoing packet for the new session answers the CNXN
  // with a valid 24-byte CNXN, AUTH, or STLS header after the full CNXN has been received. Drop
  // any earlier writes from the previous session until that handshake header arrives.
  if (rx_pending_packet_ != nullptr || data.size() != sizeof(amessage)) {
    return true;
  }
  amessage header{};
  memcpy(&header, data.data(), sizeof(amessage));
  return !IsValidAdbHeader(header) || !IsHandshakeResponseCommand(header.command);
}

bool UsbSession::HandleRxPayloadLocked(std::span<const uint8_t> received, size_t max_payload,
                                       std::vector<std::unique_ptr<apacket>>* out_packets) {
  const bool in_existing_session = host_session_state_ == HostSessionState::kActive ||
                                   host_session_state_ == HostSessionState::kAwaitingNewSessionTx ||
                                   rx_pending_packet_ != nullptr;
  if (in_existing_session && IsAdbConnectPacket(received, rx_slot_size_)) {
    const bool rx_busy = rx_pending_packet_ != nullptr || received.size() > sizeof(amessage);
    const bool tx_busy = tx_chunk_in_flight_ || tx_has_more_chunks_ ||
                         tx_remaining_payload_bytes_ > 0 ||
                         host_session_state_ == HostSessionState::kAwaitingNewSessionTx;
    if (rx_busy || tx_busy) {
      FX_LOGS(WARNING) << "Received ADB CNXN while data is in flight (rx_pending="
                       << (rx_pending_packet_ != nullptr) << ", rx_copied=" << rx_pending_copied_
                       << ", stale_rx=" << (received.size() - sizeof(amessage))
                       << ", tx_in_flight=" << (tx_chunk_in_flight_ || tx_has_more_chunks_)
                       << ", tx_remaining=" << tx_remaining_payload_bytes_
                       << ", awaiting_new_session_tx="
                       << (host_session_state_ == HostSessionState::kAwaitingNewSessionTx)
                       << "); resetting USB";
      if (inspect_) {
        inspect_->bulk_out().RecordEvent(rx_busy ? "host_reconnected: CNXN rx-busy"
                                                 : "host_reconnected: CNXN tx-busy");
      }
      lifecycle_ = Lifecycle::kReconnecting;
      tx_offline_ = true;
      tx_has_more_chunks_ = false;
      ResetRxStateLocked();
      return true;
    }
    FX_LOGS(INFO) << "Received ADB CNXN during an idle host session; resetting in place";
    if (inspect_) {
      inspect_->bulk_out().RecordEvent("host_reconnected: CNXN in-place");
    }
    host_session_state_ = HostSessionState::kAwaitingNewSessionTx;
  } else if (host_session_state_ == HostSessionState::kIdle) {
    host_session_state_ = HostSessionState::kHostDataReceived;
  }
  ParseRxPayloadLocked(received, max_payload, out_packets);
  return false;
}

bool UsbSession::SendPacket(std::span<const uint8_t> data) {
  if (data.empty()) {
    return false;
  }

  std::unique_lock<std::mutex> lock(mutex_);
  AssertMutexHeld();
  const uint32_t payload_cnt = ++payload_cnt_;
  tx_cv_.wait(lock, [this]() __TA_REQUIRES(mutex_) {
    return !tx_writer_active_ || lifecycle_ != Lifecycle::kRunning || tx_closed_;
  });
  if (lifecycle_ != Lifecycle::kRunning || tx_closed_ || !bulk_in_ep_.client().is_valid()) {
    FX_LOGS(DEBUG) << "Packet " << payload_cnt << " send aborted: session not running";
    return false;
  }

  if (tx_offline_) {
    FX_LOGS(DEBUG) << "Packet " << payload_cnt << " dropped, USB ADB offline";
    return false;
  }

  if (online_ && ShouldDropStaleTxLocked(data)) {
    if (inspect_) {
      inspect_->bulk_in().RecordEvent("dropped_stale_tx_for_new_session");
    }
    FX_LOGS(DEBUG) << "Dropping stale TX packet " << payload_cnt << " of len " << data.size()
                   << " for previous host session";
    return false;
  }
  const bool clearing_awaiting_handshake =
      online_ && host_session_state_ == HostSessionState::kAwaitingNewSessionTx;
  const uint64_t send_online_epoch = online_epoch_;
  const uint64_t send_tx_epoch = tx_epoch_;

  tx_writer_active_ = true;
  auto clear_writer = fit::defer([this] {
    AssertMutexHeld();
    tx_writer_active_ = false;
    tx_has_more_chunks_ = false;
    tx_cv_.notify_all();
  });

  size_t offset = 0;
  while (offset < data.size()) {
    if (lifecycle_ != Lifecycle::kRunning || tx_closed_ || tx_offline_ ||
        send_online_epoch != online_epoch_ || send_tx_epoch != tx_epoch_ ||
        !bulk_in_ep_.client().is_valid()) {
      FX_LOGS(DEBUG) << "Packet " << payload_cnt << " send aborted: bulk IN endpoint "
                     << (tx_offline_ ? "offline" : "reset or closed");
      return false;
    }

    std::optional<usb::FidlRequest> req = bulk_in_ep_.GetRequest();
    if (!req.has_value()) {
      FX_LOGS(WARNING) << "Packet " << payload_cnt << " send failed: no free TX request";
      return false;
    }

    const size_t chunk_len = std::min(data.size() - offset, tx_slot_size_);
    const std::span<const uint8_t> chunk = data.subspan(offset, chunk_len);
    req->reset_buffers(bulk_in_ep_.GetMapped());
    zx::result<std::vector<size_t>> copied = req->CachedCopyTo(0, chunk, bulk_in_ep_.GetMapped());
    if (copied.is_error()) {
      FX_PLOGS(WARNING, copied.status_value()) << "Failed to copy TX payload into VMO";
      bulk_in_ep_.PutRequest(std::move(*req));
      return false;
    }
    if (!(*req)->data().has_value() || (*req)->data()->empty()) {
      FX_LOGS(WARNING) << "Packet " << payload_cnt << " send failed: TX request missing data";
      bulk_in_ep_.PutRequest(std::move(*req));
      return false;
    }
    (*req)->data()->at(0).size(chunk_len);

    tx_done_ = false;
    tx_status_ = ZX_ERR_INTERNAL;
    const bool has_more_chunks = offset + chunk_len < data.size();
    const size_t next_remaining_payload_bytes =
        PayloadRemainingAfter(tx_remaining_payload_bytes_, chunk);

    fidl::OneWayStatus status = bulk_in_ep_.QueueRequest(std::move(*req));
    if (!status.ok()) {
      if (inspect_) {
        inspect_->bulk_in().AddFailedTxBytes(chunk_len);
        inspect_->UpdateTxPool(inspect_session_id_, bulk_in_ep_.GetPoolCounts());
      }
      if (send_tx_epoch == tx_epoch_) {
        tx_offline_ = true;
      }
      FX_LOGS(WARNING) << "Packet " << payload_cnt
                       << " send failed: " << status.FormatDescription();
      return false;
    }
    tx_chunk_in_flight_ = true;
    tx_has_more_chunks_ = has_more_chunks;
    tx_pending_remaining_payload_bytes_ = next_remaining_payload_bytes;
    tx_pending_clearing_awaiting_handshake_ = clearing_awaiting_handshake;
    tx_pending_online_epoch_ = send_online_epoch;
    tx_pending_tx_epoch_ = send_tx_epoch;
    if (inspect_) {
      inspect_->UpdateTxPool(inspect_session_id_, bulk_in_ep_.GetPoolCounts());
    }
    if (online_ && send_online_epoch == online_epoch_ &&
        host_session_state_ == HostSessionState::kHostDataReceived) {
      host_session_state_ = HostSessionState::kActive;
    }

    tx_cv_.wait(lock, [this]() __TA_REQUIRES(mutex_) {
      return tx_done_ || lifecycle_ != Lifecycle::kRunning || tx_closed_;
    });
    if (lifecycle_ != Lifecycle::kRunning || tx_closed_ || tx_status_ != ZX_OK) {
      const bool expected_disconnect =
          lifecycle_ != Lifecycle::kRunning || tx_closed_ || IsDisconnectStatus(tx_status_);
      if (lifecycle_ == Lifecycle::kRunning && !tx_closed_ && send_tx_epoch == tx_epoch_ &&
          IsDisconnectStatus(tx_status_)) {
        tx_offline_ = true;
      }
      if (expected_disconnect) {
        FX_PLOGS(DEBUG, tx_status_) << "Packet " << payload_cnt << " send aborted";
      } else {
        FX_PLOGS(WARNING, tx_status_) << "Packet " << payload_cnt << " send failed";
      }
      return false;
    }

    offset += chunk_len;
  }

  total_sent_ += data.size();
  FX_LOGS(DEBUG) << "sent packet " << payload_cnt << " of len " << data.size() << " total "
                 << total_sent_;
  return true;
}

void UsbSession::OnBulkInUnbound() {
  {
    std::lock_guard<std::mutex> lock(mutex_);
    tx_closed_ = true;
    tx_chunk_in_flight_ = false;
    tx_has_more_chunks_ = false;
    tx_done_ = true;
    tx_status_ = ZX_ERR_PEER_CLOSED;
  }
  tx_cv_.notify_all();
}

void UsbSession::QueueReadRequest() {
  std::lock_guard<std::mutex> lock(mutex_);
  if (lifecycle_ != Lifecycle::kRunning || !online_ || rx_halted_ ||
      !bulk_out_ep_.client().is_valid()) {
    return;
  }

  std::optional<usb::FidlRequest> req = bulk_out_ep_.GetRequest();
  if (!req.has_value()) {
    return;
  }
  req->reset_buffers(bulk_out_ep_.GetMapped());

  fidl::OneWayStatus status = bulk_out_ep_.QueueRequest(std::move(*req));
  if (!status.ok()) {
    if (inspect_) {
      inspect_->UpdateRxPool(inspect_session_id_, bulk_out_ep_.GetPoolCounts());
    }
    FX_LOGS(WARNING) << "Failed to queue bulk OUT request: " << status.FormatDescription();
    return;
  }
  if (inspect_) {
    inspect_->UpdateRxPool(inspect_session_id_, bulk_out_ep_.GetPoolCounts());
  }
  rx_in_flight_epoch_ = online_epoch_;
}

void UsbSession::RxComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
  std::shared_ptr<UsbSession> self = weak_from_this().lock();
  if (!self) {
    return;
  }

  for (auto& completion : completions) {
    const zx_status_t status = completion.status().value_or(ZX_ERR_IO);
    const size_t transfer_size = completion.transfer_size().value_or(0);

    if (status != ZX_OK) {
      Delegate* delegate_for_offline = nullptr;
      bool notify_offline = false;
      bool should_requeue = false;
      bool halted_on_repeated_errors = false;
      bool missing_request = !completion.request().has_value();
      const bool is_disconnect = IsDisconnectStatus(status);
      {
        std::lock_guard<std::mutex> lock(mutex_);
        size_t req_len = 0;
        if (completion.request().has_value()) {
          usb::FidlRequest req(std::move(*completion.request()));
          req_len = req.length();
          bulk_out_ep_.PutRequest(std::move(req));
        }
        if (inspect_) {
          if (lifecycle_ == Lifecycle::kRunning && !is_disconnect && req_len > 0) {
            inspect_->bulk_out().AddFailedRxBytes(req_len);
          }
          inspect_->UpdateRxPool(inspect_session_id_, bulk_out_ep_.GetPoolCounts());
        }
        if (lifecycle_ != Lifecycle::kRunning) {
          continue;
        }
        ResetRxStateLocked();
        if (missing_request) {
          rx_halted_ = true;
          tx_offline_ = true;
          notify_offline = true;
        } else if (is_disconnect) {
          consecutive_rx_errors_ = 0;
          if (rx_in_flight_epoch_ == online_epoch_) {
            rx_halted_ = true;
            tx_offline_ = true;
            notify_offline = true;
          }
        } else if (++consecutive_rx_errors_ >= kMaxConsecutiveRxErrors) {
          halted_on_repeated_errors = true;
          rx_halted_ = true;
          tx_offline_ = true;
          notify_offline = true;
        }
        should_requeue = online_ && !rx_halted_;
        if (notify_offline) {
          delegate_for_offline = delegate_;
        }
      }
      if (missing_request) {
        if (inspect_) {
          inspect_->bulk_out().RecordEvent("rx_halted: missing_request");
        }
        FX_PLOGS(ERROR, status) << "Bulk OUT error completion missing request; halting RX";
      } else if (halted_on_repeated_errors) {
        if (inspect_) {
          inspect_->bulk_out().RecordEvent("rx_halted: repeated_errors");
        }
        FX_PLOGS(ERROR, status) << "Bulk OUT reached " << kMaxConsecutiveRxErrors
                                << " consecutive errors; halting RX";
      } else if (notify_offline && is_disconnect) {
        if (inspect_) {
          inspect_->bulk_out().RecordEvent("usb_disconnect_observed: RxComplete");
        }
      } else if (!is_disconnect) {
        FX_PLOGS(WARNING, status) << "Bulk OUT completion failed";
      }
      if (delegate_for_offline != nullptr) {
        delegate_for_offline->OnOfflineOnDispatcher();
      }
      if (should_requeue) {
        QueueReadRequest();
      }
      continue;
    }

    Delegate* delegate_for_max_payload = nullptr;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      if (lifecycle_ != Lifecycle::kRunning || !online_) {
        if (completion.request().has_value()) {
          bulk_out_ep_.PutRequest(usb::FidlRequest(std::move(*completion.request())));
        }
        if (inspect_) {
          inspect_->UpdateRxPool(inspect_session_id_, bulk_out_ep_.GetPoolCounts());
        }
        continue;
      }
      delegate_for_max_payload = delegate_;
    }
    const size_t max_payload =
        delegate_for_max_payload != nullptr ? delegate_for_max_payload->MaxPayload() : MAX_PAYLOAD;

    std::vector<std::unique_ptr<apacket>> completed_packets;
    Delegate* delegate_for_offline = nullptr;
    async_dispatcher_t* dispatcher_for_reconnect = nullptr;
    bool should_requeue = false;
    bool trigger_reconnect = false;
    {
      std::lock_guard<std::mutex> lock(mutex_);
      std::optional<usb::FidlRequest> req;
      if (completion.request().has_value()) {
        req.emplace(std::move(*completion.request()));
      }
      auto return_req = fit::defer([this, &req]() {
        if (req.has_value()) {
          bulk_out_ep_.PutRequest(std::move(*req));
        }
        if (inspect_) {
          inspect_->UpdateRxPool(inspect_session_id_, bulk_out_ep_.GetPoolCounts());
        }
      });

      if (lifecycle_ != Lifecycle::kRunning || !online_) {
        continue;
      }
      consecutive_rx_errors_ = 0;

      if (!req.has_value()) {
        if (inspect_) {
          inspect_->bulk_out().RecordEvent("rx_halted: missing_request");
        }
        FX_LOGS(ERROR) << "Bulk OUT completion missing request; halting RX";
        ResetRxStateLocked();
        rx_halted_ = true;
        tx_offline_ = true;
        delegate_for_offline = delegate_;
        should_requeue = false;
      } else {
        should_requeue = !rx_halted_;
        if (rx_in_flight_epoch_ != online_epoch_) {
          // Discard stale completion from a prior online epoch and re-arm for the current epoch.
        } else if (transfer_size > rx_slot_size_) {
          if (inspect_) {
            inspect_->bulk_out().AddFailedRxBytes(req->length());
          }
          FX_LOGS(ERROR) << "Invalid bulk OUT completion size " << transfer_size;
          ResetRxStateLocked();
        } else if (transfer_size > 0) {
          const zx_status_t inv_status =
              req->CacheFlushInvalidate(bulk_out_ep_.GetMapped(), 0, transfer_size);
          std::optional<usb::MappedVmo> mapped = bulk_out_ep_.GetMappedRegion(req->request(), 0);
          if (inv_status != ZX_OK || !mapped.has_value() || mapped->size < transfer_size) {
            if (inspect_) {
              inspect_->bulk_out().AddFailedRxBytes(transfer_size);
            }
            FX_PLOGS(ERROR, inv_status)
                << "Failed to map or invalidate RX VMO (transfer_size=" << transfer_size
                << ", mapped=" << mapped.has_value()
                << ", mapped_size=" << (mapped.has_value() ? mapped->size : 0) << ")";
            ResetRxStateLocked();
          } else {
            if (inspect_) {
              inspect_->bulk_out().AddRxBytes(transfer_size);
            }
            const std::span<const uint8_t> received(reinterpret_cast<const uint8_t*>(mapped->addr),
                                                    transfer_size);
            if (HandleRxPayloadLocked(received, max_payload, &completed_packets)) {
              should_requeue = false;
              trigger_reconnect = true;
              dispatcher_for_reconnect = dispatcher_;
            }
          }
        } else if (host_session_state_ == HostSessionState::kIdle) {
          host_session_state_ = HostSessionState::kHostDataReceived;
        }
      }
    }

    if (delegate_for_offline != nullptr) {
      delegate_for_offline->OnOfflineOnDispatcher();
      continue;
    }

    if (trigger_reconnect) {
      tx_cv_.notify_all();
      if (dispatcher_for_reconnect != nullptr) {
        async::PostTask(dispatcher_for_reconnect, [self]() {
          Delegate* delegate = nullptr;
          {
            std::lock_guard<std::mutex> lock(self->mutex_);
            if (self->lifecycle_ != Lifecycle::kStopping) {
              delegate = self->delegate_;
            }
          }
          if (delegate != nullptr) {
            delegate->RequestReconnect(self);
          }
        });
      }
      return;
    }

    if (should_requeue) {
      QueueReadRequest();
    }
    for (std::unique_ptr<apacket>& packet : completed_packets) {
      Delegate* delegate_for_rx = nullptr;
      {
        std::lock_guard<std::mutex> lock(mutex_);
        if (lifecycle_ != Lifecycle::kRunning) {
          break;
        }
        delegate_for_rx = delegate_;
      }
      if (delegate_for_rx != nullptr) {
        delegate_for_rx->HandleReceivedPacket(std::move(packet));
      }
    }
  }
}

void UsbSession::TxComplete(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions) {
  std::shared_ptr<UsbSession> self = weak_from_this().lock();
  if (!self) {
    return;
  }

  {
    std::lock_guard<std::mutex> lock(mutex_);
    for (auto& completion : completions) {
      size_t req_len = 0;
      if (completion.request().has_value()) {
        usb::FidlRequest req(std::move(*completion.request()));
        req_len = req.length();
        bulk_in_ep_.PutRequest(std::move(req));
      }
      const zx_status_t status = completion.status().value_or(ZX_ERR_IO);
      if (inspect_) {
        if (status == ZX_OK) {
          inspect_->bulk_in().AddTxBytes(completion.transfer_size().value_or(0));
        } else if (req_len > 0) {
          inspect_->bulk_in().AddFailedTxBytes(req_len);
        }
        inspect_->UpdateTxPool(inspect_session_id_, bulk_in_ep_.GetPoolCounts());
      }
      tx_status_ = status;
      tx_done_ = true;
      tx_chunk_in_flight_ = false;
      // Commit post-transfer framing state on the dispatcher thread so an immediately following
      // RxComplete() observes the completed TX even before the writer thread wakes from `tx_cv_`.
      const bool commit_state =
          lifecycle_ == Lifecycle::kRunning && !tx_closed_ && status == ZX_OK && online_ &&
          tx_pending_online_epoch_ == online_epoch_ && tx_pending_tx_epoch_ == tx_epoch_;
      if (commit_state) {
        if (tx_pending_clearing_awaiting_handshake_ &&
            host_session_state_ == HostSessionState::kAwaitingNewSessionTx) {
          host_session_state_ = HostSessionState::kActive;
        }
        tx_remaining_payload_bytes_ = tx_pending_remaining_payload_bytes_;
      } else {
        tx_has_more_chunks_ = false;
      }
    }
  }
  tx_cv_.notify_all();
}

}  // namespace adb
