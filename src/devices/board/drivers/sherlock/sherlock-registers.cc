// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.platform.bus/cpp/driver/fidl.h>
#include <fidl/fuchsia.hardware.platform.bus/cpp/fidl.h>
#include <fidl/fuchsia.hardware.registers/cpp/fidl.h>
#include <lib/ddk/binding.h>
#include <lib/ddk/debug.h>
#include <lib/ddk/device.h>
#include <lib/ddk/metadata.h>
#include <lib/driver/component/cpp/composite_node_spec.h>
#include <lib/driver/component/cpp/node_add_args.h>

#include <bind/fuchsia/cpp/bind.h>
#include <soc/aml-common/aml-registers.h>

#include "sherlock.h"
#include "src/devices/lib/fidl-metadata/registers.h"

namespace sherlock {
namespace fpbus = fuchsia_hardware_platform_bus;

namespace {

enum MmioMetadataIdx {
  RESET_MMIO,
  HIU_MMIO,
  AO_RTI_MMIO,
#ifdef FACTORY_BUILD
  USB_FACTORY_MMIO,
#endif  // FACTORY_BUILD

  MMIO_COUNT,
};

const std::vector<fpbus::Mmio> registers_mmios = {
    {{
        .base = T931_RESET_BASE,
        .length = T931_RESET_LENGTH,
    }},
    {{
        .base = T931_HIU_BASE,
        .length = T931_HIU_LENGTH,
    }},
    {{
        .base = T931_POWER_DOMAIN_BASE,
        .length = T931_POWER_DOMAIN_LENGTH,
    }},
#ifdef FACTORY_BUILD
    []() {
      fpbus::Mmio ret;
      ret.base() = T931_USB_BASE;
      ret.length() = T931_USB_LENGTH;
      return ret;
    }(),
#endif  // FACTORY_BUILD
};

static const fidl_metadata::registers::Register<uint32_t> kRegisters[]{
    {
        .name = aml_registers::REGISTER_USB_PHY_V2_RESET,
        .mmio_id = RESET_MMIO,
        .masks = {
            {
                .value = aml_registers::USB_RESET1_REGISTER_UNKNOWN_1_MASK |
                         aml_registers::USB_RESET1_REGISTER_UNKNOWN_2_MASK,
                .mmio_offset = T931_RESET1_REGISTER,
            },
            {
                .value = aml_registers::USB_RESET1_LEVEL_MASK,
                .mmio_offset = T931_RESET1_LEVEL,
            },
        },
    },

    {
        .name = aml_registers::REGISTER_NNA_RESET_LEVEL2,
        .mmio_id = RESET_MMIO,
        .masks = {
            {
                .value = aml_registers::NNA_RESET2_LEVEL_MASK,
                .mmio_offset = T931_RESET2_LEVEL,
            },
        },
    },
    {
        .name = aml_registers::REGISTER_MALI_RESET,
        .mmio_id = RESET_MMIO,
        .masks = {
            {
                .value = aml_registers::MALI_RESET0_MASK,
                .mmio_offset = T931_RESET0_MASK,
            },
            {
                .value = aml_registers::MALI_RESET0_MASK,
                .mmio_offset = T931_RESET0_LEVEL,
            },
            {
                .value = aml_registers::MALI_RESET2_MASK,
                .mmio_offset = T931_RESET2_MASK,
            },
            {
                .value = aml_registers::MALI_RESET2_MASK,
                .mmio_offset = T931_RESET2_LEVEL,
            },
        },
    },
    {
        .name = aml_registers::REGISTER_MALI_HIU,
        .mmio_id = HIU_MMIO,
        .masks = {
            {
                .value = aml_registers::MALI_HIU_CLK_CNTL_MASK,
                .mmio_offset = aml_registers::HHI_MALI_CLK_CNTL_OFFSET,
            },
        },
    },

    {
        .name = aml_registers::REGISTER_ISP_RESET,
        .mmio_id = RESET_MMIO,
        .masks = {
            {
                .value = aml_registers::ISP_RESET4_MASK,
                .mmio_offset = T931_RESET4_LEVEL,
            },
        },
    },

    {
        .name = aml_registers::REGISTER_SPICC0_RESET,
        .mmio_id = RESET_MMIO,
        .masks = {
            {
                .value = aml_registers::SPICC0_RESET_MASK,
                .mmio_offset = T931_RESET6_REGISTER,
            },
        },
    },

    {
        .name = aml_registers::REGISTER_NNA_MEMORY_PD,
        .mmio_id = HIU_MMIO,
        .masks = {
            {
                .value = aml_registers::NNA_MEM_PD_MASK,
                .mmio_offset = aml_registers::T931_HHI_NANOQ_MEM_PD_REG0_OFFSET,
            },
            {
                .value = aml_registers::NNA_MEM_PD_MASK,
                .mmio_offset = aml_registers::T931_HHI_NANOQ_MEM_PD_REG1_OFFSET,
            },
        },
    },
    {
        .name = aml_registers::REGISTER_VDEC_HIU,
        .mmio_id = HIU_MMIO,
        .masks = {
            {
                .value = aml_registers::VDEC_GCLK_MPEG1_MASK,
                .mmio_offset = aml_registers::HHI_GCLK_MPEG1_OFFSET,
            },
            {
                .value = aml_registers::VDEC_GCLK_MPEG2_MASK,
                .mmio_offset = aml_registers::HHI_GCLK_MPEG2_OFFSET,
            },
            {
                .value = aml_registers::VDEC_HEVC_CLK_CNTL_MASK,
                .mmio_offset = aml_registers::HHI_HEVC_CLK_CNTL_OFFSET,
            },
        },
    },
    {
        .name = aml_registers::REGISTER_DISPLAY_HIU,
        .mmio_id = HIU_MMIO,
        .masks = {std::begin(aml_registers::kDisplayHiuMasks),
                  std::end(aml_registers::kDisplayHiuMasks)},
    },
    {
        .name = aml_registers::REGISTER_NNA_AO_RTI,
        .mmio_id = AO_RTI_MMIO,
        .masks = {
            {
                .value = aml_registers::T931_NNA_AO_RTI_MASK,
                .mmio_offset = aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
            },
            {
                .value = aml_registers::T931_NNA_AO_RTI_MASK,
                .mmio_offset = aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
            },
        },
    },
    {
        .name = aml_registers::REGISTER_VDEC_AO_RTI,
        .mmio_id = AO_RTI_MMIO,
        .masks = {
            {
                .value = aml_registers::VDEC_AO_RTI_SLEEP_G12_MASK,
                .mmio_offset = aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
            },
            {
                .value = aml_registers::VDEC_AO_RTI_ISO_G12_MASK,
                .mmio_offset = aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
            },
        },
    },
    {
        .name = aml_registers::REGISTER_DISPLAY_AO_RTI,
        .mmio_id = AO_RTI_MMIO,
        .masks = {
            {
                .value = aml_registers::DISPLAY_AO_RTI_SLEEP0_MASK,
                .mmio_offset = aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
            },
        },
    },

#ifdef FACTORY_BUILD
    {
        .name = aml_registers::REGISTER_USB_PHY_FACTORY,
        .mmio_id = USB_FACTORY_MMIO,
        .masks = {
            {
                .value = 0xFFFFFFFF,
                .mmio_offset = 0,
                .count = T931_USB_LENGTH / sizeof(uint32_t),
                .overlap_check_on = false,
            },
        },
    },
#endif  // FACTORY_BUILD
};

}  // namespace

zx_status_t Sherlock::RegistersInit() {
  zx::result metadata = fidl_metadata::registers::RegistersMetadataToFidl(kRegisters);
  if (!metadata.is_ok()) {
    zxlogf(ERROR, "Failed to convert registers to metadata %s", metadata.status_string());
    return metadata.error_value();
  }

  fit::result persisted_metadata = fidl::Persist(metadata.value());
  if (!persisted_metadata.is_ok()) {
    zxlogf(ERROR, "Failed to persist registers metadata: %s",
           persisted_metadata.error_value().FormatDescription().c_str());
    return persisted_metadata.error_value().status();
  }

  std::vector<fpbus::Metadata> registers_metadata{
      {{
          .id = fuchsia_hardware_registers::Metadata::kSerializableName,
          .data = std::move(persisted_metadata.value()),
      }},
  };

  fpbus::Node registers_dev;
  registers_dev.name() = "register-controller-1000";
  registers_dev.mmio() = registers_mmios;
  registers_dev.metadata() = registers_metadata;
  registers_dev.properties() = std::vector{
      fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "fuchsia,registers"),
  };

  fidl::Arena<> fidl_arena;
  fdf::Arena arena('REGI');
  auto composite_spec = fuchsia_driver_framework::wire::CompositeNodeSpec::Builder(arena)
                            .name("register-controller-1000")
                            .Build();

  auto result = pbus_.buffer(arena)->AddCompositeNodeSpec(fidl::ToWire(fidl_arena, registers_dev),
                                                          composite_spec);
  if (!result.ok()) {
    zxlogf(ERROR, "%s: AddCompositeNodeSpec Registers(registers_dev) request failed: %s", __func__,
           result.FormatDescription().data());
    return result.status();
  }
  if (result->is_error()) {
    zxlogf(ERROR, "%s: AddCompositeNodeSpec Registers(registers_dev) failed: %s", __func__,
           zx_status_get_string(result->error_value()));
    return result->error_value();
  }

  return ZX_OK;
}

}  // namespace sherlock
