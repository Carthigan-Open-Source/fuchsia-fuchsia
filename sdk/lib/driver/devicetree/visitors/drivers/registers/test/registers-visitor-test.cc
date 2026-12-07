// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "../registers-visitor.h"

#include <lib/driver/component/cpp/composite_node_spec.h>
#include <lib/driver/component/cpp/node_properties.h>
#include <lib/driver/devicetree/testing/visitor-test-helper.h>
#include <lib/driver/devicetree/visitors/default/bind-property/bind-property.h>
#include <lib/driver/devicetree/visitors/default/mmio/mmio.h>
#include <lib/driver/devicetree/visitors/registry.h>

#include <algorithm>
#include <format>
#include <string>

#include <bind/fuchsia/cpp/bind.h>
#include <gtest/gtest.h>

#include "dts/registers.h"

namespace registers_dt {

class RegistersVisitorTester : public fdf_devicetree::testing::VisitorTestHelper<RegistersVisitor> {
 public:
  RegistersVisitorTester(std::string_view dtb_path)
      : fdf_devicetree::testing::VisitorTestHelper<RegistersVisitor>(dtb_path,
                                                                     "RegistersVisitorTest") {}
};

TEST(RegistersVisitorTest, TestRegistersProperty) {
  fdf_devicetree::VisitorRegistry visitors;
  ASSERT_TRUE(
      visitors.RegisterVisitor(std::make_unique<fdf_devicetree::BindPropertyVisitor>()).is_ok());
  ASSERT_TRUE(visitors.RegisterVisitor(std::make_unique<fdf_devicetree::MmioVisitor>()).is_ok());

  auto tester = std::make_unique<RegistersVisitorTester>("/pkg/test-data/registers.dtb");
  RegistersVisitorTester* registers_tester = tester.get();
  ASSERT_TRUE(visitors.RegisterVisitor(std::move(tester)).is_ok());

  ASSERT_EQ(ZX_OK, registers_tester->manager()->Walk(visitors).status_value());
  ASSERT_TRUE(registers_tester->DoPublish().is_ok());

  auto usb0_dt_nodes = registers_tester->GetDevicetreeNodes("usb@0");
  ASSERT_EQ(1lu, usb0_dt_nodes.size());
  const std::string usb0_reset_name = std::format("{}-0", usb0_dt_nodes[0]->id());

  auto usb100_dt_nodes = registers_tester->GetDevicetreeNodes("usb@100");
  ASSERT_EQ(1lu, usb100_dt_nodes.size());
  const std::string usb100_reset_name = std::format("{}-0", usb100_dt_nodes[0]->id());
  const std::string usb100_reset2_name = std::format("{}-1", usb100_dt_nodes[0]->id());

  auto usb200_dt_nodes = registers_tester->GetDevicetreeNodes("usb@200");
  ASSERT_EQ(1lu, usb200_dt_nodes.size());
  const std::string usb200_reset_name = std::format("{}-0", usb200_dt_nodes[0]->id());

  EXPECT_NE(usb100_reset_name, usb100_reset2_name);
  EXPECT_NE(usb100_reset_name, usb200_reset_name);

  // Check "usb-0" (no register-names: omits fuchsia.NAME property)
  {
    auto specs = registers_tester->GetCompositeNodeSpecs("usb-0");
    ASSERT_EQ(1lu, specs.size());
    auto mgr_request = specs[0];
    ASSERT_TRUE(mgr_request.parents2().has_value());
    ASSERT_EQ(2lu, mgr_request.parents2()->size());

    EXPECT_TRUE(fdf_devicetree::testing::CheckHasBindRules(
        {{fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::NAME, usb0_reset_name)}},
        (*mgr_request.parents2())[1].bind_rules(), false));
    EXPECT_TRUE(fdf_devicetree::testing::CheckHasProperties(
        {{
            fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
        }},
        (*mgr_request.parents2())[1].properties(), false));
  }

  // Check "usb-100"
  {
    auto specs = registers_tester->GetCompositeNodeSpecs("usb-100");
    ASSERT_EQ(1lu, specs.size());
    auto mgr_request = specs[0];
    ASSERT_TRUE(mgr_request.parents2().has_value());
    ASSERT_EQ(3lu, mgr_request.parents2()->size());

    EXPECT_TRUE(fdf_devicetree::testing::CheckHasBindRules(
        {{fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::NAME, usb100_reset_name)}},
        (*mgr_request.parents2())[1].bind_rules(), false));
    EXPECT_TRUE(fdf_devicetree::testing::CheckHasProperties(
        {{fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, REGISTER_NAME3)}},
        (*mgr_request.parents2())[1].properties(), false));

    EXPECT_TRUE(fdf_devicetree::testing::CheckHasBindRules(
        {{fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::NAME, usb100_reset2_name)}},
        (*mgr_request.parents2())[2].bind_rules(), false));
    EXPECT_TRUE(fdf_devicetree::testing::CheckHasProperties(
        {{fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, REGISTER_NAME4)}},
        (*mgr_request.parents2())[2].properties(), false));
  }

  // Check "usb-200": shares REGISTER_NAME3 on &reset with usb-100 and repeats it twice.
  // It must get its own distinct parent spec (merged once for the two entries) with
  // bind_properties fuchsia.NAME == REGISTER_NAME3 and a distinct internal bind rule name.
  {
    auto specs = registers_tester->GetCompositeNodeSpecs("usb-200");
    ASSERT_EQ(1lu, specs.size());
    auto mgr_request = specs[0];
    ASSERT_TRUE(mgr_request.parents2().has_value());
    ASSERT_EQ(2lu, mgr_request.parents2()->size());

    EXPECT_TRUE(fdf_devicetree::testing::CheckHasBindRules(
        {{fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::NAME, usb200_reset_name)}},
        (*mgr_request.parents2())[1].bind_rules(), false));
    EXPECT_TRUE(fdf_devicetree::testing::CheckHasProperties(
        {{fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, REGISTER_NAME3)}},
        (*mgr_request.parents2())[1].properties(), false));
  }

  // Check "register-controller-ffffa000"
  {
    auto nodes = registers_tester->GetPbusNodes("register-controller-ffffa000");
    ASSERT_EQ(1lu, nodes.size());
    auto& node = nodes[0];
    auto metadata = node.metadata();

    // Test metadata properties.
    ASSERT_TRUE(metadata);
    ASSERT_EQ(1lu, metadata->size());
    std::vector<uint8_t> metadata_blob = std::move(*(*metadata)[0].data());
    fit::result decoded =
        fidl::Unpersist<fuchsia_hardware_registers::Metadata>(cpp20::span(metadata_blob));
    ASSERT_TRUE(decoded.is_ok());
    ASSERT_TRUE((*decoded).registers());
    auto& registers = *(*decoded).registers();

    ASSERT_EQ(registers.size(), 3u);

    // Check "usb-0" register
    auto reg_usb0_iter = std::find_if(registers.begin(), registers.end(), [&](const auto& reg) {
      return reg.name() == usb0_reset_name;
    });
    ASSERT_NE(reg_usb0_iter, registers.end());
    const auto& reg_usb0 = *reg_usb0_iter;

    ASSERT_TRUE(reg_usb0.masks());
    auto& masks_usb0 = *reg_usb0.masks();
    ASSERT_EQ(masks_usb0.size(), 2u);
    EXPECT_EQ(masks_usb0[0].mmio_offset(), REGISTER_OFFSET1);
    EXPECT_EQ(masks_usb0[1].mmio_offset(), REGISTER_OFFSET2);
    EXPECT_EQ(masks_usb0[0].count(), 1);
    EXPECT_EQ(masks_usb0[1].count(), 1);
    // REGISTER_LENGTH1 is 1 byte. Therefore mask will be R8.
    EXPECT_EQ(masks_usb0[0].mask()->r8().value(), static_cast<uint8_t>(REGISTER_MASK1));
    // REGISTER_LENGTH2 is 8 bytes. Therefore mask will be R64.
    uint64_t mask2 =
        static_cast<uint32_t>(REGISTER_MASK2_0) | (static_cast<uint64_t>(REGISTER_MASK2_1) << 32);
    EXPECT_EQ(masks_usb0[1].mask()->r64().value(), mask2);
    EXPECT_EQ(masks_usb0[0].overlap_check_on(), true);
    EXPECT_EQ(masks_usb0[1].overlap_check_on(), true);

    // Check usb-100's REGISTER_NAME3 register
    auto reg_usb100_iter = std::find_if(registers.begin(), registers.end(), [&](const auto& reg) {
      return reg.name() == usb100_reset_name;
    });
    ASSERT_NE(reg_usb100_iter, registers.end());
    const auto& reg_usb100 = *reg_usb100_iter;

    ASSERT_TRUE(reg_usb100.masks());
    auto& masks_usb100 = *reg_usb100.masks();
    ASSERT_EQ(masks_usb100.size(), 1u);
    EXPECT_EQ(masks_usb100[0].mmio_offset(), REGISTER_OFFSET3);
    EXPECT_EQ(masks_usb100[0].count(), 1);
    // REGISTER_LENGTH3 is 4 bytes. Therefore mask will be R32.
    EXPECT_EQ(masks_usb100[0].mask()->r32().value(), static_cast<uint32_t>(REGISTER_MASK3));
    EXPECT_EQ(masks_usb100[0].overlap_check_on(), true);

    // Check usb-200's REGISTER_NAME3 register (separate entry from usb-100, with 2 merged masks)
    auto reg_usb200_iter = std::find_if(registers.begin(), registers.end(), [&](const auto& reg) {
      return reg.name() == usb200_reset_name;
    });
    ASSERT_NE(reg_usb200_iter, registers.end());
    const auto& reg_usb200 = *reg_usb200_iter;

    ASSERT_TRUE(reg_usb200.masks());
    auto& masks_usb200 = *reg_usb200.masks();
    ASSERT_EQ(masks_usb200.size(), 2u);
    EXPECT_EQ(masks_usb200[0].mmio_offset(), REGISTER_OFFSET5);
    EXPECT_EQ(masks_usb200[1].mmio_offset(), REGISTER_OFFSET6);
    EXPECT_EQ(masks_usb200[0].count(), 1);
    EXPECT_EQ(masks_usb200[1].count(), 1);
    EXPECT_EQ(masks_usb200[0].mask()->r32().value(), static_cast<uint32_t>(REGISTER_MASK5));
    EXPECT_EQ(masks_usb200[1].mask()->r32().value(), static_cast<uint32_t>(REGISTER_MASK6));
    EXPECT_EQ(masks_usb200[0].overlap_check_on(), true);
    EXPECT_EQ(masks_usb200[1].overlap_check_on(), true);
  }

  // Check "register-controller-ffffb000"
  {
    auto nodes = registers_tester->GetPbusNodes("register-controller-ffffb000");
    ASSERT_EQ(1lu, nodes.size());
    auto& node = nodes[0];
    auto metadata = node.metadata();

    // Test metadata properties.
    ASSERT_TRUE(metadata);
    ASSERT_EQ(1lu, metadata->size());
    std::vector<uint8_t> metadata_blob = std::move(*(*metadata)[0].data());
    fit::result decoded =
        fidl::Unpersist<fuchsia_hardware_registers::Metadata>(cpp20::span(metadata_blob));
    ASSERT_TRUE(decoded.is_ok());
    ASSERT_TRUE((*decoded).registers());
    auto& registers = *(*decoded).registers();

    ASSERT_EQ(registers.size(), 1u);
    EXPECT_EQ(registers[0].name(), usb100_reset2_name);
    ASSERT_TRUE(registers[0].masks());
    auto& masks = *registers[0].masks();
    ASSERT_EQ(masks.size(), 1u);
    EXPECT_EQ(masks[0].mmio_offset(), REGISTER_OFFSET4);
    EXPECT_EQ(masks[0].count(), 1);
    // REGISTER_LENGTH4 is 2 bytes. Therefore mask will be R16.
    EXPECT_EQ(masks[0].mask()->r16().value(), static_cast<uint16_t>(REGISTER_MASK4));
    EXPECT_EQ(masks[0].overlap_check_on(), false);
  }
}

}  // namespace registers_dt
