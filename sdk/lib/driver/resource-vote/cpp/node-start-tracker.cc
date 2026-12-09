// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/resource-vote/cpp/node-start-tracker.h>
#include <lib/zx/clock.h>

namespace fdf_resource_vote {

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
              if (result.error_value().framework_error().status() == ZX_ERR_PEER_CLOSED) {
                fdf::warn("NodeController closed for {}", self->key_);
              } else {
                fdf::warn("WaitForDriver framework error for {}: {}", self->key_,
                          result.error_value().framework_error().FormatDescription());
              }
            } else {
              fdf::warn("WaitForDriver error for {}: {}", self->key_,
                        static_cast<int32_t>(result.error_value().domain_error()));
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
            case fuchsia_driver_framework::DriverResult::Tag::kMatchError:
              fdf::warn("WaitForDriver returned match_error for {}: {}", key,
                        static_cast<int32_t>(result.value().match_error().value()));
              break;
            case fuchsia_driver_framework::DriverResult::Tag::kStartError:
              fdf::warn("WaitForDriver returned start_error for {}: {}", key,
                        static_cast<int32_t>(result.value().start_error().value()));
              break;
            default:
              fdf::warn("WaitForDriver returned unknown DriverResult tag for {}: {}", key,
                        static_cast<uint64_t>(result.value().Which()));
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
