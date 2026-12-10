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

#include <deque>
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
    return fuchsia_driver_development::wire::CompositeNodeInfo::Builder(arena).Build();
  }

  void Remove(driver_manager::RemoveCompositeNodeCallback callback) override {
    remove_invoked_ = true;
    callback(zx::ok());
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
  std::vector<std::optional<std::weak_ptr<driver_manager::Resource>>> parent_resources_;
};

class FakeDeviceManagerBridge : public driver_manager::CompositeManagerBridge {
 public:
  // CompositeManagerBridge:
  void BindNodesForCompositeNodeSpec() override {}
  void AddSpecToDriverIndex(fdf::wire::CompositeNodeSpec spec,
                            driver_manager::AddToIndexCallback callback) override {
    ++add_spec_to_driver_index_count_;
    if (defer_add_spec_) {
      pending_add_spec_callbacks_.push_back(std::move(callback));
      return;
    }
    if (add_spec_status_ == ZX_OK) {
      callback(zx::ok());
    } else {
      callback(zx::error(add_spec_status_));
    }
  }

  void RequestRebindFromDriverIndex(std::string spec, std::optional<std::string> driver_url_suffix,
                                    fit::callback<void(zx::result<>)> callback) override {
    callback(zx::ok());
  }

  void set_add_spec_status(zx_status_t status) { add_spec_status_ = status; }
  void set_defer_add_spec(bool defer) { defer_add_spec_ = defer; }
  size_t add_spec_to_driver_index_count() const { return add_spec_to_driver_index_count_; }
  size_t pending_add_spec_count() const { return pending_add_spec_callbacks_.size(); }

  void CompleteNextAddSpec(zx::result<> result) {
    ZX_ASSERT(!pending_add_spec_callbacks_.empty());
    auto callback = std::move(pending_add_spec_callbacks_.front());
    pending_add_spec_callbacks_.pop_front();
    callback(result);
  }

 private:
  zx_status_t add_spec_status_ = ZX_OK;
  bool defer_add_spec_ = false;
  size_t add_spec_to_driver_index_count_ = 0;
  std::deque<driver_manager::AddToIndexCallback> pending_add_spec_callbacks_;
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
  EXPECT_EQ(1u, bridge_.add_spec_to_driver_index_count());

  // Re-adding an identical spec succeeds as a no-op.
  ASSERT_TRUE(AddSpec(allocator, kSpecName, parent_specs).is_ok());
  EXPECT_EQ(original_spec, composite_node_spec_manager_->specs().at(kSpecName).get());
  EXPECT_EQ(1u, bridge_.add_spec_to_driver_index_count());

  // Re-adding an identical spec with a non-empty driver_host succeeds without re-calling
  // DriverIndex.
  constexpr char kColocatedSpecName[] = "test_name_colocated";
  ASSERT_TRUE(AddSpec(allocator, kColocatedSpecName, parent_specs, "host-a").is_ok());
  const driver_manager::CompositeNodeSpec* original_colocated_spec =
      composite_node_spec_manager_->specs().at(kColocatedSpecName).get();
  EXPECT_EQ(2u, bridge_.add_spec_to_driver_index_count());

  ASSERT_TRUE(AddSpec(allocator, kColocatedSpecName, parent_specs, "host-a").is_ok());
  EXPECT_EQ(original_colocated_spec,
            composite_node_spec_manager_->specs().at(kColocatedSpecName).get());
  EXPECT_EQ(2u, bridge_.add_spec_to_driver_index_count());
}

TEST_F(CompositeNodeSpecManagerTest, TestDuplicateSpecsWithMatch) {
  fidl::Arena allocator;
  std::vector<fdf::ParentSpec2> parent_specs{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
      MakeParentSpec({fdf::MakeAcceptBindRule("b", 1u)}, {fdf::MakeProperty2("e", 10u)}),
  };

  constexpr char kSpecName[] = "test_name";
  ASSERT_TRUE(AddSpec(allocator, kSpecName, parent_specs).is_ok());
  const driver_manager::CompositeNodeSpec* original_spec =
      composite_node_spec_manager_->specs().at(kSpecName).get();
  ASSERT_EQ(2u, original_spec->GetParentResources().size());
  EXPECT_EQ(1u, bridge_.add_spec_to_driver_index_count());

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

  // Re-adding the identical spec preserves the existing spec and its bound parent.
  ASSERT_TRUE(AddSpec(allocator, kSpecName, std::move(parent_specs)).is_ok());
  ASSERT_EQ(original_spec, composite_node_spec_manager_->specs().at(kSpecName).get());
  EXPECT_TRUE(original_spec->GetParentResources()[0].has_value());
  EXPECT_FALSE(original_spec->GetParentResources()[1].has_value());
  EXPECT_EQ(1u, bridge_.add_spec_to_driver_index_count());
}

namespace {

TEST_F(CompositeNodeSpecManagerTest, TestAddDuplicateWithDifferentSpec) {
  fidl::Arena allocator;
  const std::vector<fdf::ParentSpec2> base_parents{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
  };

  constexpr char kSpecName[] = "test_name";
  ASSERT_TRUE(AddSpec(allocator, kSpecName, base_parents).is_ok());
  ASSERT_EQ(1u, bridge_.add_spec_to_driver_index_count());

  auto expect_already_exists = [&](const std::string& name, std::vector<fdf::ParentSpec2> parents,
                                   std::string driver_host = "") {
    const driver_manager::CompositeNodeSpec* before_spec =
        composite_node_spec_manager_->specs().at(name).get();
    const size_t before_calls = bridge_.add_spec_to_driver_index_count();

    auto result = AddSpec(allocator, name, std::move(parents), std::move(driver_host));
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(fdf::CompositeNodeSpecError::kAlreadyExists, result.error_value());
    EXPECT_EQ(before_spec, composite_node_spec_manager_->specs().at(name).get());
    EXPECT_EQ(before_calls, bridge_.add_spec_to_driver_index_count());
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
  ASSERT_EQ(2u, bridge_.add_spec_to_driver_index_count());

  expect_already_exists(kColocatedSpecName, base_parents, "");
  expect_already_exists(kColocatedSpecName, base_parents, "host-b");
}

TEST_F(CompositeNodeSpecManagerTest, TestOverlappingAddSpec) {
  fidl::Arena allocator;
  bridge_.set_defer_add_spec(true);

  const std::vector<fdf::ParentSpec2> base_parents{
      MakeParentSpec({fdf::MakeAcceptBindRule("a", 10u)}, {fdf::MakeProperty2("a", 1u)}),
  };

  // Two overlapping identical AddSpec calls: first succeeds with ZX_OK, second gets
  // ZX_ERR_ALREADY_EXISTS from DriverIndex -> both succeed and keep the first spec.
  {
    constexpr char kSpecName[] = "overlapping_identical";
    std::optional<fit::result<fdf::CompositeNodeSpecError>> result1;
    std::optional<fit::result<fdf::CompositeNodeSpecError>> result2;
    StartAddSpec(allocator, kSpecName, base_parents, "",
                 [&result1](auto result) { result1 = result; });
    StartAddSpec(allocator, kSpecName, base_parents, "",
                 [&result2](auto result) { result2 = result; });
    ASSERT_EQ(2u, bridge_.pending_add_spec_count());

    bridge_.CompleteNextAddSpec(zx::ok());
    ASSERT_TRUE(result1.has_value());
    EXPECT_TRUE(result1->is_ok());
    const driver_manager::CompositeNodeSpec* first_spec =
        composite_node_spec_manager_->specs().at(kSpecName).get();

    bridge_.CompleteNextAddSpec(zx::error(ZX_ERR_ALREADY_EXISTS));
    ASSERT_TRUE(result2.has_value());
    EXPECT_TRUE(result2->is_ok());
    EXPECT_EQ(first_spec, composite_node_spec_manager_->specs().at(kSpecName).get());
  }

  // Two overlapping conflicting AddSpec calls: first succeeds with ZX_OK, second gets
  // ZX_ERR_ALREADY_EXISTS from DriverIndex -> second returns kAlreadyExists (not
  // kDriverIndexFailure) and preserves the first spec.
  {
    constexpr char kSpecName[] = "overlapping_conflicting";
    const std::vector<fdf::ParentSpec2> different_parents{
        MakeParentSpec({fdf::MakeAcceptBindRule("b", 20u)}, {fdf::MakeProperty2("a", 1u)}),
    };
    std::optional<fit::result<fdf::CompositeNodeSpecError>> result1;
    std::optional<fit::result<fdf::CompositeNodeSpecError>> result2;
    StartAddSpec(allocator, kSpecName, base_parents, "",
                 [&result1](auto result) { result1 = result; });
    StartAddSpec(allocator, kSpecName, different_parents, "",
                 [&result2](auto result) { result2 = result; });
    ASSERT_EQ(2u, bridge_.pending_add_spec_count());

    bridge_.CompleteNextAddSpec(zx::ok());
    ASSERT_TRUE(result1.has_value());
    EXPECT_TRUE(result1->is_ok());
    const driver_manager::CompositeNodeSpec* first_spec =
        composite_node_spec_manager_->specs().at(kSpecName).get();

    bridge_.CompleteNextAddSpec(zx::error(ZX_ERR_ALREADY_EXISTS));
    ASSERT_TRUE(result2.has_value());
    ASSERT_TRUE(result2->is_error());
    EXPECT_EQ(fdf::CompositeNodeSpecError::kAlreadyExists, result2->error_value());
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
