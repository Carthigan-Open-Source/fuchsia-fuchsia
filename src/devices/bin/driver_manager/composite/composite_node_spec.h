// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BIN_DRIVER_MANAGER_COMPOSITE_COMPOSITE_NODE_SPEC_H_
#define SRC_DEVICES_BIN_DRIVER_MANAGER_COMPOSITE_COMPOSITE_NODE_SPEC_H_

#include <fidl/fuchsia.driver.development/cpp/wire.h>
#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <lib/inspect/cpp/inspector.h>
#include <lib/stdcompat/span.h>

#include <unordered_map>

#include "src/devices/bin/driver_manager/composite/parent_set_collector.h"
#include "src/devices/bin/driver_manager/resource.h"

namespace driver_manager {
class Node;
class Resource;

using NodeWkPtr = std::weak_ptr<Node>;
using RemoveCompositeNodeCallback = fit::callback<void(zx::result<>)>;

struct CompositeNodeSpecCreateInfo {
  std::string name;
  std::vector<fuchsia_driver_framework::ParentSpec2> parents;
  std::string driver_host_name_for_colocation;
};

// This partially abstract class represents a composite node spec and is responsible for managing
// its state and composite node. The CompositeNodeSpec class will manage the state of its bound
// nodes while its subclasses manage the composite node under the spec.
class CompositeNodeSpec {
 public:
  explicit CompositeNodeSpec(CompositeNodeSpecCreateInfo create_info,
                             async_dispatcher_t* dispatcher, NodeManager* node_manager);

  virtual ~CompositeNodeSpec() = default;

  // Called when CompositeNodeManager receives a MatchedNodeRepresentation.
  // Return ZX_ERR_ALREADY_BOUND if it's already bound. If the composite is complete, return
  // a pointer to the new node. Otherwise, return a std::nullopt. The lifetime of this
  // node object is managed by the parent nodes. Virtual for testing.
  virtual zx::result<std::optional<NodeWkPtr>> BindParent(
      fuchsia_driver_framework::wire::CompositeParent composite_parent,
      const ResourceWkPtr& resource);

  std::vector<uint32_t> MatchParentSpecs(
      const std::unordered_map<std::string_view,
                               const fuchsia_driver_framework::NodePropertyValue*>& prop_map) const;

  virtual fuchsia_driver_development::wire::CompositeNodeInfo GetCompositeInfo(
      fidl::AnyArena& arena) const;

  fuchsia_driver_framework::CompositeInfo GetCompositeSpecInfo() const;

  // Same as GetCompositeSpecInfo, but with empty ParentSpec2 placeholders so callers that only
  // need the spec name, parent count, and matched driver avoid copying bind rules and properties.
  fuchsia_driver_framework::CompositeInfo GetStrippedCompositeSpecInfo() const;

  void RecordInspect(inspect::Node& spec_inspect_node) const;

  // Remove the underlying composite node and unmatch all of its parents. Called for
  // rebind. Virtual for testing.
  virtual void Remove(RemoveCompositeNodeCallback callback);

  const std::vector<fuchsia_driver_framework::ParentSpec2>& parent_specs() const {
    return parent_specs_;
  }

  const std::optional<fuchsia_driver_framework::CompositeDriverMatch>& matched_driver() const {
    return matched_driver_;
  }

  std::optional<std::string_view> MatchedDriverUrl() const;

  const std::string& name() const { return name_; }
  const std::string& driver_host_name_for_colocation() const {
    return driver_host_name_for_colocation_;
  }

  bool HasSameDefinition(const CompositeNodeSpec& other) const {
    return name_ == other.name_ &&
           driver_host_name_for_colocation_ == other.driver_host_name_for_colocation_ &&
           parent_specs_ == other.parent_specs_;
  }

  std::optional<NodeWkPtr> completed_composite_node() const {
    return parent_set_collector_.completed_composite_node();
  }
  std::shared_ptr<Node> TryAssemblePending() {
    if (!parent_set_collector_.pending_assembly()) {
      return nullptr;
    }
    return parent_set_collector_.TryToAssemble(name_, node_manager_, dispatcher_).value_or(nullptr);
  }

  void SetMatchedDriver(
      std::optional<fuchsia_driver_framework::CompositeDriverMatch> matched_driver);

  // Exposed for testing.
  virtual const std::vector<std::optional<ResourceWkPtr>>& GetParentResources() const {
    return parent_set_collector_.parents();
  }

  virtual std::vector<std::optional<NodeWkPtr>> GetParentNodes() const {
    std::vector<std::optional<NodeWkPtr>> parent_nodes;
    parent_nodes.reserve(parent_set_collector_.parents().size());
    for (const auto& parent_resource : parent_set_collector_.parents()) {
      if (parent_resource == std::nullopt) {
        parent_nodes.push_back(std::nullopt);
      } else if (auto resource = parent_resource->lock()) {
        parent_nodes.push_back(resource->owner());
      } else {
        parent_nodes.push_back(std::nullopt);
      }
    }
    return parent_nodes;
  }

 private:
  std::string name_;
  std::string driver_host_name_for_colocation_;

  ParentSetCollector parent_set_collector_;

  async_dispatcher_t* const dispatcher_;
  NodeManager* node_manager_;

  std::vector<fuchsia_driver_framework::ParentSpec2> parent_specs_;

  std::optional<fuchsia_driver_framework::CompositeDriverMatch> matched_driver_ = std::nullopt;
};

bool MatchParentSpecWithPropertyMap(
    const std::unordered_map<std::string_view, const fuchsia_driver_framework::NodePropertyValue*>&
        prop_map,
    const fuchsia_driver_framework::ParentSpec2& parent_spec);

std::optional<
    std::unordered_map<std::string_view, const fuchsia_driver_framework::NodePropertyValue*>>
BuildNodePropertyMap(cpp20::span<const fuchsia_driver_framework::NodeProperty2> props);

}  // namespace driver_manager

#endif  // SRC_DEVICES_BIN_DRIVER_MANAGER_COMPOSITE_COMPOSITE_NODE_SPEC_H_
