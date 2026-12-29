// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "status_watcher.h"

#include <zircon/status.h>

#include "log.h"

namespace network::internal {

namespace {

template <typename Completer>
void ReplyWithStatus(Completer&& completer, netdev::wire::StatusFlags flags, uint32_t mtu,
                     zx::eventpair wake_lease) {
  fidl::Arena arena;
  completer.Reply(netdev::wire::PortStatus::Builder(arena).flags(flags).mtu(mtu).Build(),
                  std::move(wake_lease));
}

}  // namespace

StatusWatcher::StatusWatcher(uint32_t max_queue) : max_queue_(max_queue) {
  if (max_queue_ == 0) {
    max_queue_ = 1;
  } else if (max_queue_ > netdev::wire::kMaxStatusBuffer) {
    max_queue_ = netdev::wire::kMaxStatusBuffer;
  }
}

zx_status_t StatusWatcher::Bind(async_dispatcher_t* dispatcher,
                                fidl::ServerEnd<netdev::StatusWatcher> channel,
                                fit::callback<void(StatusWatcher*)> closed_callback) {
  fbl::AutoLock lock(&lock_);
  ZX_DEBUG_ASSERT(!binding_.has_value());
  closed_cb_ = std::move(closed_callback);
  binding_ =
      fidl::BindServer(dispatcher, std::move(channel), this,
                       [](StatusWatcher* closed, fidl::UnbindInfo info,
                          fidl::ServerEnd<fuchsia_hardware_network::StatusWatcher> /*unused*/) {
                         LOGF_TRACE("watcher closed: %s", info.FormatDescription().c_str());
                         fit::callback<void(StatusWatcher*)> closed_cb;
                         {
                           fbl::AutoLock lock(&closed->lock_);
                           closed->binding_.reset();
                           closed->queue_ = {};
                           if (closed->pending_txn_.has_value()) {
                             closed->pending_txn_->Close(ZX_ERR_CANCELED);
                             closed->pending_txn_.reset();
                           }
                           closed_cb = std::move(closed->closed_cb_);
                         }
                         if (closed_cb) {
                           closed_cb(closed);
                         }
                       });
  return ZX_OK;
}

void StatusWatcher::Unbind() {
  fbl::AutoLock lock(&lock_);
  queue_ = {};
  if (pending_txn_.has_value()) {
    pending_txn_->Close(ZX_ERR_CANCELED);
    pending_txn_.reset();
  }

  if (binding_.has_value()) {
    binding_->Unbind();
    binding_.reset();
  }
}

StatusWatcher::~StatusWatcher() {
  ZX_ASSERT_MSG(!pending_txn_.has_value(),
                "tried to destroy StatusWatcher with a pending transaction");
  ZX_ASSERT_MSG(!binding_.has_value(), "tried to destroy StatusWatcher without unbinding");
}

void StatusWatcher::WatchStatus(WatchStatusCompleter::Sync& completer) {
  fbl::AutoLock lock(&lock_);
  if (queue_.empty()) {
    if (pending_txn_.has_value()) {
      if (last_observed_.has_value()) {
        // Complete the last pending transaction with the old value and retain the new completer as
        // an async transaction.
        ReplyWithStatus(std::exchange(pending_txn_, completer.ToAsync()).value(),
                        last_observed_->flags, last_observed_->mtu, zx::eventpair{});
      } else {
        // If we already have a pending transaction that hasn't been resolved and we don't have a
        // last observed value to give to it (meaning whoever created `StatusWatcher` scheduled it
        // without ever pushing any status information), we have no choice but to close the newer
        // completer.
        completer.Close(ZX_ERR_BAD_STATE);
      }
    } else {
      pending_txn_ = completer.ToAsync();
    }
  } else {
    QueuedStatus front = std::move(queue_.front());
    queue_.pop();
    last_observed_ = front.status;
    ReplyWithStatus(completer, last_observed_->flags, last_observed_->mtu,
                    std::move(front.wake_lease));
  }
}

void StatusWatcher::PushStatus(const fuchsia_hardware_network::wire::PortStatus& status,
                               zx::eventpair wake_lease) {
  fbl::AutoLock lock(&lock_);
  std::optional<PortStatus> tail;
  if (queue_.empty()) {
    tail = last_observed_;
  } else {
    tail = queue_.back().status;
  }
  if (tail.has_value() && tail.value() == status) {
    // If an identical status is still queued unread, keep the most recent valid wake lease so it
    // isn't lost (e.g., if an initial status pushed by GetStatusWatcher() raced with
    // PortStatusChanged()).
    if (!queue_.empty() && wake_lease.is_valid()) {
      queue_.back().wake_lease = std::move(wake_lease);
    }
    // ignore if no change is observed
    return;
  }

  if (pending_txn_.has_value() && queue_.empty()) {
    ReplyWithStatus(std::exchange(pending_txn_, std::nullopt).value(), status.flags(), status.mtu(),
                    std::move(wake_lease));
    last_observed_ = PortStatus(status);
  } else {
    queue_.emplace(PortStatus(status), std::move(wake_lease));
    // limit the queue to max_queue_
    if (queue_.size() > max_queue_) {
      queue_.pop();
    }
  }
}

}  // namespace network::internal
