// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/pci/drivers/pci/composite.h"

#include <lib/driver/component/cpp/composite_node_spec.h>
#include <lib/driver/component/cpp/node_add_args.h>

#include <cstdio>
#include <string>

#include <bind/fuchsia/acpi/cpp/bind.h>
#include <bind/fuchsia/cpp/bind.h>
#include <bind/fuchsia/pci/cpp/bind.h>

namespace pci {

fuchsia_driver_framework::CompositeNodeSpec CreateCompositeNodeSpec(const CompositeInfo& info) {
  uint32_t kPciBindTopo = PackPciBindTopo(info.bus_id, info.dev_id, info.func_id);

  const std::vector<fuchsia_driver_framework::BindRule2> kPciBindRules = {
      fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.pci.Service"),
      fdf::MakeAcceptBindRule(bind_fuchsia::PCI_VID, info.vendor_id),
      fdf::MakeAcceptBindRule(bind_fuchsia::PCI_DID, info.device_id),
      fdf::MakeAcceptBindRule(bind_fuchsia::PCI_CLASS, info.class_id),
      fdf::MakeAcceptBindRule(bind_fuchsia::PCI_SUBCLASS, info.subclass),
      fdf::MakeAcceptBindRule(bind_fuchsia::PCI_INTERFACE, info.program_interface),
      fdf::MakeAcceptBindRule(bind_fuchsia::PCI_TOPO, kPciBindTopo),
      fdf::MakeAcceptBindRule(bind_fuchsia_pci::SEGMENT, info.segment_group),
  };

  const std::vector<fuchsia_driver_framework::NodeProperty2> kPciBindProperties = {
      fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.pci.Service"),
      fdf::MakeProperty2(bind_fuchsia::PCI_VID, info.vendor_id),
      fdf::MakeProperty2(bind_fuchsia::PCI_DID, info.device_id),
      fdf::MakeProperty2(bind_fuchsia::PCI_CLASS, info.class_id),
      fdf::MakeProperty2(bind_fuchsia::PCI_SUBCLASS, info.subclass),
      fdf::MakeProperty2(bind_fuchsia::PCI_INTERFACE, info.program_interface),
      fdf::MakeProperty2(bind_fuchsia::PCI_TOPO, kPciBindTopo),
      fdf::MakeProperty2(bind_fuchsia_pci::VID, info.vendor_id),
      fdf::MakeProperty2(bind_fuchsia_pci::DID, info.device_id),
      fdf::MakeProperty2(bind_fuchsia_pci::CLASS, info.class_id),
      fdf::MakeProperty2(bind_fuchsia_pci::SUBCLASS, info.subclass),
      fdf::MakeProperty2(bind_fuchsia_pci::INTERFACE, info.program_interface),
      fdf::MakeProperty2(bind_fuchsia_pci::TOPO, kPciBindTopo),
      fdf::MakeProperty2(bind_fuchsia_pci::SEGMENT, info.segment_group),
  };

  std::vector<fuchsia_driver_framework::ParentSpec2> parents;
  parents.push_back(fuchsia_driver_framework::ParentSpec2{{
      .bind_rules = kPciBindRules,
      .properties = kPciBindProperties,
  }});

  if (info.has_acpi) {
    // acpi doesn't publish a segment property on PCI device nodes, so the ACPI parent can only
    // match by PCI_TOPO and is ambiguous across segments on multi-segment systems.
    const std::vector<fuchsia_driver_framework::BindRule2> kAcpiBindRules = {
        fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.acpi.Service"),
        fdf::MakeAcceptBindRule(bind_fuchsia_acpi::BUS_TYPE, bind_fuchsia_acpi::BUS_TYPE_PCI),
        fdf::MakeAcceptBindRule(bind_fuchsia::PCI_TOPO, kPciBindTopo),
    };

    const std::vector<fuchsia_driver_framework::NodeProperty2> kAcpiBindProperties = {
        fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.acpi.Service"),
        fdf::MakeProperty2(bind_fuchsia_acpi::BUS_TYPE, bind_fuchsia_acpi::BUS_TYPE_PCI),
        fdf::MakeProperty2(bind_fuchsia::PCI_TOPO, kPciBindTopo),
        fdf::MakeProperty2(bind_fuchsia_pci::TOPO, kPciBindTopo),
    };

    parents.push_back(fuchsia_driver_framework::ParentSpec2{{
        .bind_rules = kAcpiBindRules,
        .properties = kAcpiBindProperties,
    }});
  }

  char name[sizeof("0000_00_00_0")];
  snprintf(name, sizeof(name), "%04x_%02x_%02x_%01x", info.segment_group, info.bus_id, info.dev_id,
           info.func_id);
  return fuchsia_driver_framework::CompositeNodeSpec{{
      .name = std::string(name),
      .parents2 = std::move(parents),
  }};
}

}  // namespace pci
