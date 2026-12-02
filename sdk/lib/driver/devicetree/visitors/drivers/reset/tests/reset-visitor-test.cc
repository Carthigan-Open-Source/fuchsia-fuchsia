// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "../reset-visitor.h"

#include <lib/driver/component/cpp/composite_node_spec.h>
#include <lib/driver/component/cpp/node_properties.h>
#include <lib/driver/devicetree/testing/visitor-test-helper.h>
#include <lib/driver/devicetree/visitors/default/bind-property/bind-property.h>
#include <lib/driver/devicetree/visitors/registry.h>

#include <bind/fuchsia/cpp/bind.h>
#include <gtest/gtest.h>

#include "dts/resets.h"

namespace reset_dt {

class ResetVisitorTester : public fdf_devicetree::testing::VisitorTestHelper<ResetVisitor> {
 public:
  ResetVisitorTester(std::string_view dtb_path)
      : fdf_devicetree::testing::VisitorTestHelper<ResetVisitor>(dtb_path, "ResetVisitorTest") {}
};

TEST(ResetVisitorTest, TestResetProperty) {
  fdf_devicetree::VisitorRegistry visitors;
  ASSERT_TRUE(
      visitors.RegisterVisitor(std::make_unique<fdf_devicetree::BindPropertyVisitor>()).is_ok());
  auto tester = std::make_unique<ResetVisitorTester>("/pkg/test-data/resets.dtb");
  ResetVisitorTester* reset_tester = tester.get();
  ASSERT_TRUE(visitors.RegisterVisitor(std::move(tester)).is_ok());

  ASSERT_EQ(ZX_OK, reset_tester->manager()->Walk(visitors).status_value());
  ASSERT_TRUE(reset_tester->DoPublish().is_ok());

  auto mgr_requests = reset_tester->GetCompositeNodeSpecs("test-device");
  ASSERT_EQ(1lu, mgr_requests.size());
  auto mgr_request = mgr_requests[0];
  const auto& parents = mgr_request.parents2();
  ASSERT_EQ(parents->size(), 4u);

  std::optional<uint32_t> reset0_global_id;
  std::optional<uint32_t> reset1_global_id;
  std::optional<uint32_t> reset2_global_id;

  std::vector<fuchsia_hardware_platform_bus::Node> pbus_nodes =
      reset_tester->GetPbusNodes("reset-controller");
  for (const auto& node : pbus_nodes) {
    bool is_first = node.name()->find("first-reset-controller") != std::string::npos;
    bool is_second = node.name()->find("second-reset-controller") != std::string::npos;
    if (!is_first && !is_second) {
      continue;
    }
    auto metadata = node.metadata();

    // Test metadata properties.
    ASSERT_TRUE(metadata);
    ASSERT_EQ(1lu, metadata->size());
    std::vector<uint8_t> metadata_blob = std::move(*(*metadata)[0].data());
    fit::result decoded =
        fidl::Unpersist<fuchsia_hardware_reset::Metadata>(cpp20::span(metadata_blob));
    ASSERT_TRUE(decoded.is_ok());
    ASSERT_TRUE(decoded->controller_id());
    ASSERT_TRUE(decoded->resets());
    if (is_first) {
      ASSERT_EQ(1lu, decoded->resets()->size());
      ASSERT_TRUE((*decoded->resets())[0].reset_id());
      EXPECT_EQ(0u, *(*decoded->resets())[0].reset_id());
      ASSERT_TRUE((*decoded->resets())[0].id());
      reset0_global_id = *(*decoded->resets())[0].id();
    } else {
      ASSERT_EQ(2lu, decoded->resets()->size());
      ASSERT_TRUE((*decoded->resets())[0].reset_id());
      EXPECT_EQ(static_cast<uint32_t>(RESET_ID_1), *(*decoded->resets())[0].reset_id());
      ASSERT_TRUE((*decoded->resets())[0].id());
      reset1_global_id = *(*decoded->resets())[0].id();
      ASSERT_TRUE((*decoded->resets())[1].reset_id());
      EXPECT_EQ(static_cast<uint32_t>(RESET_ID_2), *(*decoded->resets())[1].reset_id());
      ASSERT_TRUE((*decoded->resets())[1].id());
      reset2_global_id = *(*decoded->resets())[1].id();
    }
  }

  // Make sure we found and parsed both controllers and got distinct global IDs.
  ASSERT_TRUE(reset0_global_id);
  ASSERT_TRUE(reset1_global_id);
  ASSERT_TRUE(reset2_global_id);
  EXPECT_NE(*reset0_global_id, *reset1_global_id);
  EXPECT_NE(*reset0_global_id, *reset2_global_id);
  EXPECT_NE(*reset1_global_id, *reset2_global_id);

  // Parent 0 - pdev, ignore
  // Parent 1 - Reset with only one reset-cell, RESET_ID defaults to 0
  EXPECT_TRUE(fdf_devicetree::testing::CheckHasBindRules(
      {{
          fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.reset.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::ID, *reset0_global_id),
      }},
      (*parents)[1].bind_rules(), false));

  EXPECT_TRUE(fdf_devicetree::testing::CheckHasProperties(
      {{
          fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.reset.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, RESET_NAME_0),
      }},
      (*parents)[1].properties(), false));

  // Parent 2 - Reset with multiple reset-cells
  EXPECT_TRUE(fdf_devicetree::testing::CheckHasBindRules(
      {{
          fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.reset.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::ID, *reset1_global_id),
      }},
      (*parents)[2].bind_rules(), false));

  EXPECT_TRUE(fdf_devicetree::testing::CheckHasProperties(
      {{
          fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.reset.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, RESET_NAME_1),
      }},
      (*parents)[2].properties(), false));

  // Parent 3 - Reset with multiple reset-cells
  EXPECT_TRUE(fdf_devicetree::testing::CheckHasBindRules(
      {{
          fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.reset.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::ID, *reset2_global_id),
      }},
      (*parents)[3].bind_rules(), false));

  EXPECT_TRUE(fdf_devicetree::testing::CheckHasProperties(
      {{
          fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.reset.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, RESET_NAME_2),
      }},
      (*parents)[3].properties(), false));
}

TEST(ResetVisitorTest, TestResetPropertyNoNames) {
  fdf_devicetree::VisitorRegistry visitors;
  ASSERT_TRUE(
      visitors.RegisterVisitor(std::make_unique<fdf_devicetree::BindPropertyVisitor>()).is_ok());
  auto tester = std::make_unique<ResetVisitorTester>("/pkg/test-data/resets-no-names.dtb");
  ResetVisitorTester* reset_tester = tester.get();
  ASSERT_TRUE(visitors.RegisterVisitor(std::move(tester)).is_ok());

  ASSERT_NE(ZX_OK, reset_tester->manager()->Walk(visitors).status_value());
}

TEST(ResetVisitorTest, TestResetPropertyNamesMismatch) {
  fdf_devicetree::VisitorRegistry visitors;
  ASSERT_TRUE(
      visitors.RegisterVisitor(std::make_unique<fdf_devicetree::BindPropertyVisitor>()).is_ok());
  auto tester = std::make_unique<ResetVisitorTester>("/pkg/test-data/resets-name-mismatch.dtb");
  ResetVisitorTester* reset_tester = tester.get();
  ASSERT_TRUE(visitors.RegisterVisitor(std::move(tester)).is_ok());

  ASSERT_NE(ZX_OK, reset_tester->manager()->Walk(visitors).status_value());
}

}  // namespace reset_dt
