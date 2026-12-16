// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/composite/composite_node_spec_manager.h"

#include <fidl/fuchsia.driver.framework/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/driver/component/cpp/composite_node_spec.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/fit/defer.h>
#include <lib/inspect/cpp/reader.h>

#include <memory>
#include <utility>

#include <gtest/gtest.h>

#include "src/devices/bin/driver_manager/composite/composite_node_spec.h"
#include "src/devices/bin/driver_manager/node.h"
#include "src/devices/bin/driver_manager/resource.h"
#include "src/lib/testing/loop_fixture/test_loop_fixture.h"

namespace fdf {
using namespace fuchsia_driver_framework;
}  // namespace fdf

namespace {

fdf::CompositeParent MakeCompositeNodeSpecInfo(std::string spec_name, uint32_t index,
                                               std::vector<std::string> specs) {
  return fdf::CompositeParent{{
      .composite = fdf::CompositeInfo{{
          .spec = fdf::CompositeNodeSpec{{
              .name = spec_name,
              .parents2 = std::vector<fdf::ParentSpec2>(specs.size()),
          }},
          .matched_driver = fdf::CompositeDriverMatch{{
              .composite_driver = fdf::CompositeDriverInfo{{
                  .composite_name = "test_composite",
                  .driver_info = fdf::DriverInfo{},
              }},
              .parent_names = specs,
          }},
      }},
      .index = index,
  }};
}

}  // namespace

class FakeNodeManager : public driver_manager::NodeManager {
 public:
  void Bind(driver_manager::Node& node,
            std::shared_ptr<driver_manager::BindResultTracker> result_tracker) override {}
  void Bind(driver_manager::Resource& resource,
            std::shared_ptr<driver_manager::BindResultTracker> result_tracker) override {}

  zx::result<driver_manager::DriverHost*> CreateDriverHost(
      bool use_next_vdso, std::string_view driver_host_name_for_colocation) override {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  driver_manager::DriverHost* GetDriverHost(
      std::string_view driver_name_name_for_colocation) override {
    return nullptr;
  }
};

class FakeCompositeNodeSpec : public driver_manager::CompositeNodeSpec {
 public:
  explicit FakeCompositeNodeSpec(driver_manager::CompositeNodeSpecCreateInfo create_info,
                                 async_dispatcher_t* dispatcher,
                                 driver_manager::NodeManager* manager)
      : driver_manager::CompositeNodeSpec(create_info, dispatcher, manager),
        parent_resources_(create_info.parents.size(), std::nullopt) {}

  zx::result<std::optional<driver_manager::NodeWkPtr>> BindParent(
      fuchsia_driver_framework::wire::CompositeParent composite_parent,
      const driver_manager::ResourceWkPtr& resource) override {
    ZX_ASSERT(composite_parent.has_index());
    auto node_index = composite_parent.index();
    if (node_index >= parent_resources_.size()) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }

    const std::optional<std::weak_ptr<driver_manager::Resource>>& current_at_index =
        parent_resources_[node_index];
    if (current_at_index.has_value()) {
      const std::weak_ptr<driver_manager::Resource>& existing_resource = current_at_index.value();
      if (!existing_resource.expired()) {
        return zx::error(ZX_ERR_ALREADY_BOUND);
      }
    }

    parent_resources_[composite_parent.index()] = resource;
    return zx::ok(std::weak_ptr<driver_manager::Node>());
  }

  fuchsia_driver_development::wire::CompositeNodeInfo GetCompositeInfo(
      fidl::AnyArena& arena) const override {
    return driver_manager::CompositeNodeSpec::GetCompositeInfo(arena);
  }

  void Remove(driver_manager::RemoveCompositeNodeCallback callback) override {
    remove_invoked_ = true;
    SetMatchedDriver(std::nullopt);
    if (defer_remove_) {
      pending_remove_callback_ = std::move(callback);
      return;
    }
    callback(zx::ok());
  }

  void set_defer_remove(bool defer_remove) { defer_remove_ = defer_remove; }
  void CompleteRemove(zx::result<> result = zx::ok()) {
    ZX_ASSERT(pending_remove_callback_);
    auto callback = std::move(pending_remove_callback_);
    callback(result);
  }

  const std::vector<std::optional<driver_manager::ResourceWkPtr>>& GetParentResources()
      const override {
    return parent_resources_;
  }

  std::vector<std::optional<driver_manager::NodeWkPtr>> GetParentNodes() const override {
    std::vector<std::optional<driver_manager::NodeWkPtr>> parent_nodes;
    parent_nodes.reserve(parent_resources_.size());
    for (const auto& parent_resource : parent_resources_) {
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

  bool remove_invoked() const { return remove_invoked_; }

 private:
  bool remove_invoked_ = false;
  bool defer_remove_ = false;
  driver_manager::RemoveCompositeNodeCallback pending_remove_callback_;
  std::vector<std::optional<std::weak_ptr<driver_manager::Resource>>> parent_resources_;
};

class FakeDeviceManagerBridge : public driver_manager::CompositeManagerBridge {
 public:
  // CompositeManagerBridge:
  void BindNodesForCompositeNodeSpec() override { ++bind_nodes_call_count_; }
  void PreCreateColocatedDriverHost(std::string_view driver_host_name) override {
    if (!driver_host_name.empty()) {
      ++precreate_driver_host_call_count_;
    }
  }
  void MatchCompositeNodeSpec(std::string name, cpp20::span<const fdf::ParentSpec2> parents,
                              std::optional<std::string> driver_url_suffix,
                              driver_manager::MatchCompositeSpecCallback callback) override {
    match_call_count_++;
    last_driver_url_suffix_ = driver_url_suffix;
    if (defer_match_) {
      pending_match_callbacks_.push_back(std::move(callback));
      return;
    }
    if (match_callback_) {
      callback(match_callback_(name, parents, driver_url_suffix));
      return;
    }
    if (add_spec_status_ == ZX_OK) {
      callback(zx::ok(matched_driver_));
    } else {
      callback(zx::error(add_spec_status_));
    }
  }

  void set_defer_match(bool defer_match) { defer_match_ = defer_match; }
  size_t pending_match_count() const { return pending_match_callbacks_.size(); }
  void CompleteNextPendingMatch(zx::result<std::optional<fdf::CompositeDriverMatch>> result) {
    ZX_ASSERT(!pending_match_callbacks_.empty());
    auto callback = std::move(pending_match_callbacks_.front());
    pending_match_callbacks_.erase(pending_match_callbacks_.begin());
    callback(std::move(result));
  }

  void set_add_spec_status(zx_status_t status) { add_spec_status_ = status; }
  void set_matched_driver(std::optional<fdf::CompositeDriverMatch> matched_driver) {
    matched_driver_ = std::move(matched_driver);
  }
  void set_match_callback(
      fit::function<zx::result<std::optional<fdf::CompositeDriverMatch>>(
          std::string_view, cpp20::span<const fdf::ParentSpec2>, std::optional<std::string>)>
          callback) {
    match_callback_ = std::move(callback);
  }
  size_t match_call_count() const { return match_call_count_; }
  size_t bind_nodes_call_count() const { return bind_nodes_call_count_; }
  size_t precreate_driver_host_call_count() const { return precreate_driver_host_call_count_; }
  const std::optional<std::string>& last_driver_url_suffix() const {
    return last_driver_url_suffix_;
  }

 private:
  zx_status_t add_spec_status_ = ZX_OK;
  std::optional<fdf::CompositeDriverMatch> matched_driver_;
  fit::function<zx::result<std::optional<fdf::CompositeDriverMatch>>(
      std::string_view, cpp20::span<const fdf::ParentSpec2>, std::optional<std::string>)>
      match_callback_;
  size_t match_call_count_ = 0;
  size_t bind_nodes_call_count_ = 0;
  size_t precreate_driver_host_call_count_ = 0;
  bool defer_match_ = false;
  std::vector<driver_manager::MatchCompositeSpecCallback> pending_match_callbacks_;
  std::optional<std::string> last_driver_url_suffix_;
};

class CompositeNodeSpecManagerTest : public gtest::TestLoopFixture {
 public:
  void SetUp() override {
    composite_node_spec_manager_ =
        std::make_unique<driver_manager::CompositeNodeSpecManager>(&bridge_);
  }

  static fdf::ParentSpec2 MakeParentSpec(std::vector<fdf::BindRule2> bind_rules,
                                         std::vector<fdf::NodeProperty2> properties) {
    return fdf::ParentSpec2{{
        .bind_rules = std::move(bind_rules),
        .properties = std::move(properties),
    }};
  }

  void StartAddSpec(
      fidl::AnyArena& arena, std::string name, std::vector<fdf::ParentSpec2> parents,
      std::string driver_host,
      fit::callback<void(fit::result<fuchsia_driver_framework::CompositeNodeSpecError>)> callback) {
    auto spec = std::make_unique<FakeCompositeNodeSpec>(
        driver_manager::CompositeNodeSpecCreateInfo{
            .name = name,
            .parents = parents,
            .driver_host_name_for_colocation = driver_host,
        },
        dispatcher(), &node_manager_);
    auto spec_ptr = spec.get();

    fdf::CompositeNodeSpec fidl_spec{{
        .name = name,
        .parents2 = std::move(parents),
    }};
    if (!driver_host.empty()) {
      fidl_spec.driver_host(std::move(driver_host));
    }

    composite_node_spec_manager_->AddSpec(
        fidl::ToWire(arena, std::move(fidl_spec)), std::move(spec),
        [this, name = std::move(name), spec_ptr,
         callback = std::move(callback)](fit::result<fdf::CompositeNodeSpecError> result) mutable {
          if (result.is_ok()) {
            specs_.try_emplace(name, spec_ptr);
          }
          callback(result);
        });
  }

  fit::result<fuchsia_driver_framework::CompositeNodeSpecError> AddSpec(
      fidl::AnyArena& arena, std::string name, std::vector<fdf::ParentSpec2> parents,
      std::string driver_host = "") {
    std::optional<fit::result<fuchsia_driver_framework::CompositeNodeSpecError>> add_spec_result;
    StartAddSpec(arena, std::move(name), std::move(parents), std::move(driver_host),
                 [&add_spec_result](fit::result<fdf::CompositeNodeSpecError> result) {
                   add_spec_result = result;
                 });
    ZX_ASSERT(add_spec_result.has_value());
    return add_spec_result.value();
  }

  std::shared_ptr<driver_manager::Node> CreateNode(const char* name) {
    auto node = std::make_shared<driver_manager::Node>(name, std::weak_ptr<driver_manager::Node>{},
                                                       &node_manager_, loop_.dispatcher());
    node->InitializeSelfResource({}, {}, {});
    return node;
  }

  void VerifyRemoveInvokedForSpec(bool expected, const std::string& name) {
    ZX_ASSERT(specs_[name]);
    ASSERT_EQ(expected, specs_[name]->remove_invoked());
  }

 protected:
  FakeNodeManager node_manager_;

  std::unique_ptr<driver_manager::CompositeNodeSpecManager> composite_node_spec_manager_;

  std::unordered_map<std::string, FakeCompositeNodeSpec*> specs_;
  FakeDeviceManagerBridge bridge_;
  async::Loop loop_{&kAsyncLoopConfigNeverAttachToThread};
};

TEST_F(CompositeNodeSpecManagerTest, TestAddMatchCompositeNodeSpec) {
  fidl::Arena allocator;

  std::vector<fdf::ParentSpec2> parents{
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("a", 1u)}),
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("b", 1u)}),
  };

  auto spec_name = "test_name";
  fdf::CompositeParent match = MakeCompositeNodeSpecInfo(spec_name, 0, {"node-0", "node-1"});

  ASSERT_TRUE(AddSpec(allocator, spec_name, std::move(parents)).is_ok());
  ASSERT_EQ(2u, composite_node_spec_manager_->specs().at(spec_name)->GetParentResources().size());
  ASSERT_FALSE(composite_node_spec_manager_->specs().at(spec_name)->GetParentResources()[0]);
  ASSERT_FALSE(composite_node_spec_manager_->specs().at(spec_name)->GetParentResources()[1]);

  //  Bind parent spec 2.
  zx::result result = composite_node_spec_manager_->BindParentSpec(
      allocator,
      fidl::ToWire(allocator,
                   std::vector{MakeCompositeNodeSpecInfo(spec_name, 1, {"node-0", "node-1"})}),
      std::weak_ptr<driver_manager::Resource>());
  ASSERT_TRUE(result.is_ok());
  ASSERT_EQ(1u, result.value().completed_node_and_drivers.size());
  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name)->GetParentResources()[1]);

  //  Bind parent spec 1.
  ASSERT_TRUE(
      composite_node_spec_manager_
          ->BindParentSpec(allocator,
                           fidl::ToWire(allocator, std::vector{MakeCompositeNodeSpecInfo(
                                                       spec_name, 0, {"node-0", "node-1"})}),
                           std::weak_ptr<driver_manager::Resource>())
          .is_ok());
  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name)->GetParentResources()[0]);
}

TEST_F(CompositeNodeSpecManagerTest, TestBindSameNodeTwice) {
  fidl::Arena allocator;

  std::vector<fdf::ParentSpec2> parents{
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("a", 1u)}),
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("c", 100u)}),
  };

  auto spec_name = "test_name";
  ASSERT_TRUE(AddSpec(allocator, spec_name, std::move(parents)).is_ok());
  ASSERT_EQ(2u, composite_node_spec_manager_->specs().at(spec_name)->GetParentResources().size());

  ASSERT_FALSE(composite_node_spec_manager_->specs().at(spec_name)->GetParentResources()[0]);
  ASSERT_FALSE(composite_node_spec_manager_->specs().at(spec_name)->GetParentResources()[1]);

  //  Bind parent spec 1.
  std::shared_ptr<driver_manager::Node> node = CreateNode("node");
  ASSERT_TRUE(
      composite_node_spec_manager_
          ->BindParentSpec(allocator,
                           fidl::ToWire(allocator, std::vector{MakeCompositeNodeSpecInfo(
                                                       spec_name, 0, {"node-0", "node-1"})}),
                           node->GetSelfResource().value())
          .is_ok());
  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name)->GetParentResources()[0]);

  // Bind the same node.
  ASSERT_EQ(ZX_ERR_NOT_FOUND,
            composite_node_spec_manager_
                ->BindParentSpec(allocator,
                                 fidl::ToWire(allocator, std::vector{MakeCompositeNodeSpecInfo(
                                                             spec_name, 0, {"node-0", "node-1"})}),
                                 node->GetSelfResource().value())
                .status_value());
}

TEST_F(CompositeNodeSpecManagerTest, FailedDriverIndexCall) {
  fidl::Arena allocator;

  std::vector<fdf::ParentSpec2> parents{
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("a", 1u)}),
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("c", 100u)}),
  };

  bridge_.set_add_spec_status(ZX_ERR_INTERNAL);

  auto spec_name = "test_name";

  auto result = AddSpec(allocator, spec_name, std::move(parents));
  ASSERT_FALSE(result.is_ok());
  EXPECT_EQ(fuchsia_driver_framework::CompositeNodeSpecError::kDriverIndexFailure,
            result.error_value());
}

TEST_F(CompositeNodeSpecManagerTest, TestMultibindDisabled) {
  fidl::Arena allocator;

  auto shared_bind_rules = std::vector{
      fdf::MakeAcceptBindRule("f", 10u),
  };
  auto shared_props = std::vector{
      fdf::MakeProperty2("c", 10u),
  };

  // Add the first composite node spec.
  std::vector<fdf::ParentSpec2> parent_specs_1{
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("d", 1u)}),
      MakeParentSpec(shared_bind_rules, shared_props),
  };

  auto spec_name_1 = "test_name";
  ASSERT_TRUE(AddSpec(allocator, spec_name_1, parent_specs_1).is_ok());
  ASSERT_EQ(2u, composite_node_spec_manager_->specs().at(spec_name_1)->GetParentResources().size());

  // Add a second composite node spec with a node that's the same as one in the first composite node
  // spec.
  std::vector<fdf::ParentSpec2> parent_specs_2{
      MakeParentSpec(shared_bind_rules, shared_props),
  };
  auto spec_name_2 = "test_name2";
  ASSERT_TRUE(AddSpec(allocator, spec_name_2, parent_specs_2).is_ok());
  ASSERT_EQ(1u, composite_node_spec_manager_->specs().at(spec_name_2)->GetParentResources().size());

  // Bind the node that's in both specs. The node should only bind to one
  // composite node spec.
  auto matched_node = std::vector{
      MakeCompositeNodeSpecInfo(spec_name_1, 1, {"node-0", "node-1"}),
      MakeCompositeNodeSpecInfo(spec_name_2, 0, {"node-0"}),
  };

  std::shared_ptr<driver_manager::Node> node_1 = CreateNode("node_1");
  std::shared_ptr<driver_manager::Node> node_2 = CreateNode("node_2");
  zx::result result = composite_node_spec_manager_->BindParentSpec(
      allocator, fidl::ToWire(allocator, matched_node), node_1->GetSelfResource().value(), false);
  ASSERT_TRUE(result.is_ok());
  ASSERT_EQ(1u, result.value().completed_node_and_drivers.size());

  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name_1)->GetParentResources()[1]);
  ASSERT_FALSE(composite_node_spec_manager_->specs().at(spec_name_2)->GetParentResources()[0]);

  // Bind the node again. Both composite node specs should now have the bound node.
  ASSERT_TRUE(composite_node_spec_manager_
                  ->BindParentSpec(allocator, fidl::ToWire(allocator, matched_node),
                                   node_2->GetSelfResource().value(), false)
                  .is_ok());
  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name_1)->GetParentResources()[1]);
  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name_2)->GetParentResources()[0]);
}

TEST_F(CompositeNodeSpecManagerTest, TestMultibindEnabled) {
  fidl::Arena allocator;

  auto shared_bind_rules = std::vector{
      fdf::MakeAcceptBindRule("g", 10u),
  };
  auto shared_props = std::vector{
      fdf::MakeProperty2("c", 10u),
  };

  // Add the first composite node spec.
  std::vector<fdf::ParentSpec2> parent_specs_1{
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("d", 1u)}),
      MakeParentSpec(shared_bind_rules, shared_props),
  };

  auto spec_name_1 = "test_name";
  ASSERT_TRUE(AddSpec(allocator, spec_name_1, parent_specs_1).is_ok());
  ASSERT_EQ(2u, composite_node_spec_manager_->specs().at(spec_name_1)->GetParentResources().size());

  // Add a second composite node spec with a node that's the same as one in the first composite node
  // spec.
  std::vector<fdf::ParentSpec2> parent_specs_2{
      MakeParentSpec(shared_bind_rules, shared_props),
  };
  auto spec_name_2 = "test_name2";
  ASSERT_TRUE(AddSpec(allocator, spec_name_2, parent_specs_2).is_ok());
  ASSERT_EQ(1u, composite_node_spec_manager_->specs().at(spec_name_2)->GetParentResources().size());

  // Bind the node that's in both specs. The node should bind to both.
  auto matched_node = std::vector{
      MakeCompositeNodeSpecInfo(spec_name_1, 1, {"node-0", "node-1"}),
      MakeCompositeNodeSpecInfo(spec_name_2, 0, {"node-0"}),
  };

  zx::result result =
      composite_node_spec_manager_->BindParentSpec(allocator, fidl::ToWire(allocator, matched_node),
                                                   std::weak_ptr<driver_manager::Resource>(), true);
  ASSERT_TRUE(result.is_ok());
  ASSERT_EQ(2u, result.value().completed_node_and_drivers.size());

  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name_1)->GetParentResources()[1]);
  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name_2)->GetParentResources()[0]);
}

TEST_F(CompositeNodeSpecManagerTest, TestBindWithNoCompositeMatch) {
  fidl::Arena allocator;
  std::vector<fdf::ParentSpec2> parent_specs{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("no_match", 1u)}),
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("no_match_2", 1u)}),
  };

  auto spec_name = "test_name";
  ASSERT_TRUE(AddSpec(allocator, spec_name, parent_specs).is_ok());
  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name));

  //  Bind parent spec 1 with no composite driver.
  auto matched_node = std::vector{
      fuchsia_driver_framework::CompositeParent{{
          .composite = fuchsia_driver_framework::CompositeInfo{{
              .spec = fuchsia_driver_framework::CompositeNodeSpec{{
                  .name = spec_name,
                  .parents2 = std::vector<fuchsia_driver_framework::ParentSpec2>(2),
              }},
          }},
          .index = 0,
      }},
  };

  ASSERT_EQ(ZX_ERR_NOT_FOUND, composite_node_spec_manager_
                                  ->BindParentSpec(allocator, fidl::ToWire(allocator, matched_node),
                                                   std::weak_ptr<driver_manager::Resource>())
                                  .status_value());

  // Add a composite match into the matched node info.
  // Reattempt binding the parent spec 1. With a matched composite driver, it should
  // now bind successfully.
  auto matched_node_with_composite = std::vector{
      MakeCompositeNodeSpecInfo(spec_name, 0, {"node-0", "node-1"}),
  };
  ASSERT_TRUE(composite_node_spec_manager_
                  ->BindParentSpec(allocator, fidl::ToWire(allocator, matched_node_with_composite),
                                   std::weak_ptr<driver_manager::Resource>())
                  .is_ok());
  ASSERT_EQ(2u, composite_node_spec_manager_->specs().at(spec_name)->GetParentResources().size());
  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name)->GetParentResources()[0]);
}

TEST_F(CompositeNodeSpecManagerTest, TestAddDuplicate) {
  fidl::Arena allocator;
  std::vector<fdf::ParentSpec2> parent_specs{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
  };

  constexpr char kSpecName[] = "test_name";
  ASSERT_TRUE(AddSpec(allocator, kSpecName, parent_specs).is_ok());
  const driver_manager::CompositeNodeSpec* original_spec =
      composite_node_spec_manager_->specs().at(kSpecName).get();
  EXPECT_EQ(1u, bridge_.match_call_count());

  // Re-adding an identical spec succeeds as a no-op.
  ASSERT_TRUE(AddSpec(allocator, kSpecName, parent_specs).is_ok());
  EXPECT_EQ(original_spec, composite_node_spec_manager_->specs().at(kSpecName).get());
  EXPECT_EQ(1u, bridge_.match_call_count());

  // Re-adding an identical spec with a non-empty driver_host succeeds without re-calling
  // DriverIndex or re-creating the colocated driver host.
  constexpr char kColocatedSpecName[] = "test_name_colocated";
  ASSERT_TRUE(AddSpec(allocator, kColocatedSpecName, parent_specs, "host-a").is_ok());
  const driver_manager::CompositeNodeSpec* original_colocated_spec =
      composite_node_spec_manager_->specs().at(kColocatedSpecName).get();
  EXPECT_EQ(2u, bridge_.match_call_count());
  EXPECT_EQ(1u, bridge_.precreate_driver_host_call_count());

  ASSERT_TRUE(AddSpec(allocator, kColocatedSpecName, parent_specs, "host-a").is_ok());
  EXPECT_EQ(original_colocated_spec,
            composite_node_spec_manager_->specs().at(kColocatedSpecName).get());
  EXPECT_EQ(2u, bridge_.match_call_count());
  EXPECT_EQ(1u, bridge_.precreate_driver_host_call_count());
}

TEST_F(CompositeNodeSpecManagerTest, TestDuplicateSpecsWithMatch) {
  fidl::Arena allocator;
  std::vector<fdf::ParentSpec2> parent_specs{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("e", 10u)}),
  };

  bridge_.set_matched_driver(fdf::CompositeDriverMatch{{
      .composite_driver = fdf::CompositeDriverInfo{{
          .composite_name = "test_composite",
          .driver_info = fdf::DriverInfo{{.url = "fuchsia-boot:///#meta/test.cm"}},
      }},
      .parent_names = std::vector<std::string>{"node-0", "node-1"},
      .primary_parent_index = 0,
  }});

  constexpr char kSpecName[] = "test_name";
  ASSERT_TRUE(AddSpec(allocator, kSpecName, parent_specs).is_ok());
  const driver_manager::CompositeNodeSpec* original_spec =
      composite_node_spec_manager_->specs().at(kSpecName).get();
  ASSERT_EQ(2u, original_spec->GetParentResources().size());
  EXPECT_EQ("fuchsia-boot:///#meta/test.cm", original_spec->MatchedDriverUrl());
  EXPECT_EQ(1u, bridge_.match_call_count());
  bridge_.set_matched_driver(std::nullopt);

  // Bind parent 0 before re-adding the identical spec.
  std::shared_ptr<driver_manager::Node> node = CreateNode("node");
  std::optional resource = node->GetSelfResource();
  ASSERT_TRUE(resource.has_value());
  ASSERT_TRUE(
      composite_node_spec_manager_
          ->BindParentSpec(allocator,
                           fidl::ToWire(allocator, std::vector{MakeCompositeNodeSpecInfo(
                                                       kSpecName, 0, {"node-0", "node-1"})}),
                           resource.value())
          .is_ok());
  ASSERT_TRUE(original_spec->GetParentResources()[0].has_value());
  ASSERT_FALSE(original_spec->GetParentResources()[1].has_value());

  // Re-adding the identical spec preserves the existing spec, matched driver, and bound parent.
  ASSERT_TRUE(AddSpec(allocator, kSpecName, std::move(parent_specs)).is_ok());
  ASSERT_EQ(original_spec, composite_node_spec_manager_->specs().at(kSpecName).get());
  EXPECT_EQ("fuchsia-boot:///#meta/test.cm", original_spec->MatchedDriverUrl());
  EXPECT_TRUE(original_spec->GetParentResources()[0].has_value());
  EXPECT_FALSE(original_spec->GetParentResources()[1].has_value());
  EXPECT_EQ(1u, bridge_.match_call_count());
}

namespace {

TEST_F(CompositeNodeSpecManagerTest, TestAddDuplicateWithDifferentSpec) {
  fidl::Arena allocator;
  const std::vector<fdf::ParentSpec2> base_parents{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
  };

  constexpr char kSpecName[] = "test_name";
  ASSERT_TRUE(AddSpec(allocator, kSpecName, base_parents).is_ok());
  ASSERT_EQ(1u, bridge_.match_call_count());

  auto expect_already_exists = [&](const std::string& name, std::vector<fdf::ParentSpec2> parents,
                                   std::string driver_host = "") {
    const driver_manager::CompositeNodeSpec* before_spec =
        composite_node_spec_manager_->specs().at(name).get();
    const size_t before_calls = bridge_.match_call_count();
    const size_t before_host_calls = bridge_.precreate_driver_host_call_count();

    auto result = AddSpec(allocator, name, std::move(parents), std::move(driver_host));
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(fdf::CompositeNodeSpecError::kAlreadyExists, result.error_value());
    EXPECT_EQ(before_spec, composite_node_spec_manager_->specs().at(name).get());
    EXPECT_EQ(before_calls, bridge_.match_call_count());
    EXPECT_EQ(before_host_calls, bridge_.precreate_driver_host_call_count());
  };

  // Different parent count.
  expect_already_exists(
      kSpecName,
      {
          MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
          MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("b", 2u)}),
      });

  // Different bind rule key, condition, and value.
  expect_already_exists(kSpecName, {
                                       MakeParentSpec({fdf::MakeAcceptBindRule("b", 10u)},
                                                      {fdf::MakeProperty2("a", 1u)}),
                                   });
  expect_already_exists(kSpecName, {
                                       MakeParentSpec({fdf::MakeRejectBindRule("a", 10u)},
                                                      {fdf::MakeProperty2("a", 1u)}),
                                   });
  expect_already_exists(kSpecName, {
                                       MakeParentSpec({fdf::MakeAcceptBindRule("a", 20u)},
                                                      {fdf::MakeProperty2("a", 1u)}),
                                   });

  // Different property key and value.
  expect_already_exists(kSpecName, {
                                       MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)},
                                                      {fdf::MakeProperty2("b", 1u)}),
                                   });
  expect_already_exists(kSpecName, {
                                       MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)},
                                                      {fdf::MakeProperty2("a", 2u)}),
                                   });

  // Different driver_host (empty vs non-empty).
  expect_already_exists(kSpecName, base_parents, "host-a");

  // Different driver_host for a spec created with a non-empty driver_host.
  constexpr char kColocatedSpecName[] = "test_name_colocated";
  ASSERT_TRUE(AddSpec(allocator, kColocatedSpecName, base_parents, "host-a").is_ok());
  ASSERT_EQ(2u, bridge_.match_call_count());

  expect_already_exists(kColocatedSpecName, base_parents, "");
  expect_already_exists(kColocatedSpecName, base_parents, "host-b");
}

TEST_F(CompositeNodeSpecManagerTest, TestOverlappingAddSpec) {
  fidl::Arena allocator;
  bridge_.set_defer_match(true);

  const std::vector<fdf::ParentSpec2> base_parents{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
  };

  // Two overlapping identical AddSpec calls: both succeed and keep the first spec without
  // pre-creating a second driver host.
  {
    constexpr char kSpecName[] = "overlapping_identical";
    std::optional<fit::result<fdf::CompositeNodeSpecError>> result1;
    std::optional<fit::result<fdf::CompositeNodeSpecError>> result2;
    StartAddSpec(allocator, kSpecName, base_parents, "host-a",
                 [&result1](auto result) { result1 = result; });
    StartAddSpec(allocator, kSpecName, base_parents, "host-a",
                 [&result2](auto result) { result2 = result; });
    ASSERT_EQ(2u, bridge_.pending_match_count());

    bridge_.CompleteNextPendingMatch(zx::ok(std::nullopt));
    ASSERT_TRUE(result1.has_value());
    EXPECT_TRUE(result1->is_ok());
    EXPECT_EQ(1u, bridge_.precreate_driver_host_call_count());
    const driver_manager::CompositeNodeSpec* first_spec =
        composite_node_spec_manager_->specs().at(kSpecName).get();

    bridge_.CompleteNextPendingMatch(zx::ok(std::nullopt));
    ASSERT_TRUE(result2.has_value());
    EXPECT_TRUE(result2->is_ok());
    EXPECT_EQ(1u, bridge_.precreate_driver_host_call_count());
    EXPECT_EQ(first_spec, composite_node_spec_manager_->specs().at(kSpecName).get());
  }

  // Two overlapping conflicting AddSpec calls: first succeeds, second returns kAlreadyExists
  // and preserves the first spec without pre-creating the conflicting driver host.
  {
    constexpr char kSpecName[] = "overlapping_conflicting";
    const std::vector<fdf::ParentSpec2> different_parents{
        MakeParentSpec({fdf::MakeAcceptBindRule("b", 20u)}, {fdf::MakeProperty2("a", 1u)}),
    };
    std::optional<fit::result<fdf::CompositeNodeSpecError>> result1;
    std::optional<fit::result<fdf::CompositeNodeSpecError>> result2;
    StartAddSpec(allocator, kSpecName, base_parents, "",
                 [&result1](auto result) { result1 = result; });
    StartAddSpec(allocator, kSpecName, different_parents, "host-b",
                 [&result2](auto result) { result2 = result; });
    ASSERT_EQ(2u, bridge_.pending_match_count());

    bridge_.CompleteNextPendingMatch(zx::ok(std::nullopt));
    ASSERT_TRUE(result1.has_value());
    EXPECT_TRUE(result1->is_ok());
    const driver_manager::CompositeNodeSpec* first_spec =
        composite_node_spec_manager_->specs().at(kSpecName).get();

    bridge_.CompleteNextPendingMatch(zx::ok(std::nullopt));
    ASSERT_TRUE(result2.has_value());
    ASSERT_TRUE(result2->is_error());
    EXPECT_EQ(fdf::CompositeNodeSpecError::kAlreadyExists, result2->error_value());
    EXPECT_EQ(1u, bridge_.precreate_driver_host_call_count());
    EXPECT_EQ(first_spec, composite_node_spec_manager_->specs().at(kSpecName).get());
  }
}

}  // namespace

TEST_F(CompositeNodeSpecManagerTest, TestRebindRequestWithNoMatch) {
  fidl::Arena allocator;
  std::vector<fdf::ParentSpec2> parent_specs{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("e", 10u)}),
  };

  std::string spec_name = "test_name";
  ASSERT_TRUE(AddSpec(allocator, spec_name, parent_specs).is_ok());

  bool is_callback_success = false;
  composite_node_spec_manager_->Rebind(spec_name, std::nullopt,
                                       [&is_callback_success](zx::result<> result) {
                                         if (result.is_ok()) {
                                           is_callback_success = true;
                                         }
                                       });
  ASSERT_TRUE(is_callback_success);
  VerifyRemoveInvokedForSpec(true, spec_name);
}

TEST_F(CompositeNodeSpecManagerTest, TestRebindRequestWithMatch) {
  fidl::Arena allocator;
  std::vector<fdf::ParentSpec2> parent_specs{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("e", 10u)}),
  };

  std::string spec_name = "test_name";
  ASSERT_TRUE(AddSpec(allocator, spec_name, parent_specs).is_ok());

  auto matched_parent_1 = std::vector{
      MakeCompositeNodeSpecInfo(spec_name, 0, {"node-0", "node-1"}),
  };
  zx::result result = composite_node_spec_manager_->BindParentSpec(
      allocator, fidl::ToWire(allocator, matched_parent_1),
      std::weak_ptr<driver_manager::Resource>());
  ASSERT_TRUE(result.is_ok());
  ASSERT_EQ(1u, result.value().completed_node_and_drivers.size());
  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name)->GetParentResources()[0]);

  auto matched_parent_2 = std::vector{
      MakeCompositeNodeSpecInfo(spec_name, 1, {"node-0", "node-1"}),
  };
  ASSERT_EQ(1u, composite_node_spec_manager_
                    ->BindParentSpec(allocator, fidl::ToWire(allocator, matched_parent_2),
                                     std::weak_ptr<driver_manager::Resource>())
                    .value()
                    .completed_node_and_drivers.size());
  ASSERT_TRUE(composite_node_spec_manager_->specs().at(spec_name)->GetParentResources()[1]);

  bool is_callback_success = false;
  composite_node_spec_manager_->Rebind(spec_name, std::nullopt,
                                       [&is_callback_success](zx::result<> result) {
                                         if (result.is_ok()) {
                                           is_callback_success = true;
                                         }
                                       });
  ASSERT_TRUE(is_callback_success);
  VerifyRemoveInvokedForSpec(true, spec_name);
}

TEST_F(CompositeNodeSpecManagerTest, TestRecordInspect) {
  fidl::Arena allocator;
  std::vector<fdf::ParentSpec2> parents{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("b", 1u)}),
  };

  std::string spec_name = "test_spec";
  ASSERT_TRUE(AddSpec(allocator, spec_name, std::move(parents)).is_ok());

  inspect::Inspector inspector;
  composite_node_spec_manager_->RecordInspect(inspector);

  auto hierarchy_result = inspect::ReadFromVmo(inspector.DuplicateVmo());
  ASSERT_TRUE(hierarchy_result.is_ok());
  auto hierarchy = hierarchy_result.take_value();
  ASSERT_EQ(1ul, hierarchy.children().size());
  EXPECT_EQ("composite_node_specs", hierarchy.children()[0].node().name());
  ASSERT_EQ(1ul, hierarchy.children()[0].children().size());
  EXPECT_EQ(spec_name, hierarchy.children()[0].children()[0].node().name());
  EXPECT_EQ(1ul, hierarchy.children()[0].children()[0].children().size());
  EXPECT_EQ("parents", hierarchy.children()[0].children()[0].children()[0].node().name());
  EXPECT_EQ(2ul, hierarchy.children()[0].children()[0].children()[0].children().size());
}

TEST_F(CompositeNodeSpecManagerTest, TestAddSpecDuplicateBindRuleKeys) {
  fidl::Arena allocator;
  std::vector<fdf::ParentSpec2> parents{
      MakeParentSpec(
          {
              fdf::MakeAcceptBindRule("dup_key", 1u),
              fdf::MakeAcceptBindRule("dup_key", 2u),
          },
          {fdf::MakeProperty2("a", 1u)}),
  };

  auto result = AddSpec(allocator, "dup_spec", std::move(parents));
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(0u, bridge_.match_call_count());
}

TEST_F(CompositeNodeSpecManagerTest, TestMatchParentSpecsRulesAndMatchedState) {
  fidl::Arena allocator;
  constexpr const char* kFlagProp = "test.optional_flag";
  constexpr const char* kRoleProp = "test.role";
  constexpr const char* kProtocolKey = "fuchsia.BIND_PROTOCOL";

  // Spec 1: unmatched (no matched driver) - must not match in MatchParentSpecs.
  std::vector<fdf::ParentSpec2> unmatched_parents{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 1u)}, {fdf::MakeProperty2("a", 1u)}),
  };
  ASSERT_TRUE(AddSpec(allocator, "unmatched_spec", unmatched_parents).is_ok());

  // Spec 2: matched, tests Accept(false) + Reject + duplicate BIND_PROTOCOL last-wins.
  bridge_.set_matched_driver(fdf::CompositeDriverMatch{{
      .composite_driver = fdf::CompositeDriverInfo{{
          .composite_name = "test_composite",
          .driver_info = fdf::DriverInfo{{.url = "fuchsia-boot:///#meta/comp.cm"}},
      }},
      .parent_names = std::vector<std::string>{"p0", "p1"},
      .primary_parent_index = 0,
  }});
  std::vector<fdf::ParentSpec2> matched_parents{
      MakeParentSpec(
          {
              fdf::MakeAcceptBindRule(kFlagProp, false),
              fdf::MakeRejectBindRule(kRoleProp, std::string("excluded")),
              fdf::MakeAcceptBindRule(kProtocolKey, 20u),
          },
          {fdf::MakeProperty2(kFlagProp, false)}),
      MakeParentSpec({fdf::MakeAcceptBindRule("other", 1u)}, {fdf::MakeProperty2("other", 1u)}),
  };
  ASSERT_TRUE(AddSpec(allocator, "matched_spec", matched_parents).is_ok());

  // Node missing kFlagProp, with duplicate BIND_PROTOCOL where last value is 20u -> matches p0.
  std::vector<fdf::NodeProperty2> node_props_match{
      fdf::MakeProperty2("a", 1u),
      fdf::MakeProperty2(kProtocolKey, 10u),
      fdf::MakeProperty2(kProtocolKey, 20u),
  };
  auto matched = composite_node_spec_manager_->MatchParentSpecs(allocator, node_props_match);
  ASSERT_EQ(1u, matched.size());
  EXPECT_EQ("matched_spec", matched[0].composite().spec().name().get());
  EXPECT_EQ(0u, matched[0].index());

  // Node with kFlagProp == true -> Accept(false) must NOT match.
  std::vector<fdf::NodeProperty2> node_props_true_flag{
      fdf::MakeProperty2(kFlagProp, true),
      fdf::MakeProperty2(kProtocolKey, 20u),
  };
  EXPECT_TRUE(
      composite_node_spec_manager_->MatchParentSpecs(allocator, node_props_true_flag).empty());

  // Identical duplicate non-protocol properties match; conflicting values fail.
  std::vector<fdf::NodeProperty2> node_props_ident_non_proto{
      fdf::MakeProperty2("other", 1u),
      fdf::MakeProperty2("other", 1u),
  };
  auto ident_matched =
      composite_node_spec_manager_->MatchParentSpecs(allocator, node_props_ident_non_proto);
  ASSERT_EQ(1u, ident_matched.size());
  EXPECT_EQ("matched_spec", ident_matched[0].composite().spec().name().get());
  EXPECT_EQ(1u, ident_matched[0].index());

  std::vector<fdf::NodeProperty2> node_props_dup_non_proto{
      fdf::MakeProperty2("other", 1u),
      fdf::MakeProperty2("other", 2u),
  };
  EXPECT_TRUE(
      composite_node_spec_manager_->MatchParentSpecs(allocator, node_props_dup_non_proto).empty());

  // Reject(false) matches when the property is absent or true, and rejects false.
  ASSERT_TRUE(AddSpec(allocator, "reject_spec",
                      {MakeParentSpec({fdf::MakeRejectBindRule(kFlagProp, false)},
                                      {fdf::MakeProperty2("r", 1u)})})
                  .is_ok());
  EXPECT_FALSE(
      composite_node_spec_manager_->MatchParentSpecs(allocator, node_props_true_flag).empty());
  std::vector<fdf::NodeProperty2> node_props_absent_flag{fdf::MakeProperty2("unrelated", 1u)};
  auto absent_reject_match =
      composite_node_spec_manager_->MatchParentSpecs(allocator, node_props_absent_flag);
  ASSERT_EQ(1u, absent_reject_match.size());
  EXPECT_EQ("reject_spec", absent_reject_match[0].composite().spec().name().get());
  std::vector<fdf::NodeProperty2> node_props_false_flag{fdf::MakeProperty2(kFlagProp, false)};
  EXPECT_TRUE(
      composite_node_spec_manager_->MatchParentSpecs(allocator, node_props_false_flag).empty());

  // Verify GetCompositeSpecsInfo includes all specs and their matched_driver state.
  auto infos = composite_node_spec_manager_->GetCompositeSpecsInfo(allocator);
  ASSERT_EQ(3u, infos.size());
  for (const auto& info : infos) {
    ASSERT_TRUE(info.has_spec());
    if (info.spec().name().get() == "matched_spec" || info.spec().name().get() == "reject_spec") {
      EXPECT_TRUE(info.has_matched_driver());
      EXPECT_EQ("fuchsia-boot:///#meta/comp.cm",
                info.matched_driver().composite_driver().driver_info().url().get());
    } else {
      EXPECT_EQ("unmatched_spec", info.spec().name().get());
      EXPECT_FALSE(info.has_matched_driver());
    }
  }
}

TEST_F(CompositeNodeSpecManagerTest, TestMatchUnmatchedSpecsAndRebindCompositesWithDriver) {
  fidl::Arena allocator;
  auto make_match = [](std::string url) {
    return fdf::CompositeDriverMatch{{
        .composite_driver = fdf::CompositeDriverInfo{{
            .composite_name = "comp",
            .driver_info = fdf::DriverInfo{{.url = std::move(url)}},
        }},
        .parent_names = std::vector<std::string>{"p0"},
        .primary_parent_index = 0,
    }};
  };

  // Add spec_a (matched to drv_a), spec_b (matched to drv_b), spec_u (unmatched).
  bridge_.set_matched_driver(make_match("fuchsia-boot:///#meta/drv_a.cm"));
  ASSERT_TRUE(
      AddSpec(allocator, "spec_a",
              {MakeParentSpec({fdf::MakeAcceptBindRule("a", 1u)}, {fdf::MakeProperty2("a", 1u)})})
          .is_ok());

  bridge_.set_matched_driver(make_match("fuchsia-boot:///#meta/drv_b.cm"));
  ASSERT_TRUE(
      AddSpec(allocator, "spec_b",
              {MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("b", 1u)})})
          .is_ok());

  bridge_.set_matched_driver(std::nullopt);
  ASSERT_TRUE(
      AddSpec(allocator, "spec_u",
              {MakeParentSpec({fdf::MakeAcceptBindRule("u", 1u)}, {fdf::MakeProperty2("u", 1u)})})
          .is_ok());

  // Now drv_u becomes available; MatchUnmatchedSpecs should only call driver_index for spec_u.
  size_t calls_before = bridge_.match_call_count();
  bridge_.set_matched_driver(make_match("fuchsia-boot:///#meta/drv_u.cm"));
  bool rematch_done = false;
  composite_node_spec_manager_->MatchUnmatchedSpecs([&rematch_done]() { rematch_done = true; });
  ASSERT_TRUE(rematch_done);
  EXPECT_EQ(calls_before + 1, bridge_.match_call_count());

  std::vector<fdf::NodeProperty2> u_props{fdf::MakeProperty2("u", 1u)};
  auto u_match = composite_node_spec_manager_->MatchParentSpecs(allocator, u_props);
  ASSERT_EQ(1u, u_match.size());
  EXPECT_EQ("spec_u", u_match[0].composite().spec().name().get());

  // RebindCompositesWithDriver("drv_a.cm") when drv_a is disabled (no match) should rebind
  // spec_a to nullopt and trigger BindNodesForCompositeNodeSpec for released parents.
  bridge_.set_matched_driver(std::nullopt);
  const size_t bind_calls_before = bridge_.bind_nodes_call_count();
  std::optional<size_t> rebind_count;
  composite_node_spec_manager_->RebindCompositesWithDriver(
      "fuchsia-boot:///#meta/drv_a.cm", [&rebind_count](size_t count) { rebind_count = count; });
  ASSERT_TRUE(rebind_count.has_value());
  EXPECT_EQ(1u, *rebind_count);
  EXPECT_GT(bridge_.bind_nodes_call_count(), bind_calls_before);
  VerifyRemoveInvokedForSpec(true, "spec_a");
  VerifyRemoveInvokedForSpec(false, "spec_b");
  VerifyRemoveInvokedForSpec(false, "spec_u");
  EXPECT_FALSE(composite_node_spec_manager_->specs().at("spec_a")->matched_driver().has_value());

  // Failing Rebind should not increment rebound_count.
  bridge_.set_add_spec_status(ZX_ERR_INTERNAL);
  rebind_count.reset();
  composite_node_spec_manager_->RebindCompositesWithDriver(
      "fuchsia-boot:///#meta/drv_b.cm", [&rebind_count](size_t count) { rebind_count = count; });
  ASSERT_TRUE(rebind_count.has_value());
  EXPECT_EQ(0u, *rebind_count);
}

TEST_F(CompositeNodeSpecManagerTest, TestAddSpecValidationErrors) {
  fidl::Arena allocator;
  auto valid_parents = std::vector{
      MakeParentSpec({fdf::MakeAcceptBindRule("k", 1u)}, {fdf::MakeProperty2("k", 1u)}),
  };
  ASSERT_TRUE(AddSpec(allocator, "existing_spec", valid_parents).is_ok());
  const size_t calls_after_valid = bridge_.match_call_count();

  // Empty name -> kMissingArgs.
  auto res = AddSpec(allocator, "", valid_parents);
  ASSERT_TRUE(res.is_error());
  EXPECT_EQ(fdf::CompositeNodeSpecError::kMissingArgs, res.error_value());

  // Duplicate existing spec checked before invalid bind rules -> kAlreadyExists.
  res = AddSpec(allocator, "existing_spec", {MakeParentSpec({}, {})});
  ASSERT_TRUE(res.is_error());
  EXPECT_EQ(fdf::CompositeNodeSpecError::kAlreadyExists, res.error_value());

  // Invalid spec name characters -> kDriverIndexFailure.
  res = AddSpec(allocator, "invalid/name", valid_parents);
  ASSERT_TRUE(res.is_error());
  EXPECT_EQ(fdf::CompositeNodeSpecError::kDriverIndexFailure, res.error_value());

  // Empty bind_rules -> kDriverIndexFailure.
  res = AddSpec(allocator, "empty_rules", {MakeParentSpec({}, {})});
  ASSERT_TRUE(res.is_error());
  EXPECT_EQ(fdf::CompositeNodeSpecError::kDriverIndexFailure, res.error_value());

  // Empty values -> kDriverIndexFailure.
  res = AddSpec(allocator, "empty_values",
                {MakeParentSpec({fdf::BindRule2{{
                                    .key = "k",
                                    .condition = fdf::Condition::kAccept,
                                    .values = {},
                                }}},
                                {})});
  ASSERT_TRUE(res.is_error());
  EXPECT_EQ(fdf::CompositeNodeSpecError::kDriverIndexFailure, res.error_value());

  // Mixed value types -> kDriverIndexFailure.
  res = AddSpec(allocator, "mixed_types",
                {MakeParentSpec({fdf::BindRule2{{
                                    .key = "k",
                                    .condition = fdf::Condition::kAccept,
                                    .values = {fdf::NodePropertyValue::WithIntValue(1u),
                                               fdf::NodePropertyValue::WithStringValue("s")},
                                }}},
                                {})});
  ASSERT_TRUE(res.is_error());
  EXPECT_EQ(fdf::CompositeNodeSpecError::kDriverIndexFailure, res.error_value());

  // Condition::kUnknown -> kDriverIndexFailure.
  res = AddSpec(allocator, "unknown_condition",
                {MakeParentSpec({fdf::BindRule2{{
                                    .key = "k",
                                    .condition = fdf::Condition::kUnknown,
                                    .values = {fdf::NodePropertyValue::WithIntValue(1u)},
                                }}},
                                {})});
  ASSERT_TRUE(res.is_error());
  EXPECT_EQ(fdf::CompositeNodeSpecError::kDriverIndexFailure, res.error_value());

  // Duplicate bind rule key in same parent -> kDriverIndexFailure.
  res = AddSpec(
      allocator, "dup_rule_key",
      {MakeParentSpec({fdf::MakeAcceptBindRule("k", 1u), fdf::MakeRejectBindRule("k", 2u)}, {})});
  ASSERT_TRUE(res.is_error());
  EXPECT_EQ(fdf::CompositeNodeSpecError::kDriverIndexFailure, res.error_value());

  EXPECT_EQ(calls_after_valid, bridge_.match_call_count());
}

TEST_F(CompositeNodeSpecManagerTest, TestMatchUnmatchedSpecsSkipsRebindingSpec) {
  fidl::Arena allocator;
  auto make_match = [](std::string url) {
    return fdf::CompositeDriverMatch{{
        .composite_driver = fdf::CompositeDriverInfo{{
            .composite_name = "comp",
            .driver_info = fdf::DriverInfo{{.url = std::move(url)}},
        }},
        .parent_names = std::vector<std::string>{"p0"},
        .primary_parent_index = 0,
    }};
  };

  auto parents = std::vector{
      MakeParentSpec({fdf::MakeAcceptBindRule("k", 1u)}, {fdf::MakeProperty2("k", 1u)}),
  };

  bridge_.set_matched_driver(make_match("fuchsia-boot:///#meta/drv_a.cm"));
  ASSERT_TRUE(AddSpec(allocator, "spec_a", parents).is_ok());

  bridge_.set_matched_driver(std::nullopt);
  ASSERT_TRUE(AddSpec(allocator, "spec_b", parents).is_ok());

  // Defer Remove for spec_a so we can observe the mid-Remove state where matched_driver_ is
  // cleared.
  specs_["spec_a"]->set_defer_remove(true);
  bridge_.set_match_callback([&](std::string_view name, cpp20::span<const fdf::ParentSpec2>,
                                 std::optional<std::string> driver_url_suffix)
                                 -> zx::result<std::optional<fdf::CompositeDriverMatch>> {
    if (name == "spec_a" && driver_url_suffix == std::optional<std::string>("drv_b.cm")) {
      return zx::ok(make_match("fuchsia-boot:///#meta/drv_b.cm"));
    }
    return zx::ok(make_match("fuchsia-boot:///#meta/fallback.cm"));
  });

  std::optional<zx::result<>> rebind_a_result;
  composite_node_spec_manager_->Rebind("spec_a", "drv_b.cm",
                                       [&](zx::result<> result) { rebind_a_result = result; });
  ASSERT_TRUE(specs_["spec_a"]->remove_invoked());
  EXPECT_FALSE(specs_["spec_a"]->matched_driver().has_value());
  EXPECT_FALSE(rebind_a_result.has_value());

  // While spec_a is mid-Remove, MatchUnmatchedSpecs must match spec_b only and skip spec_a.
  const size_t calls_before_match = bridge_.match_call_count();
  bool match_done = false;
  composite_node_spec_manager_->MatchUnmatchedSpecs([&match_done]() { match_done = true; });
  EXPECT_TRUE(match_done);
  EXPECT_EQ(calls_before_match + 1, bridge_.match_call_count());
  EXPECT_EQ("fuchsia-boot:///#meta/fallback.cm", specs_["spec_b"]->MatchedDriverUrl());
  EXPECT_FALSE(specs_["spec_a"]->matched_driver().has_value());

  // RebindCompositesWithDriver must also skip spec_a while it is mid-Remove.
  const size_t calls_before_rebind_all = bridge_.match_call_count();
  std::optional<size_t> rebind_other_count;
  composite_node_spec_manager_->RebindCompositesWithDriver(
      "fuchsia-boot:///#meta/other.cm", [&](size_t count) { rebind_other_count = count; });
  ASSERT_TRUE(rebind_other_count.has_value());
  EXPECT_EQ(0u, *rebind_other_count);
  EXPECT_EQ(calls_before_rebind_all, bridge_.match_call_count());
  EXPECT_FALSE(specs_["spec_a"]->matched_driver().has_value());

  // Finish spec_a Remove and verify Rebind's matched driver (drv_b.cm) is applied.
  specs_["spec_a"]->CompleteRemove();
  ASSERT_TRUE(rebind_a_result.has_value());
  EXPECT_TRUE(rebind_a_result->is_ok());
  EXPECT_EQ("fuchsia-boot:///#meta/drv_b.cm", specs_["spec_a"]->MatchedDriverUrl());

  // Also cover an in-flight MatchUnmatchedSpecs callback resolving after Rebind starts for spec_c.
  ASSERT_TRUE(AddSpec(allocator, "spec_c", parents).is_ok());  // Reset spec_c after next line.
  specs_["spec_c"]->SetMatchedDriver(std::nullopt);
  bridge_.set_defer_match(true);
  bool match_c_done = false;
  composite_node_spec_manager_->MatchUnmatchedSpecs([&match_c_done]() { match_c_done = true; });
  EXPECT_EQ(1u, bridge_.pending_match_count());

  std::optional<zx::result<>> rebind_c_result;
  composite_node_spec_manager_->Rebind("spec_c", "drv_c.cm",
                                       [&](zx::result<> result) { rebind_c_result = result; });
  EXPECT_EQ(2u, bridge_.pending_match_count());

  // Resolving MatchUnmatchedSpecs while spec_c's Rebind is in flight must be ignored.
  bridge_.CompleteNextPendingMatch(zx::ok(make_match("fuchsia-boot:///#meta/fallback.cm")));
  EXPECT_TRUE(match_c_done);
  EXPECT_FALSE(specs_["spec_c"]->matched_driver().has_value());

  // Completing spec_c's Rebind with std::nullopt leaves it unmatched and re-eligible afterward.
  bridge_.CompleteNextPendingMatch(zx::ok(std::nullopt));
  bridge_.set_defer_match(false);
  ASSERT_TRUE(rebind_c_result.has_value());
  EXPECT_TRUE(rebind_c_result->is_ok());
  EXPECT_FALSE(specs_["spec_c"]->matched_driver().has_value());

  bool rematch_c_done = false;
  composite_node_spec_manager_->MatchUnmatchedSpecs([&rematch_c_done]() { rematch_c_done = true; });
  EXPECT_TRUE(rematch_c_done);
  EXPECT_EQ("fuchsia-boot:///#meta/fallback.cm", specs_["spec_c"]->MatchedDriverUrl());
}
