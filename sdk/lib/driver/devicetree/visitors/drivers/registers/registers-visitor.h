// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef LIB_DRIVER_DEVICETREE_VISITORS_DRIVERS_REGISTERS_REGISTERS_VISITOR_H_
#define LIB_DRIVER_DEVICETREE_VISITORS_DRIVERS_REGISTERS_REGISTERS_VISITOR_H_

#include <fidl/fuchsia.hardware.registers/cpp/fidl.h>
#include <lib/driver/devicetree/visitors/driver-visitor.h>
#include <lib/driver/devicetree/visitors/property-parser.h>

#include <cstdint>
#include <map>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <utility>

#include "lib/driver/devicetree/manager/node.h"

namespace registers_dt {

class RegistersVisitor : public fdf_devicetree::DriverVisitor {
 public:
  static constexpr char kRegisterReference[] = "registers";
  static constexpr char kRegisterCells[] = "#register-cells";
  static constexpr char kRegisterNames[] = "register-names";

  RegistersVisitor();
  zx::result<> Visit(fdf_devicetree::Node& node,
                     const devicetree::PropertyDecoder& decoder) override;
  zx::result<> DriverFinalizeNode(fdf_devicetree::Node& node) override;

 private:
  using RegisterKey = std::pair<fdf_devicetree::NodeID, std::optional<std::string>>;
  using RegisterMap = std::map<RegisterKey, fuchsia_hardware_registers::RegistersMetadataEntry>;
  struct RegisterController {
    std::optional<bool> overlap_check_on;
    RegisterMap registers;
  };

  zx::result<> ParseRegisterChild(fdf_devicetree::Node& child,
                                  fdf_devicetree::ReferenceNode& parent,
                                  fdf_devicetree::PropertyCells specifiers,
                                  const std::optional<std::string>& register_name);

  zx::result<> AddChildNodeSpec(fdf_devicetree::Node& child, std::string_view internal_name,
                                const std::optional<std::string>& register_name);

  std::map<fdf_devicetree::Phandle, RegisterController> register_controllers_;
  std::map<fdf_devicetree::NodeID, uint32_t> child_register_counts_;
  std::unique_ptr<fdf_devicetree::PropertyParser> register_parser_;
};

}  // namespace registers_dt

#endif  // LIB_DRIVER_DEVICETREE_VISITORS_DRIVERS_REGISTERS_REGISTERS_VISITOR_H_
