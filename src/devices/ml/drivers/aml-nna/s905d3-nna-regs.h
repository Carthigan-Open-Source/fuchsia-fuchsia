// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_ML_DRIVERS_AML_NNA_S905D3_NNA_REGS_H_
#define SRC_DEVICES_ML_DRIVERS_AML_NNA_S905D3_NNA_REGS_H_

#include <zircon/types.h>

#include <soc/aml-common/aml-registers.h>

#include "aml-nna.h"

static aml_nna::AmlNnaDriver::NnaBlock S905d3NnaBlock{
    .nna_power_version = kNnaPowerDomainLegacy,
    .nna_regs = {
        // AO_RTI_GEN_PWR_SLEEP0
        .domain_power_sleep_offset = aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
        // AO_RTI_GEN_PWR_ISO0
        .domain_power_iso_offset = aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,

        // HHI_NANOQ_MEM_PD
        .hhi_mem_pd_reg0_offset = aml_registers::S905D3_HHI_NANOQ_MEM_PD_REG0_OFFSET,
        .hhi_mem_pd_reg1_offset = aml_registers::S905D3_HHI_NANOQ_MEM_PD_REG1_OFFSET,

        // RESET2_LEVEL
        .reset_level2_offset = 0x88,
    },
};

#endif  // SRC_DEVICES_ML_DRIVERS_AML_NNA_S905D3_NNA_REGS_H_
