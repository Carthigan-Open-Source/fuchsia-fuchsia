// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/bootup_tracker.h"

#include <lib/async/cpp/time.h>

#include <algorithm>
#include <unordered_set>

#include "src/devices/bin/driver_manager/bind/bind_manager.h"
#include "src/devices/bin/driver_manager/driver_host.h"
#include "src/devices/bin/driver_manager/node.h"
#include "src/devices/lib/log/log.h"

namespace driver_manager {

namespace {

#if defined(__riscv)
// Under RISC-V TCG emulation, timeouts can take longer.
constexpr int64_t kTimeoutMultiplier = 5;
#else
constexpr int64_t kTimeoutMultiplier = 1;
#endif

zx::duration kBootupTimeoutDuration = zx::sec(2) * kTimeoutMultiplier;
zx::duration kLastUpdatedTimeoutDuration = zx::sec(20) * kTimeoutMultiplier;
zx::duration kMaxTimeoutDuration = zx::sec(60) * kTimeoutMultiplier;

// Returns whether `a` and `b` refer to the same node (or are both empty).
bool IsSameNode(const std::weak_ptr<Node>& a, const std::weak_ptr<Node>& b) {
  return !a.owner_before(b) && !b.owner_before(a);
}

}  // namespace

void BootupTracker::Start() {
  current_timeout_ = kBootupTimeoutDuration;
  UpdateTrackerAndResetTimer();
}

void BootupTracker::WaitForBootup(fit::callback<void()> callback) {
  if (bootup_done_) {
    callback();
  } else {
    callbacks_.push_back(std::move(callback));
  }
}

void BootupTracker::NotifyNewStartRequest(std::string node_moniker, std::string driver_url,
                                          std::weak_ptr<Node> node) {
  auto [begin, end] = outstanding_start_requests_.equal_range(node_moniker);
  if (begin != end) {
    fdf_log::warn("Bootup tracker received conflicting start requests for node {}", node_moniker);
  }
  // A node only has one outstanding start request at a time, so a new request from the same node
  // replaces its previous one. Requests from different nodes with colliding monikers are tracked
  // separately, and each is cleared only by its own node's completion.
  auto itr = std::find_if(
      begin, end, [&node](const auto& entry) { return IsSameNode(entry.second.node, node); });
  if (itr != end) {
    itr->second.driver_url = std::move(driver_url);
  } else {
    outstanding_start_requests_.emplace(std::move(node_moniker),
                                        StartRequest{
                                            .driver_url = std::move(driver_url),
                                            .node = std::move(node),
                                        });
  }
  UpdateTrackerAndResetTimer();
}

void BootupTracker::NotifyStartComplete(std::string node_moniker, std::weak_ptr<Node> node) {
  auto [begin, end] = outstanding_start_requests_.equal_range(node_moniker);
  auto itr = std::find_if(
      begin, end, [&node](const auto& entry) { return IsSameNode(entry.second.node, node); });
  if (itr != end) {
    outstanding_start_requests_.erase(itr);
  } else {
    fdf_log::info("Bootup tracker notified for an unknown start request for {}", node_moniker);
  }
  UpdateTrackerAndResetTimer();
}

void BootupTracker::NotifyBindingChanged() { UpdateTrackerAndResetTimer(); }

void BootupTracker::BootupDoneForTesting() {
  for (auto& callback : callbacks_) {
    callback();
  }
  callbacks_.clear();
  bootup_done_ = true;
}

bool BootupTracker::BootupComplete() const { return bootup_done_; }

void BootupTracker::CheckBootupDone() {
  // A node can be destroyed after its start was requested but before its start completes (for
  // example, while its component is still being created), in which case it never reports the
  // completion. Drop such requests so that they cannot hold up bootup forever. Requests that were
  // made without a node are kept.
  std::erase_if(outstanding_start_requests_, [](const auto& entry) {
    const std::weak_ptr<Node>& node = entry.second.node;
    return !IsSameNode(node, std::weak_ptr<Node>()) && node.expired();
  });

  if (IsUpdateDeadlineExceeded() &&
      (!outstanding_start_requests_.empty() || bind_manager_->HasOngoingBind())) {
    fdf_log::warn("Deadline exceeded in the bootup tracker with:");
    fdf_log::warn("    {} unfinished start requests:", outstanding_start_requests_.size());
    std::unordered_set<const DriverHost*> driver_hosts;
    for (const auto& [moniker, request] : outstanding_start_requests_) {
      fdf_log::warn("         - {} - {}", moniker, request.driver_url);
      if (auto node = request.node.lock()) {
        if (auto host = node->driver_host()) {
          if (driver_hosts.find(host) == driver_hosts.end()) {
            host->TriggerStackTrace();
            driver_hosts.insert(host);
          }
        }
      }
    }
    if (bind_manager_->HasOngoingBind()) {
      fdf_log::warn("    a hanging bind process in the bind manager");
    }

    current_timeout_ *= 2;
    if (current_timeout_ > kMaxTimeoutDuration) {
      current_timeout_ = kMaxTimeoutDuration;
    }
  }

  if (!outstanding_start_requests_.empty() || bind_manager_->HasOngoingBind()) {
    ResetBootupTimer();
    return;
  }

  // LINT.IfChange
  fdf_log::info("Bootup completed.");
  // LINT.ThenChange(//tools/testing/testrunner/tester.go)

  for (auto& callback : callbacks_) {
    callback();
  }
  callbacks_.clear();
  bootup_done_ = true;
}

void BootupTracker::UpdateTrackerAndResetTimer() {
  last_update_timestamp_ = async::Now(dispatcher_);
  current_timeout_ = kBootupTimeoutDuration;
  ResetBootupTimer();
}

void BootupTracker::OnBootupTimeout() {
  bootup_timeout_ = true;
  CheckBootupDone();
}

bool BootupTracker::IsUpdateDeadlineExceeded() const {
  auto time_delta = async::Now(dispatcher_) - last_update_timestamp_;
  return time_delta >= kLastUpdatedTimeoutDuration;
}

void BootupTracker::ResetBootupTimer() {
  if (bootup_done_) {
    return;
  }
  if (bootup_timeout_task_.is_pending()) {
    bootup_timeout_task_.Cancel();
  }
  bootup_timeout_task_.PostDelayed(dispatcher_, current_timeout_);
}

}  // namespace driver_manager
