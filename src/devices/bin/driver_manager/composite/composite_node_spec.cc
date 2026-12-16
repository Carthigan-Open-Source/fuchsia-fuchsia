// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/composite/composite_node_spec.h"

#include <algorithm>
#include <unordered_map>

#include <bind/fuchsia/cpp/bind.h>

#include "src/devices/bin/driver_manager/resource.h"
#include "src/devices/lib/log/log.h"
namespace fdd = fuchsia_driver_development;
namespace fdfw = fuchsia_driver_framework;

namespace driver_manager {

namespace {

bool PropertyValuesEqual(const fdfw::NodePropertyValue& a, const fdfw::NodePropertyValue& b) {
  if (a.Which() != b.Which()) {
    return false;
  }
  switch (a.Which()) {
    case fdfw::NodePropertyValue::Tag::kIntValue:
      return a.int_value().value() == b.int_value().value();
    case fdfw::NodePropertyValue::Tag::kStringValue:
      return a.string_value().value() == b.string_value().value();
    case fdfw::NodePropertyValue::Tag::kBoolValue:
      return a.bool_value().value() == b.bool_value().value();
    case fdfw::NodePropertyValue::Tag::kEnumValue:
      return a.enum_value().value() == b.enum_value().value();
    default:
      return false;
  }
}

}  // namespace

std::optional<std::unordered_map<std::string_view, const fdfw::NodePropertyValue*>>
BuildNodePropertyMap(cpp20::span<const fdfw::NodeProperty2> props) {
  std::unordered_map<std::string_view, const fdfw::NodePropertyValue*> prop_map;
  prop_map.reserve(props.size());
  for (const auto& prop : props) {
    // Allow duplicate BIND_PROTOCOL entries; the last entry wins, matching driver-index.
    // Duplicate non-protocol keys are allowed only when values are identical.
    if (prop.key() == bind_fuchsia::PROTOCOL) {
      prop_map[prop.key()] = &prop.value();
    } else if (auto [it, inserted] = prop_map.emplace(prop.key(), &prop.value());
               !inserted && !PropertyValuesEqual(*it->second, prop.value())) {
      return std::nullopt;
    }
  }
  return prop_map;
}

bool MatchParentSpecWithPropertyMap(
    const std::unordered_map<std::string_view, const fdfw::NodePropertyValue*>& prop_map,
    const fdfw::ParentSpec2& parent_spec) {
  if (parent_spec.bind_rules().empty()) {
    return false;
  }

  for (const fdfw::BindRule2& rule : parent_spec.bind_rules()) {
    auto it = prop_map.find(rule.key());
    const fdfw::NodePropertyValue* matched_prop = (it != prop_map.end()) ? it->second : nullptr;

    const bool dev_prop_contains_value =
        matched_prop != nullptr &&
        std::ranges::any_of(rule.values(), [&](const fdfw::NodePropertyValue& val) {
          return PropertyValuesEqual(val, *matched_prop);
        });

    switch (rule.condition()) {
      case fdfw::Condition::kAccept:
        if (matched_prop == nullptr) {
          const bool accepts_false =
              std::ranges::any_of(rule.values(), [](const fdfw::NodePropertyValue& val) {
                return val.bool_value().has_value() && !val.bool_value().value();
              });
          if (!accepts_false) {
            return false;
          }
        } else if (!dev_prop_contains_value) {
          return false;
        }
        break;
      case fdfw::Condition::kReject:
        if (dev_prop_contains_value) {
          return false;
        }
        break;
      case fdfw::Condition::kUnknown:
        return false;
    }
  }
  return true;
}

CompositeNodeSpec::CompositeNodeSpec(CompositeNodeSpecCreateInfo create_info,
                                     async_dispatcher_t* dispatcher, NodeManager* node_manager)
    : name_(create_info.name),
      driver_host_name_for_colocation_(create_info.driver_host_name_for_colocation),
      parent_set_collector_(create_info.parents.size(),
                            create_info.driver_host_name_for_colocation),
      dispatcher_(dispatcher),
      node_manager_(node_manager) {
  parent_specs_ = std::move(create_info.parents);
}

zx::result<std::optional<NodeWkPtr>> CompositeNodeSpec::BindParent(
    fuchsia_driver_framework::wire::CompositeParent composite_parent,
    const ResourceWkPtr& resource) {
  ZX_ASSERT(composite_parent.has_index());
  auto node_index = composite_parent.index();
  if (node_index >= parent_set_collector_.size()) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }

  if (!matched_driver_.has_value()) {
    ZX_ASSERT(composite_parent.has_composite() &&
              composite_parent.composite().has_matched_driver());
    matched_driver_ = fidl::ToNatural(composite_parent.composite().matched_driver());
  }

  ZX_ASSERT(matched_driver_->composite_driver().has_value() &&
            matched_driver_->composite_driver()->driver_info().has_value() &&
            matched_driver_->composite_driver()->driver_info()->url().has_value() &&
            matched_driver_->parent_names().has_value());

  auto& parent_names = matched_driver_->parent_names().value();
  auto& primary_index = matched_driver_->primary_parent_index();

  if (!parent_set_collector_.HasCompositeInfo()) {
    parent_set_collector_.BindToComposite(parent_names, primary_index.value_or(0));
  }

  std::vector<fuchsia_driver_framework::NodeProperty2> properties =
      parent_specs()[composite_parent.index()].properties();

  for (const auto& prop : properties) {
    if (prop.key() == bind_fuchsia::NAME) {
      if (const auto& str_val = prop.value().string_value(); str_val.has_value()) {
        if (str_val.value() != parent_names[node_index]) {
          fdf_log::error(
              "Parent property fuchsia.NAME '{}' does not match composite parent name '{}'",
              str_val.value(), parent_names[node_index]);
          return zx::error(ZX_ERR_INVALID_ARGS);
        }
      }
    }
  }

  zx::result<> add_result =
      parent_set_collector_.AddResource(composite_parent.index(), properties, resource);
  if (add_result.is_error()) {
    return add_result.take_error();
  }

  auto composite_node = parent_set_collector_.TryToAssemble(name_, node_manager_, dispatcher_);
  if (composite_node.is_error()) {
    if (composite_node.status_value() != ZX_ERR_SHOULD_WAIT) {
      return composite_node.take_error();
    }
    return zx::ok(std::nullopt);
  }
  return zx::ok(composite_node.value());
}

void CompositeNodeSpec::Remove(RemoveCompositeNodeCallback callback) {
  parent_set_collector_.ReleaseNodes();

  // TODO(https://fxbug.dev/42075799): Once we start enforcing the multibind composite flag, move
  // the parent nodes back to the orphaned nodes if they can't multibind.
  auto node = parent_set_collector_.completed_composite_node();
  if (node && !node->expired()) {
    node->lock()->RemoveCompositeNodeForRebind(std::move(callback));
    parent_set_collector_ =
        ParentSetCollector(parent_specs_.size(), driver_host_name_for_colocation());
    matched_driver_.reset();
    return;
  }

  parent_set_collector_ =
      ParentSetCollector(parent_specs_.size(), driver_host_name_for_colocation());
  matched_driver_.reset();
  callback(zx::ok());
}

namespace {

fdfw::CompositeInfo BuildCompositeInfo(
    std::string name, std::vector<fdfw::ParentSpec2> parents,
    std::string_view driver_host_name_for_colocation,
    const std::optional<fdfw::CompositeDriverMatch>& matched_driver) {
  fdfw::CompositeNodeSpec spec;
  spec.name(std::move(name));
  spec.parents2(std::move(parents));
  if (!driver_host_name_for_colocation.empty()) {
    spec.driver_host(std::string(driver_host_name_for_colocation));
  }

  fdfw::CompositeInfo info;
  info.spec(std::move(spec));
  if (matched_driver.has_value()) {
    info.matched_driver(matched_driver.value());
  }
  return info;
}

}  // namespace

std::vector<uint32_t> CompositeNodeSpec::MatchParentSpecs(
    const std::unordered_map<std::string_view, const fdfw::NodePropertyValue*>& prop_map) const {
  if (!matched_driver_.has_value()) {
    return {};
  }
  std::vector<uint32_t> matched_indices;
  for (size_t i = 0; i < parent_specs_.size(); ++i) {
    if (MatchParentSpecWithPropertyMap(prop_map, parent_specs_[i])) {
      matched_indices.push_back(static_cast<uint32_t>(i));
    }
  }
  return matched_indices;
}

fdd::wire::CompositeNodeInfo CompositeNodeSpec::GetCompositeInfo(fidl::AnyArena& arena) const {
  return parent_set_collector_.GetCompositeInfo(arena, GetCompositeSpecInfo());
}

fdfw::CompositeInfo CompositeNodeSpec::GetCompositeSpecInfo() const {
  return BuildCompositeInfo(name_, parent_specs_, driver_host_name_for_colocation_,
                            matched_driver_);
}

fdfw::CompositeInfo CompositeNodeSpec::GetStrippedCompositeSpecInfo() const {
  return BuildCompositeInfo(name_, std::vector<fdfw::ParentSpec2>(parent_specs_.size()),
                            driver_host_name_for_colocation_, matched_driver_);
}

std::optional<std::string_view> CompositeNodeSpec::MatchedDriverUrl() const {
  if (!matched_driver_.has_value() || !matched_driver_->composite_driver().has_value() ||
      !matched_driver_->composite_driver()->driver_info().has_value() ||
      !matched_driver_->composite_driver()->driver_info()->url().has_value()) {
    return std::nullopt;
  }
  return matched_driver_->composite_driver()->driver_info()->url().value();
}

void CompositeNodeSpec::SetMatchedDriver(std::optional<fdfw::CompositeDriverMatch> matched_driver) {
  matched_driver_ = std::move(matched_driver);
}

void CompositeNodeSpec::RecordInspect(inspect::Node& spec_inspect_node) const {
  spec_inspect_node.RecordString("name", name_);
  if (!driver_host_name_for_colocation_.empty()) {
    spec_inspect_node.RecordString("driver_host", driver_host_name_for_colocation_);
  }
  if (auto url = MatchedDriverUrl(); url.has_value()) {
    spec_inspect_node.RecordString("driver_url", std::string(*url));
  }

  auto parents_node = spec_inspect_node.CreateChild("parents");
  for (size_t p_idx = 0; p_idx < parent_specs_.size(); ++p_idx) {
    const auto& parent = parent_specs_[p_idx];
    auto parent_node = parents_node.CreateChild(std::to_string(p_idx));

    // Bind rules
    if (!parent.bind_rules().empty()) {
      auto bind_rules_node = parent_node.CreateChild("bind_rules");
      for (size_t r_idx = 0; r_idx < parent.bind_rules().size(); ++r_idx) {
        const auto& rule = parent.bind_rules()[r_idx];
        auto rule_node = bind_rules_node.CreateChild(std::to_string(r_idx));
        rule_node.RecordString("key", rule.key());
        rule_node.RecordString(
            "condition",
            rule.condition() == fuchsia_driver_framework::Condition::kAccept ? "ACCEPT" : "REJECT");

        auto values_array = rule_node.CreateStringArray("values", rule.values().size());
        for (size_t v_idx = 0; v_idx < rule.values().size(); ++v_idx) {
          const auto& val = rule.values()[v_idx];
          if (val.int_value().has_value()) {
            values_array.Set(v_idx, std::to_string(val.int_value().value()));
          } else if (val.string_value().has_value()) {
            values_array.Set(v_idx, val.string_value().value());
          } else if (val.bool_value().has_value()) {
            values_array.Set(v_idx, val.bool_value().value() ? "true" : "false");
          } else if (val.enum_value().has_value()) {
            values_array.Set(v_idx, val.enum_value().value());
          }
        }
        rule_node.Record(std::move(values_array));
        bind_rules_node.Record(std::move(rule_node));
      }
      parent_node.Record(std::move(bind_rules_node));
    }

    // Properties
    if (!parent.properties().empty()) {
      auto properties_node = parent_node.CreateChild("properties");
      for (size_t prop_idx = 0; prop_idx < parent.properties().size(); ++prop_idx) {
        const auto& prop = parent.properties()[prop_idx];
        auto entry_node = properties_node.CreateChild(std::to_string(prop_idx));
        entry_node.RecordString("key", prop.key());
        if (prop.value().int_value().has_value()) {
          entry_node.RecordUint("value", prop.value().int_value().value());
        } else if (prop.value().string_value().has_value()) {
          entry_node.RecordString("value", prop.value().string_value().value());
        } else if (prop.value().bool_value().has_value()) {
          entry_node.RecordBool("value", prop.value().bool_value().value());
        } else if (prop.value().enum_value().has_value()) {
          entry_node.RecordString("value", prop.value().enum_value().value());
        }
        properties_node.Record(std::move(entry_node));
      }
      parent_node.Record(std::move(properties_node));
    }

    parents_node.Record(std::move(parent_node));
  }
  spec_inspect_node.Record(std::move(parents_node));
}

}  // namespace driver_manager
