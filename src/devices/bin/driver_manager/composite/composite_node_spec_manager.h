// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BIN_DRIVER_MANAGER_COMPOSITE_COMPOSITE_NODE_SPEC_MANAGER_H_
#define SRC_DEVICES_BIN_DRIVER_MANAGER_COMPOSITE_COMPOSITE_NODE_SPEC_MANAGER_H_

#include <fidl/fuchsia.driver.framework/cpp/wire.h>
#include <lib/inspect/cpp/inspector.h>
#include <lib/stdcompat/span.h>
#include <lib/zx/result.h>

#include <optional>
#include <unordered_map>
#include <unordered_set>

#include "src/devices/bin/driver_manager/composite/composite_manager_bridge.h"

namespace driver_manager {
class Resource;
struct CompositeNodeAndDriver {
  fuchsia_driver_framework::wire::CompositeDriverInfo driver;
  NodeWkPtr node;
};

struct BindSpecResult {
  fidl::VectorView<fuchsia_driver_framework::wire::CompositeParent> bound_composite_parents;
  std::vector<CompositeNodeAndDriver> completed_node_and_drivers;
};

// This class is responsible for managing composite node specs. It keeps track of the specs
// and their matching composite driver and nodes. CompositeNodeSpecManager is owned by a
// CompositeManagerBridge and must be outlived by it.
class CompositeNodeSpecManager {
 public:
  using CompositeNodeSpecMap = std::unordered_map<std::string, std::unique_ptr<CompositeNodeSpec>>;

  explicit CompositeNodeSpecManager(CompositeManagerBridge* bridge);

  // Matches a composite node spec against drivers in the driver index and stores it in |specs_|.
  // If matched to a driver, notifies CompositeManagerBridge to attempt binding unbound resources
  // for the spec's parent specs.
  //
  // If a spec with the same name already exists and has an identical definition, succeeds as a
  // no-op while preserving the existing spec and its bound parents. If an existing spec with the
  // same name has a different definition, returns kAlreadyExists.
  void AddSpec(
      fuchsia_driver_framework::wire::CompositeNodeSpec fidl_spec,
      std::unique_ptr<CompositeNodeSpec> spec,
      fit::callback<void(fit::result<fuchsia_driver_framework::CompositeNodeSpecError>)> callback);

  // Binds the resource to the spec parents it was matched to. If |enable_multibind| is false,
  // CompositeNodeSpecManager will only bind the resource to the first unbound parent. Depending
  // on the implementation, completed_node_and_drivers will return an empty vector or a list of
  // completed CompositeNodeAndDrivers.
  zx::result<BindSpecResult> BindParentSpec(
      fidl::AnyArena& arena,
      fidl::VectorView<fuchsia_driver_framework::wire::CompositeParent> composite_parents,
      const ResourceWkPtr& resource, bool enable_multibind = false);

  void Rebind(std::string spec_name, std::optional<std::string> restart_driver_url_suffix,
              fit::callback<void(zx::result<>)> rebind_spec_completer);

  std::vector<fuchsia_driver_development::wire::CompositeNodeInfo> GetCompositeInfo(
      fidl::AnyArena& arena) const;

  std::vector<fuchsia_driver_framework::wire::CompositeInfo> GetCompositeSpecsInfo(
      fidl::AnyArena& arena, std::optional<std::string_view> name_filter = std::nullopt) const;

  fidl::VectorView<fuchsia_driver_framework::wire::CompositeParent> MatchParentSpecs(
      fidl::AnyArena& arena,
      cpp20::span<const fuchsia_driver_framework::NodeProperty2> node_properties) const;

  void MatchUnmatchedSpecs(fit::callback<void()> complete_callback);

  void RebindCompositesWithDriver(std::string driver_url,
                                  fit::callback<void(size_t)> complete_callback);

  void RecordInspect(inspect::Inspector& inspector) const;

  // Exposed for testing only.
  const CompositeNodeSpecMap& specs() const { return specs_; }

 private:
  std::optional<fit::result<fuchsia_driver_framework::CompositeNodeSpecError>> CheckExistingSpec(
      const CompositeNodeSpec& spec) const;

  void OnRequestRebindComplete(
      std::string spec_name,
      std::optional<fuchsia_driver_framework::CompositeDriverMatch> matched_driver,
      fit::callback<void(zx::result<>)> rebind_spec_completer);

  bool IsSpecRebinding(const std::string& spec_name) const {
    return rebinding_spec_counts_.contains(spec_name);
  }
  void DecrementRebindingSpec(const std::string& spec_name);

  // Contains all composite node specs. This maps the name to a CompositeNodeSpec object.
  CompositeNodeSpecMap specs_;
  // Tracks specs currently undergoing Rebind (MatchCompositeNodeSpec through Remove completion)
  // so MatchUnmatchedSpecs / RebindCompositesWithDriver do not re-match them while
  // CompositeNodeSpec::Remove has temporarily cleared matched_driver_.
  std::unordered_map<std::string, size_t> rebinding_spec_counts_;

  // The owner of CompositeNodeSpecManager. CompositeManagerBridge must outlive
  // CompositeNodeSpecManager.
  CompositeManagerBridge* bridge_;
};

}  // namespace driver_manager

#endif  // SRC_DEVICES_BIN_DRIVER_MANAGER_COMPOSITE_COMPOSITE_NODE_SPEC_MANAGER_H_
