// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BIN_DRIVER_MANAGER_COMPOSITE_COMPOSITE_MANAGER_BRIDGE_H_
#define SRC_DEVICES_BIN_DRIVER_MANAGER_COMPOSITE_COMPOSITE_MANAGER_BRIDGE_H_

#include <lib/stdcompat/span.h>

#include <string_view>

#include "src/devices/bin/driver_manager/composite/composite_node_spec.h"

namespace driver_manager {
using MatchCompositeSpecCallback =
    fit::callback<void(zx::result<std::optional<fuchsia_driver_framework::CompositeDriverMatch>>)>;

// Bridge class for the driver manager to handle the composite nodes.
class CompositeManagerBridge {
 public:
  virtual ~CompositeManagerBridge() = default;

  // Match and bind all unbound nodes. Called by the CompositeNodeManager
  // after a composite node spec is matched to a composite driver.
  virtual void BindNodesForCompositeNodeSpec() = 0;

  virtual void BindNodesForCompositeNodeSpec(
      cpp20::span<const fuchsia_driver_framework::ParentSpec2> parent_specs) {
    BindNodesForCompositeNodeSpec();
  }

  virtual void PreCreateColocatedDriverHost(std::string_view driver_host_name) {}

  virtual void MatchCompositeNodeSpec(
      std::string name, cpp20::span<const fuchsia_driver_framework::ParentSpec2> parents,
      std::optional<std::string> driver_url_suffix, MatchCompositeSpecCallback callback) = 0;
};
}  // namespace driver_manager

#endif  // SRC_DEVICES_BIN_DRIVER_MANAGER_COMPOSITE_COMPOSITE_MANAGER_BRIDGE_H_
