// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_ML_DRIVERS_AML_NNA_T931_NNA_REGS_H_
#define SRC_DEVICES_ML_DRIVERS_AML_NNA_T931_NNA_REGS_H_

#include <zircon/types.h>

#include <soc/aml-common/aml-registers.h>

#include "aml-nna.h"

static aml_nna::AmlNnaDriver::NnaBlock T931NnaBlock{
    .nna_power_version = kNnaPowerDomainLegacy,
    .nna_regs =
        {
            // AO_RTI_GEN_PWR_SLEEP0
            .domain_power_sleep_offset = 0x3a << 2,
            // AO_RTI_GEN_PWR_ISO0
            .domain_power_iso_offset = 0x3b << 2,
            .domain_power_sleep_bits = (1 << 16) | (1 << 17),
            .domain_power_iso_bits = (1 << 16) | (1 << 17),

            // HHI_NANOQ_MEM_PD
            .hhi_mem_pd_reg0_offset = aml_registers::T931_HHI_NANOQ_MEM_PD_REG0_OFFSET,
            .hhi_mem_pd_reg1_offset = aml_registers::T931_HHI_NANOQ_MEM_PD_REG1_OFFSET,

            // RESET2_LEVEL
            .reset_level2_offset = 0x88,
        },
};

#endif  // SRC_DEVICES_ML_DRIVERS_AML_NNA_T931_NNA_REGS_H_
