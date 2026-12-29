// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/driver/resource-vote/cpp/node-start-tracker.h>
#include <lib/zx/clock.h>
#include <zircon/status.h>

#include <format>
#include <source_location>

namespace fdf_resource_vote {
namespace {

void Log(const LogSink& log_sink, LogSeverity severity, const std::string& message,
         const std::source_location& loc = std::source_location::current()) {
  if (log_sink) {
    log_sink(severity, message);
    return;
  }
  internal::DefaultLogAt(severity, message, loc);
}

}  // namespace

class NodeStartTracker::Node : public std::enable_shared_from_this<NodeStartTracker::Node> {
 public:
  Node(NodeStartTracker* tracker, std::string key,
       fidl::ClientEnd<fuchsia_driver_framework::NodeController> controller)
      : tracker_(tracker),
        key_(std::move(key)),
        client_(std::move(controller), tracker_->dispatcher_) {}

  void Start() {
    arm_time_ = zx::clock::get_monotonic();
    if (is_arming_) {
      return;
    }
    Arm();
  }
  std::string_view key() const { return key_; }

  bool has_started() const { return has_started_; }

 private:
  void Arm() {
    is_arming_ = true;
    client_->WaitForDriver().Then(
        [weak_this = weak_from_this()](
            fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
          auto self = weak_this.lock();
          if (!self) {
            return;
          }

          if (result.is_error()) {
            if (result.error_value().is_framework_error()) {
              const fidl::Error& error = result.error_value().framework_error();
              if (error.is_dispatcher_shutdown()) {
                Log(self->tracker_->log_sink_, LogSeverity::kDebug,
                    std::format("WaitForDriver canceled for {}: {}", self->key_,
                                error.FormatDescription()));
                self->is_arming_ = false;
                return;
              }
              if (error.status() == ZX_ERR_PEER_CLOSED) {
                Log(self->tracker_->log_sink_, LogSeverity::kWarning,
                    std::format("NodeController closed for {}", self->key_));
              } else {
                Log(self->tracker_->log_sink_, LogSeverity::kWarning,
                    std::format("WaitForDriver framework error for {}: {}", self->key_,
                                error.FormatDescription()));
              }
            } else {
              zx_status_t status = result.error_value().domain_error();
              if (status == ZX_ERR_CANCELED) {
                Log(self->tracker_->log_sink_, LogSeverity::kDebug,
                    std::format("WaitForDriver canceled for {}", self->key_));
              } else {
                Log(self->tracker_->log_sink_, LogSeverity::kWarning,
                    std::format("WaitForDriver error for {}: {}", self->key_,
                                zx_status_get_string(status)));
              }
            }
            self->is_arming_ = false;
            self->has_started_ = true;
            NodeStartTracker* tracker = self->tracker_;
            self.reset();
            tracker->CheckAllNodesStarted();
            return;
          }

          self->is_arming_ = false;
          self->has_started_ = true;
          NodeStartTracker* tracker = self->tracker_;
          std::string key = self->key_;
          zx::time_monotonic arm_time = self->arm_time_;
          self.reset();

          switch (result.value().Which()) {
            case fuchsia_driver_framework::DriverResult::Tag::kDriverStartedNodeToken:
              if (tracker->on_node_started_) {
                tracker->on_node_started_(key, arm_time);
              }
              break;
            case fuchsia_driver_framework::DriverResult::Tag::kMatchError: {
              zx_status_t status = result.value().match_error().value();
              if (status == ZX_ERR_NOT_FOUND) {
                Log(tracker->log_sink_, LogSeverity::kInfo,
                    std::format("Node {} did not match a driver/composite.", key));
              } else {
                Log(tracker->log_sink_, LogSeverity::kWarning,
                    std::format("WaitForDriver returned match_error for {}: {}", key,
                                zx_status_get_string(status)));
              }
              break;
            }
            case fuchsia_driver_framework::DriverResult::Tag::kStartError:
              Log(tracker->log_sink_, LogSeverity::kWarning,
                  std::format("WaitForDriver returned start_error for {}: {}", key,
                              zx_status_get_string(result.value().start_error().value())));
              break;
            default:
              Log(tracker->log_sink_, LogSeverity::kWarning,
                  std::format("WaitForDriver returned unknown DriverResult tag for {}: {}", key,
                              static_cast<uint64_t>(result.value().Which())));
              break;
          }

          if (!weak_this.expired()) {
            tracker->CheckAllNodesStarted();
          }
        });
  }

  NodeStartTracker* tracker_;
  std::string key_;
  fidl::Client<fuchsia_driver_framework::NodeController> client_;
  bool has_started_ = false;
  zx::time_monotonic arm_time_;
  bool is_arming_ = false;
};

NodeStartTracker::NodeStartTracker(async_dispatcher_t* dispatcher, OnNodeStarted on_node_started,
                                   OnAllNodesStarted on_all_nodes_started)
    : dispatcher_(dispatcher),
      on_node_started_(std::move(on_node_started)),
      on_all_nodes_started_(std::move(on_all_nodes_started)) {}

void NodeStartTracker::AddNode(
    std::string key, fidl::ClientEnd<fuchsia_driver_framework::NodeController> controller) {
  auto node = std::make_shared<Node>(this, std::move(key), std::move(controller));
  nodes_.push_back(node);
  node->Start();
}

void NodeStartTracker::ReArm(std::string_view key) {
  for (auto& node : nodes_) {
    if (node->key() == key) {
      node->Start();
      break;
    }
  }
}

void NodeStartTracker::ForceTrigger(std::string_view key, zx::time_monotonic arm_time) {
  if (on_node_started_) {
    on_node_started_(std::string(key), arm_time);
  }
}

void NodeStartTracker::CheckAllNodesStarted() {
  if (all_nodes_started_fired_) {
    return;
  }
  for (const auto& node : nodes_) {
    if (!node->has_started()) {
      return;
    }
  }
  all_nodes_started_fired_ = true;
  if (on_all_nodes_started_) {
    on_all_nodes_started_();
  }
}

NodeStartTracker::~NodeStartTracker() = default;

}  // namespace fdf_resource_vote
