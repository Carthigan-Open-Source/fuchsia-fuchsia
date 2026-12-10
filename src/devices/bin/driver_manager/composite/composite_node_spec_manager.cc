// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/composite/composite_node_spec_manager.h"

#include <algorithm>
#include <memory>
#include <unordered_set>
#include <utility>

#include "src/devices/bin/driver_manager/composite/composite_node_spec.h"
#include "src/devices/bin/driver_manager/resource.h"
#include "src/devices/lib/log/log.h"

namespace driver_manager {
namespace fdd = fuchsia_driver_development;
namespace fdfw = fuchsia_driver_framework;

namespace {

bool IsSpecNameValid(std::string_view name) {
  return std::ranges::all_of(name, [](unsigned char c) {
    return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '-' ||
           c == '_';
  });
}

bool IsValidPropertyValueTag(fdfw::NodePropertyValue::Tag tag) {
  switch (tag) {
    case fdfw::NodePropertyValue::Tag::kIntValue:
    case fdfw::NodePropertyValue::Tag::kStringValue:
    case fdfw::NodePropertyValue::Tag::kBoolValue:
    case fdfw::NodePropertyValue::Tag::kEnumValue:
      return true;
    default:
      return false;
  }
}

bool ValidateBindRules(cpp20::span<const fdfw::ParentSpec2> parents) {
  for (const auto& parent : parents) {
    if (parent.bind_rules().empty()) {
      fdf_log::error("Parent spec bind rules cannot be empty.");
      return false;
    }
    std::unordered_set<std::string_view> seen_keys;
    for (const auto& rule : parent.bind_rules()) {
      if (!seen_keys.insert(rule.key()).second) {
        fdf_log::error("Duplicate bind rule key '{}' in parent spec.", rule.key());
        return false;
      }
      if (rule.condition() != fdfw::Condition::kAccept &&
          rule.condition() != fdfw::Condition::kReject) {
        fdf_log::error("Invalid bind rule condition in parent spec for key '{}'.", rule.key());
        return false;
      }
      if (rule.values().empty()) {
        fdf_log::error("Bind rule '{}' values cannot be empty.", rule.key());
        return false;
      }
      const auto expected_tag = rule.values()[0].Which();
      if (!IsValidPropertyValueTag(expected_tag)) {
        fdf_log::error("Invalid bind rule value type for key '{}'.", rule.key());
        return false;
      }
      for (const auto& val : rule.values()) {
        if (val.Which() != expected_tag) {
          fdf_log::error("Bind rule '{}' values must all have the same type.", rule.key());
          return false;
        }
      }
    }
  }
  return true;
}

}  // namespace

CompositeNodeSpecManager::CompositeNodeSpecManager(CompositeManagerBridge* bridge)
    : bridge_(bridge) {}

std::optional<fit::result<fdfw::CompositeNodeSpecError>>
CompositeNodeSpecManager::CheckExistingSpec(const CompositeNodeSpec& spec) const {
  auto it = specs_.find(spec.name());
  if (it == specs_.end()) {
    return std::nullopt;
  }
  if (it->second->HasSameDefinition(spec)) {
    fdf_log::info("Composite node spec '{}' already exists with the same definition", spec.name());
    return fit::ok();
  }
  fdf_log::error("Duplicate composite node spec {} with different definition", spec.name());
  return fit::error(fdfw::CompositeNodeSpecError::kAlreadyExists);
}

void CompositeNodeSpecManager::AddSpec(
    fuchsia_driver_framework::wire::CompositeNodeSpec fidl_spec,
    std::unique_ptr<CompositeNodeSpec> spec,
    fit::callback<void(fit::result<fdfw::CompositeNodeSpecError>)> callback) {
  ZX_ASSERT(spec);
  ZX_ASSERT(fidl_spec.has_name() && fidl_spec.has_parents2() && !fidl_spec.parents2().empty());
  ZX_ASSERT(spec->name() == fidl_spec.name().get());

  auto name = std::string(fidl_spec.name().get());
  if (name.empty()) {
    fdf_log::error("Composite node spec name cannot be empty.");
    return callback(fit::error(fdfw::CompositeNodeSpecError::kMissingArgs));
  }

  if (auto existing = CheckExistingSpec(*spec); existing.has_value()) {
    callback(*existing);
    return;
  }

  if (!IsSpecNameValid(name)) {
    fdf_log::error("Invalid spec name '{}'. Name can only contain [A-Za-z0-9-_] characters.", name);
    return callback(fit::error(fdfw::CompositeNodeSpecError::kDriverIndexFailure));
  }

  if (!ValidateBindRules(spec->parent_specs())) {
    return callback(fit::error(fdfw::CompositeNodeSpecError::kDriverIndexFailure));
  }

  auto* spec_ptr = spec.get();
  MatchCompositeSpecCallback index_callback =
      [this, spec_impl = std::move(spec), callback = std::move(callback),
       name](zx::result<std::optional<fdfw::CompositeDriverMatch>> result) mutable {
        if (result.is_ok() || result.status_value() == ZX_ERR_ALREADY_EXISTS) {
          if (auto existing = CheckExistingSpec(*spec_impl); existing.has_value()) {
            callback(*existing);
            return;
          }
        }
        if (!result.is_ok()) {
          fdf_log::error("CompositeNodeSpecManager::AddSpec failed: {}", result.status_value());
          callback(fit::error(fdfw::CompositeNodeSpecError::kDriverIndexFailure));
          return;
        }

        bridge_->PreCreateColocatedDriverHost(spec_impl->driver_host_name_for_colocation());

        std::optional<fdfw::CompositeDriverMatch> matched_driver = std::move(result.value());
        const bool has_match = matched_driver.has_value();
        spec_impl->SetMatchedDriver(std::move(matched_driver));

        auto [it, inserted] = specs_.emplace(name, std::move(spec_impl));
        ZX_ASSERT(inserted);
        if (has_match) {
          // Now that there is a matched composite node spec, attempt binds only for resources
          // whose properties match at least one parent spec of the newly added spec.
          bridge_->BindNodesForCompositeNodeSpec(it->second->parent_specs());
        }
        callback(fit::ok());
      };

  bridge_->MatchCompositeNodeSpec(name, spec_ptr->parent_specs(), std::nullopt,
                                  std::move(index_callback));
}

zx::result<BindSpecResult> CompositeNodeSpecManager::BindParentSpec(
    fidl::AnyArena& arena, fidl::VectorView<fdfw::wire::CompositeParent> composite_parents,
    const ResourceWkPtr& resource, bool enable_multibind) {
  if (composite_parents.empty()) {
    fdf_log::error("composite_parents needs to contain as least one composite parent.");
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  // Go through each spec until we find an available one with an unbound parent. If
  // |enable_multibind| is true, then we will go through every spec.
  std::vector<fdfw::wire::CompositeParent> bound_composite_parents;
  std::vector<CompositeNodeAndDriver> node_and_drivers;
  for (auto composite_parent : composite_parents) {
    if (!composite_parent.has_composite()) {
      fdf_log::warn("CompositeParent missing composite.");
      continue;
    }

    if (!composite_parent.has_index()) {
      fdf_log::warn("CompositeParent missing index.");
      continue;
    }

    auto& composite = composite_parent.composite();
    auto& index = composite_parent.index();

    if (!composite.has_matched_driver()) {
      continue;
    }

    auto& matched_driver = composite.matched_driver();

    if (!matched_driver.has_composite_driver() || !matched_driver.has_parent_names()) {
      fdf_log::warn("CompositeDriverMatch does not have all needed fields.");
      continue;
    }

    if (!composite.has_spec()) {
      fdf_log::warn("CompositeInfo missing spec.");
      continue;
    }

    auto& spec_info = composite.spec();

    if (!spec_info.has_name() || !spec_info.has_parents2()) {
      fdf_log::warn("CompositeNodeSpec missing name or parents2.");
      continue;
    }

    if (index >= spec_info.parents2().size()) {
      fdf_log::warn("CompositeParent index is out of bounds.");
      continue;
    }
    if (matched_driver.parent_names().size() != spec_info.parents2().size()) {
      fdf_log::warn("Parent names count does not match the spec parent count.");
      continue;
    }

    auto& name = spec_info.name();
    auto name_val = std::string(name.get());
    if (specs_.find(name_val) == specs_.end()) {
      fdf_log::error("Missing composite node spec {}", name_val);
      continue;
    }

    if (!specs_[name_val]) {
      fdf_log::error("Stored composite node spec in {} is null", name_val);
      continue;
    }

    auto& spec = specs_[name_val];
    auto result = spec->BindParent(composite_parent, resource);

    if (result.is_error()) {
      if (result.error_value() != ZX_ERR_ALREADY_BOUND) {
        fdf_log::error("Failed to bind node: {}", result.status_string());
      }
      continue;
    }

    bound_composite_parents.push_back(composite_parent);
    auto composite_node = result.value();
    if (composite_node.has_value()) {
      node_and_drivers.push_back(CompositeNodeAndDriver{.driver = matched_driver.composite_driver(),
                                                        .node = composite_node.value()});
    }

    if (!enable_multibind) {
      break;
    }
  }

  // Copy the content into a new wire vector view since we had it stored in a std::vector.
  auto wire_parents =
      fidl::VectorView<fdfw::wire::CompositeParent>(arena, bound_composite_parents.size());
  int i = 0;
  for (auto& bound_composite_parent : bound_composite_parents) {
    wire_parents[i++] = bound_composite_parent;
  }

  if (!wire_parents.empty()) {
    return zx::ok(BindSpecResult{wire_parents, std::move(node_and_drivers)});
  }

  return zx::error(ZX_ERR_NOT_FOUND);
}

void CompositeNodeSpecManager::Rebind(std::string spec_name,
                                      std::optional<std::string> restart_driver_url_suffix,
                                      fit::callback<void(zx::result<>)> rebind_spec_completer) {
  auto it = specs_.find(spec_name);
  if (it == specs_.end() || !it->second) {
    fdf_log::warn("Spec {} is not available for rebind", spec_name);
    rebind_spec_completer(zx::error(ZX_ERR_NOT_FOUND));
    return;
  }

  ++rebinding_spec_counts_[spec_name];
  auto rebind_request_callback =
      [this, spec_name, rebind_spec_completer = std::move(rebind_spec_completer)](
          zx::result<std::optional<fdfw::CompositeDriverMatch>> result) mutable {
        if (!result.is_ok()) {
          DecrementRebindingSpec(spec_name);
          rebind_spec_completer(result.take_error());
          return;
        }
        OnRequestRebindComplete(spec_name, std::move(result.value()),
                                std::move(rebind_spec_completer));
      };
  bridge_->MatchCompositeNodeSpec(spec_name, it->second->parent_specs(), restart_driver_url_suffix,
                                  std::move(rebind_request_callback));
}

std::vector<fdd::wire::CompositeNodeInfo> CompositeNodeSpecManager::GetCompositeInfo(
    fidl::AnyArena& arena) const {
  std::vector<fdd::wire::CompositeNodeInfo> composites;
  for (auto& [name, spec] : specs_) {
    if (spec) {
      composites.push_back(spec->GetCompositeInfo(arena));
    }
  }
  return composites;
}

std::vector<fdfw::wire::CompositeInfo> CompositeNodeSpecManager::GetCompositeSpecsInfo(
    fidl::AnyArena& arena, std::optional<std::string_view> name_filter) const {
  std::vector<fdfw::wire::CompositeInfo> specs;
  if (name_filter.has_value()) {
    if (auto it = specs_.find(std::string(*name_filter)); it != specs_.end() && it->second) {
      specs.push_back(fidl::ToWire(arena, it->second->GetCompositeSpecInfo()));
    }
    return specs;
  }

  specs.reserve(specs_.size());
  for (const auto& [name, spec] : specs_) {
    if (spec) {
      specs.push_back(fidl::ToWire(arena, spec->GetCompositeSpecInfo()));
    }
  }
  return specs;
}

fidl::VectorView<fdfw::wire::CompositeParent> CompositeNodeSpecManager::MatchParentSpecs(
    fidl::AnyArena& arena, cpp20::span<const fdfw::NodeProperty2> node_properties) const {
  auto prop_map = BuildNodePropertyMap(node_properties);
  if (!prop_map.has_value()) {
    return {};
  }

  std::vector<fdfw::wire::CompositeParent> matched_parents;
  for (const auto& [name, spec] : specs_) {
    if (!spec) {
      continue;
    }
    auto indices = spec->MatchParentSpecs(*prop_map);
    if (indices.empty()) {
      continue;
    }
    auto wire_composite = fidl::ToWire(arena, spec->GetStrippedCompositeSpecInfo());
    for (uint32_t idx : indices) {
      matched_parents.push_back(
          fdfw::wire::CompositeParent::Builder(arena).composite(wire_composite).index(idx).Build());
    }
  }

  fidl::VectorView<fdfw::wire::CompositeParent> result(arena, matched_parents.size());
  for (size_t i = 0; i < matched_parents.size(); ++i) {
    result[i] = matched_parents[i];
  }
  return result;
}

void CompositeNodeSpecManager::MatchUnmatchedSpecs(fit::callback<void()> complete_callback) {
  std::vector<std::string> unmatched_names;
  for (const auto& [name, spec] : specs_) {
    if (spec && !spec->matched_driver().has_value() && !IsSpecRebinding(name)) {
      unmatched_names.push_back(name);
    }
  }

  if (unmatched_names.empty()) {
    complete_callback();
    return;
  }

  struct MatchState {
    size_t remaining;
    fit::callback<void()> complete_callback;
  };
  auto state = std::make_shared<MatchState>(MatchState{
      .remaining = unmatched_names.size(),
      .complete_callback = std::move(complete_callback),
  });

  for (const auto& name : unmatched_names) {
    auto it = specs_.find(name);
    bridge_->MatchCompositeNodeSpec(
        name, it->second->parent_specs(), std::nullopt,
        [this, name, state](zx::result<std::optional<fdfw::CompositeDriverMatch>> result) mutable {
          if (result.is_ok() && result.value().has_value()) {
            if (auto it = specs_.find(name); it != specs_.end() && it->second &&
                                             !it->second->matched_driver().has_value() &&
                                             !IsSpecRebinding(name)) {
              it->second->SetMatchedDriver(std::move(result.value()));
            }
          }
          if (--state->remaining == 0) {
            state->complete_callback();
          }
        });
  }
}

void CompositeNodeSpecManager::RebindCompositesWithDriver(
    std::string driver_url, fit::callback<void(size_t)> complete_callback) {
  std::vector<std::string> specs_to_rebind;
  std::vector<std::string> unmatched_specs;
  for (const auto& [name, spec] : specs_) {
    if (!spec) {
      continue;
    }
    if (spec->MatchedDriverUrl() == driver_url) {
      specs_to_rebind.push_back(name);
    } else if (!spec->matched_driver().has_value() && !IsSpecRebinding(name)) {
      unmatched_specs.push_back(name);
    }
  }

  const size_t total = specs_to_rebind.size() + unmatched_specs.size();
  if (total == 0) {
    complete_callback(0);
    return;
  }

  struct RebindState {
    size_t remaining;
    size_t rebound_count;
    fit::callback<void(size_t)> complete_callback;
  };
  auto state = std::make_shared<RebindState>(RebindState{
      .remaining = total,
      .rebound_count = 0,
      .complete_callback = std::move(complete_callback),
  });

  for (const auto& name : specs_to_rebind) {
    Rebind(name, std::nullopt, [state](zx::result<> result) mutable {
      if (result.is_ok()) {
        ++state->rebound_count;
      }
      if (--state->remaining == 0) {
        state->complete_callback(state->rebound_count);
      }
    });
  }

  for (const auto& name : unmatched_specs) {
    auto it = specs_.find(name);
    bridge_->MatchCompositeNodeSpec(
        name, it->second->parent_specs(), std::nullopt,
        [this, name, driver_url,
         state](zx::result<std::optional<fdfw::CompositeDriverMatch>> result) mutable {
          if (result.is_ok() && result.value().has_value()) {
            if (auto it = specs_.find(name); it != specs_.end() && it->second &&
                                             !it->second->matched_driver().has_value() &&
                                             !IsSpecRebinding(name)) {
              it->second->SetMatchedDriver(std::move(result.value()));
              if (it->second->MatchedDriverUrl() == driver_url) {
                ++state->rebound_count;
              }
              bridge_->BindNodesForCompositeNodeSpec(it->second->parent_specs());
            }
          }
          if (--state->remaining == 0) {
            state->complete_callback(state->rebound_count);
          }
        });
  }
}

void CompositeNodeSpecManager::RecordInspect(inspect::Inspector& inspector) const {
  auto composite_specs = inspector.GetRoot().CreateChild("composite_node_specs");
  for (const auto& [name, spec] : specs_) {
    if (spec) {
      auto spec_node = composite_specs.CreateChild(name);
      spec->RecordInspect(spec_node);
      composite_specs.Record(std::move(spec_node));
    }
  }
  inspector.GetRoot().Record(std::move(composite_specs));
}

void CompositeNodeSpecManager::OnRequestRebindComplete(
    std::string spec_name, std::optional<fdfw::CompositeDriverMatch> matched_driver,
    fit::callback<void(zx::result<>)> rebind_spec_completer) {
  auto it = specs_.find(spec_name);
  if (it == specs_.end() || !it->second) {
    DecrementRebindingSpec(spec_name);
    rebind_spec_completer(zx::error(ZX_ERR_NOT_FOUND));
    return;
  }

  it->second->Remove([this, spec_name, matched_driver = std::move(matched_driver),
                      completer = std::move(rebind_spec_completer)](zx::result<> result) mutable {
    DecrementRebindingSpec(spec_name);
    if (!result.is_ok()) {
      completer(result.take_error());
      return;
    }

    if (auto it = specs_.find(spec_name); it != specs_.end() && it->second) {
      it->second->SetMatchedDriver(std::move(matched_driver));
    }
    bridge_->BindNodesForCompositeNodeSpec();
    completer(zx::ok());
  });
}

void CompositeNodeSpecManager::DecrementRebindingSpec(const std::string& spec_name) {
  auto it = rebinding_spec_counts_.find(spec_name);
  if (it == rebinding_spec_counts_.end()) {
    return;
  }
  if (--it->second == 0) {
    rebinding_spec_counts_.erase(it);
  }
}
}  // namespace driver_manager
