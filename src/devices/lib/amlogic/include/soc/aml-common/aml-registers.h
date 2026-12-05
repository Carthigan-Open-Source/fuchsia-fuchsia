// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_LIB_AMLOGIC_INCLUDE_SOC_AML_COMMON_AML_REGISTERS_H_
#define SRC_DEVICES_LIB_AMLOGIC_INCLUDE_SOC_AML_COMMON_AML_REGISTERS_H_

#include <cstdint>

namespace aml_registers {

// Register device names (used with fuchsia.NAME).
inline constexpr char REGISTER_USB_PHY_V2_RESET[] = "usb_phy_v2_reset";
inline constexpr char REGISTER_NNA_RESET_LEVEL2[] = "nna_reset_level2";
inline constexpr char REGISTER_MALI_RESET[] = "mali_reset";
inline constexpr char REGISTER_ISP_RESET[] = "isp_reset";
inline constexpr char REGISTER_SPICC0_RESET[] = "spicc0_reset";
inline constexpr char REGISTER_SPICC1_RESET[] = "spicc1_reset";
inline constexpr char REGISTER_USB_PHY_FACTORY[] = "usb_phy_factory";
inline constexpr char REGISTER_USB_PHY_POWER[] = "usb_phy_power";
inline constexpr char REGISTER_NNA_MEMORY_PD[] = "nna_memory_pd";
inline constexpr char REGISTER_MALI_HIU[] = "mali_hiu";
inline constexpr char REGISTER_VDEC_HIU[] = "vdec_hiu";

// REGISTER_USB_PHY_V2_RESET constants
constexpr uint32_t USB_RESET1_REGISTER_UNKNOWN_1_MASK = 0x4;
constexpr uint32_t USB_RESET1_REGISTER_UNKNOWN_2_MASK = 0x1'0000;
constexpr uint32_t USB_RESET1_LEVEL_MASK = 0x3'0000;
constexpr uint32_t A5_USB_RESET0_MASK = 0x10;
constexpr uint32_t A5_USB_RESET0_LEVEL_MASK = 0x100;
constexpr uint32_t A1_USB_RESET1_MASK = 0x10;
constexpr uint32_t A1_USB_RESET1_LEVEL_MASK = 0x40;
constexpr uint32_t USB_RESET1_LEVEL_UNKNOWN_MASK = 0xF << 26;

// REGISTER_USB_PHY_POWER constants
constexpr uint32_t HHI_MEM_PD_REG0_OFFSET = 0x40u << 2;
constexpr uint32_t USB_COMB_PD_MASK = 0x3u << 30;
constexpr uint32_t GE2D_PD_MASK = 0xFFu << 18;
constexpr uint32_t USB_PHY_POWER_MEM_PD_MASK = USB_COMB_PD_MASK | GE2D_PD_MASK;

// REGISTER_NNA_RESET_LEVEL2 constants
constexpr uint32_t NNA_RESET2_LEVEL_MASK = 0x1000;
constexpr uint32_t A5_NNA_RESET1_LEVEL_MASK = 0x8000;

// REGISTER_NNA_MEMORY_PD constants
constexpr uint32_t S905D3_HHI_NANOQ_MEM_PD_REG0_OFFSET = 0x46u << 2;
constexpr uint32_t S905D3_HHI_NANOQ_MEM_PD_REG1_OFFSET = 0x47u << 2;
constexpr uint32_t T931_HHI_NANOQ_MEM_PD_REG0_OFFSET = 0x43u << 2;
constexpr uint32_t T931_HHI_NANOQ_MEM_PD_REG1_OFFSET = 0x44u << 2;
constexpr uint32_t NNA_MEM_PD_MASK = 0xFFFF'FFFF;

// REGISTER_MALI_RESET constants
constexpr uint32_t MALI_RESET0_MASK = 0x100000;
constexpr uint32_t MALI_RESET2_MASK = 0x4000;

// REGISTER_MALI_HIU constants
constexpr uint32_t HHI_MALI_CLK_CNTL_OFFSET = 0x6cu << 2u;
constexpr uint32_t MALI_HIU_CLK_CNTL_MASK = 0x8fff'0fff;

// REGISTER_VDEC_HIU constants
constexpr uint32_t HHI_GCLK_MPEG1_OFFSET = 0x51u << 2u;
constexpr uint32_t HHI_GCLK_MPEG2_OFFSET = 0x52u << 2u;
constexpr uint32_t HHI_HEVC_CLK_CNTL_OFFSET = 0x79u << 2u;
constexpr uint32_t VDEC_GCLK_MPEG1_MASK = 0x0200'3fd4;
constexpr uint32_t VDEC_GCLK_MPEG2_MASK = 0x0200'0000;
constexpr uint32_t VDEC_HEVC_CLK_CNTL_MASK = 0x0f7f'0f7f;

// REGISTER_ISP_RESET constants
constexpr uint32_t ISP_RESET4_MASK = 0x2;

constexpr uint32_t SPICC0_RESET_MASK = 1 << 1;
constexpr uint32_t SPICC1_RESET_MASK = 1 << 6;

}  // namespace aml_registers

#endif  // SRC_DEVICES_LIB_AMLOGIC_INCLUDE_SOC_AML_COMMON_AML_REGISTERS_H_
