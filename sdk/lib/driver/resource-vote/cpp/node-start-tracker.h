// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_DRIVER_RESOURCE_VOTE_CPP_NODE_START_TRACKER_H_
#define LIB_DRIVER_RESOURCE_VOTE_CPP_NODE_START_TRACKER_H_

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/driver/resource-vote/cpp/vote-set.h>
#include <lib/fit/function.h>
#include <lib/zx/time.h>

#include <memory>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

namespace fdf_resource_vote {

// Arms `fuchsia.driver.framework/NodeController.WaitForDriver` on each registered consumer
// child node, re-arms when `ReArm()` is called to observe subsequent rebinds, and invokes
// callbacks.
class NodeStartTracker {
 public:
  using OnNodeStarted = fit::function<void(const std::string& key, zx::time_monotonic arm_time)>;
  using OnAllNodesStarted = fit::function<void()>;

  ~NodeStartTracker();
  NodeStartTracker(async_dispatcher_t* dispatcher, OnNodeStarted on_node_started,
                   OnAllNodesStarted on_all_nodes_started);

  NodeStartTracker(const NodeStartTracker&) = delete;
  NodeStartTracker& operator=(const NodeStartTracker&) = delete;
  NodeStartTracker(NodeStartTracker&&) = delete;
  NodeStartTracker& operator=(NodeStartTracker&&) = delete;

  void AddNode(std::string key,
               fidl::ClientEnd<fuchsia_driver_framework::NodeController> controller);
  void ReArm(std::string_view key);

  // Forces the `on_node_started` callback for tests where the proxy has closed.
  void ForceTrigger(std::string_view key, zx::time_monotonic arm_time);

  // Replaces the log sink. Intended for tests.
  void SetLogSinkForTesting(LogSink sink) { log_sink_ = std::move(sink); }

 private:
  class Node;

  async_dispatcher_t* dispatcher_;
  OnNodeStarted on_node_started_;
  OnAllNodesStarted on_all_nodes_started_;
  LogSink log_sink_;

  std::vector<std::shared_ptr<Node>> nodes_;
  bool all_nodes_started_fired_ = false;

  void CheckAllNodesStarted();
};

}  // namespace fdf_resource_vote

#endif  // LIB_DRIVER_RESOURCE_VOTE_CPP_NODE_START_TRACKER_H_
