// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.platform.bus/cpp/driver/fidl.h>
#include <fidl/fuchsia.hardware.platform.bus/cpp/fidl.h>
#include <lib/ddk/debug.h>
#include <lib/ddk/device.h>
#include <lib/driver/component/cpp/composite_node_spec.h>
#include <lib/driver/component/cpp/node_add_args.h>

#include <bind/fuchsia/cpp/bind.h>
#include <soc/aml-common/aml-registers.h>
#include <soc/aml-meson/g12b-clk.h>
#include <soc/aml-t931/t931-hw.h>

#include "sherlock.h"

namespace sherlock {
namespace fpbus = fuchsia_hardware_platform_bus;

static const std::vector<fpbus::Mmio> sherlock_nna_mmios{
    {{
        .base = T931_NNA_BASE,
        .length = T931_NNA_LENGTH,
    }},
    {{
        .base = T931_NNA_SRAM_BASE,
        .length = T931_NNA_SRAM_LENGTH,
    }},
};

static const std::vector<fpbus::Bti> nna_btis{
    {{
        .iommu_id = 0,
        .bti_id = BTI_NNA,
    }},
};

static const std::vector<fpbus::Irq> nna_irqs{
    {{
        .irq = fpbus::IrqSpec::WithIrq(T931_NNA_IRQ),
        .mode = fpbus::ZirconInterruptMode::kLevelHigh,
    }},
};

static uint64_t s_external_sram_phys_base = T931_NNA_SRAM_BASE;

static const std::vector<fpbus::Metadata> nna_metadata{
    {{
        .id = "0",
        .data = std::vector<uint8_t>(reinterpret_cast<const uint8_t*>(&s_external_sram_phys_base),
                                     reinterpret_cast<const uint8_t*>(&s_external_sram_phys_base) +
                                         sizeof(s_external_sram_phys_base)),
    }},
};

static const fpbus::Node nna_dev = []() {
  fpbus::Node dev = {};
  dev.name() = "nna-ff100000";
  dev.mmio() = sherlock_nna_mmios;
  dev.bti() = nna_btis;
  dev.irq() = nna_irqs;
  dev.metadata() = nna_metadata;
  dev.properties() = std::vector{
      fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "amlogic,nna"),
  };
  return dev;
}();

zx_status_t Sherlock::NnaInit() {
  fidl::Arena<> fidl_arena;
  fdf::Arena arena('NNA_');

  auto aml_nna_register_reset_node = fuchsia_driver_framework::ParentSpec2{{
      .bind_rules = {
          fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::NAME, aml_registers::REGISTER_NNA_RESET_LEVEL2),
      },
      .properties = {
          fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, "nna-reset"),
      },
  }};

  auto aml_nna_register_memory_pd_node = fuchsia_driver_framework::ParentSpec2{{
      .bind_rules = {
          fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::NAME, aml_registers::REGISTER_NNA_MEMORY_PD),
      },
      .properties = {
          fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, "register-memory-pd"),
      },
  }};

  auto aml_nna_register_ao_rti_node = fuchsia_driver_framework::ParentSpec2{{
      .bind_rules = {
          fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::NAME, aml_registers::REGISTER_NNA_AO_RTI),
      },
      .properties = {
          fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.registers.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, "register-ao-rti"),
      },
  }};

  auto aml_nna_clock_core_node = fuchsia_driver_framework::ParentSpec2{{
      .bind_rules = {
          fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.clock.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::ID, g12b_clk::G12B_CLK_NNA_CORE),
      },
      .properties = {
          fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.clock.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, "clock-core"),
      },
  }};

  auto aml_nna_clock_axi_node = fuchsia_driver_framework::ParentSpec2{{
      .bind_rules = {
          fdf::MakeAcceptBindRule(bind_fuchsia::SERVICE, "fuchsia.hardware.clock.Service"),
          fdf::MakeAcceptBindRule(bind_fuchsia::ID, g12b_clk::G12B_CLK_NNA_AXI),
      },
      .properties = {
          fdf::MakeProperty2(bind_fuchsia::SERVICE, "fuchsia.hardware.clock.Service"),
          fdf::MakeProperty2(bind_fuchsia::NAME, "clock-axi"),
      },
  }};

  auto aml_nna_composite_spec = fuchsia_driver_framework::CompositeNodeSpec{{
      .name = "aml-nna",
      .parents2 = {{
          aml_nna_register_reset_node,
          aml_nna_register_memory_pd_node,
          aml_nna_register_ao_rti_node,
          aml_nna_clock_core_node,
          aml_nna_clock_axi_node,
      }},
  }};

  fdf::WireUnownedResult result = pbus_.buffer(arena)->AddCompositeNodeSpec(
      fidl::ToWire(fidl_arena, nna_dev), fidl::ToWire(fidl_arena, aml_nna_composite_spec));

  if (!result.ok()) {
    zxlogf(ERROR, "%s: AddCompositeNodeSpec Nna(nna_dev) request failed: %s", __func__,
           result.FormatDescription().data());
    return result.status();
  }
  if (result->is_error()) {
    zxlogf(ERROR, "%s: AddCompositeNodeSpec Nna(nna_dev) failed: %s", __func__,
           zx_status_get_string(result->error_value()));
    return result->error_value();
  }
  return ZX_OK;
}

}  // namespace sherlock
