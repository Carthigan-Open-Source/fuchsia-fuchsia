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
inline constexpr char REGISTER_DISPLAY_HIU[] = "display_hiu";
inline constexpr char REGISTER_NNA_AO_RTI[] = "nna_ao_rti";
inline constexpr char REGISTER_USB_PHY_AO_RTI[] = "usb_phy_ao_rti";
inline constexpr char REGISTER_VDEC_AO_RTI[] = "vdec_ao_rti";
inline constexpr char REGISTER_DISPLAY_AO_RTI[] = "display_ao_rti";

struct MaskEntry32 {
  uint32_t value;
  uint64_t mmio_offset;
  uint32_t count = 1;

  template <typename MaskType>
    requires requires(uint32_t v, uint64_t o, uint32_t c) {
      MaskType{.value = v, .mmio_offset = o, .count = c};
    }
  constexpr operator MaskType() const {
    return MaskType{
        .value = value,
        .mmio_offset = mmio_offset,
        .count = count,
    };
  }
};

// Shared AO-RTI power domain register offsets.
constexpr uint32_t AO_RTI_GEN_PWR_SLEEP0_OFFSET = 0x3au << 2u;
constexpr uint32_t AO_RTI_GEN_PWR_ISO0_OFFSET = 0x3bu << 2u;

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

// REGISTER_USB_PHY_AO_RTI constants
constexpr uint32_t USB_COMB_AO_RTI_MASK = 1u << 17u;
constexpr uint32_t PCI_COMB_AO_RTI_MASK = 1u << 18u;
constexpr uint32_t GE2D_AO_RTI_MASK = 1u << 19u;
constexpr uint32_t USB_PHY_AO_RTI_POWER_MASK =
    USB_COMB_AO_RTI_MASK | PCI_COMB_AO_RTI_MASK | GE2D_AO_RTI_MASK;

// REGISTER_NNA_RESET_LEVEL2 constants
constexpr uint32_t NNA_RESET2_LEVEL_MASK = 0x1000;
constexpr uint32_t A5_NNA_RESET1_LEVEL_MASK = 0x8000;

// REGISTER_NNA_AO_RTI constants
constexpr uint32_t T931_NNA_AO_RTI_MASK = 0x3'0000;
constexpr uint32_t S905D3_NNA_AO_RTI_MASK = 0x1'0000;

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

// REGISTER_VDEC_AO_RTI constants
constexpr uint32_t VDEC_AO_RTI_VDEC1_SLEEP_G12_MASK = 0xc;
constexpr uint32_t VDEC_AO_RTI_HEVC_SLEEP_G12_MASK = 0xc0;
constexpr uint32_t VDEC_AO_RTI_SLEEP_G12_MASK =
    VDEC_AO_RTI_VDEC1_SLEEP_G12_MASK | VDEC_AO_RTI_HEVC_SLEEP_G12_MASK;
constexpr uint32_t VDEC_AO_RTI_VDEC1_ISO_G12_MASK = 0xc0;
constexpr uint32_t VDEC_AO_RTI_HEVC_ISO_G12_MASK = 0xc00;
constexpr uint32_t VDEC_AO_RTI_ISO_G12_MASK =
    VDEC_AO_RTI_VDEC1_ISO_G12_MASK | VDEC_AO_RTI_HEVC_ISO_G12_MASK;
constexpr uint32_t VDEC_AO_RTI_VDEC1_SM1_MASK = 0x2;
constexpr uint32_t VDEC_AO_RTI_HEVC_SM1_MASK = 0x4;
constexpr uint32_t VDEC_AO_RTI_SM1_MASK = VDEC_AO_RTI_VDEC1_SM1_MASK | VDEC_AO_RTI_HEVC_SM1_MASK;

// REGISTER_DISPLAY_HIU constants
constexpr uint32_t HHI_MIPI_CNTL0_OFFSET = 0x00u << 2u;
constexpr uint32_t HHI_VPU_MEM_PD_REG0_OFFSET = 0x41u << 2u;
constexpr uint32_t HHI_VIID_CLK_DIV_OFFSET = 0x4au << 2u;
constexpr uint32_t HHI_VPU_MEM_PD_REG2_OFFSET = 0x4du << 2u;
constexpr uint32_t HHI_VID_CLK_DIV_OFFSET = 0x59u << 2u;
constexpr uint32_t HHI_VID_CLK_CNTL_OFFSET = 0x5fu << 2u;
constexpr uint32_t HHI_VID_CLK_CNTL2_OFFSET = 0x65u << 2u;
constexpr uint32_t HHI_VID_PLL_CLK_DIV_OFFSET = 0x68u << 2u;
constexpr uint32_t HHI_VPU_CLK_CNTL_OFFSET = 0x6fu << 2u;
constexpr uint32_t HHI_HDMI_CLK_CNTL_OFFSET = 0x73u << 2u;
constexpr uint32_t HHI_VAPBCLK_CNTL_OFFSET = 0x7du << 2u;
constexpr uint32_t HHI_VPU_CLKB_CNTL_OFFSET = 0x83u << 2u;
constexpr uint32_t HHI_VDIN_MEAS_CLK_CNTL_OFFSET = 0x94u << 2u;
constexpr uint32_t HHI_VDAC_CNTL0_G12A_OFFSET = 0xbbu << 2u;
constexpr uint32_t HHI_HDMI_PLL_CNTL0_OFFSET = 0xc8u << 2u;
constexpr uint32_t HHI_HDMI_PHY_CNTL0_OFFSET = 0xe8u << 2u;
constexpr uint32_t HHI_HDMI_PHY_CNTL3_OFFSET = 0xebu << 2u;
constexpr uint32_t HHI_HDMI_PHY_CNTL5_OFFSET = 0xedu << 2u;
constexpr uint32_t DISPLAY_MIPI_CNTL_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_MEM_PD_REG0_HDMI_MASK = 0x0000'ff00;
constexpr uint32_t DISPLAY_VPU_MEM_PD_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_VIID_CLK_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_GCLK_MPEG2_CLK81_MASK = 0x0000'0010;
constexpr uint32_t DISPLAY_VID_CLK_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_VID_PLL_CLK_DIV_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_VPU_CLK_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_HDMI_CLK_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_VAPBCLK_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_DSI_CLK_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_VDAC_CNTL_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_HDMI_PLL_MASK = 0xffff'ffff;
constexpr uint32_t DISPLAY_HDMI_PHY_MASK = 0xffff'ffff;

inline constexpr MaskEntry32 kDisplayHiuMasks[] = {
    {.value = DISPLAY_MIPI_CNTL_MASK, .mmio_offset = HHI_MIPI_CNTL0_OFFSET, .count = 3},
    {.value = DISPLAY_MEM_PD_REG0_HDMI_MASK, .mmio_offset = HHI_MEM_PD_REG0_OFFSET},
    {.value = DISPLAY_VPU_MEM_PD_MASK, .mmio_offset = HHI_VPU_MEM_PD_REG0_OFFSET, .count = 2},
    {.value = DISPLAY_VIID_CLK_MASK, .mmio_offset = HHI_VIID_CLK_DIV_OFFSET, .count = 2},
    {.value = DISPLAY_VPU_MEM_PD_MASK, .mmio_offset = HHI_VPU_MEM_PD_REG2_OFFSET},
    {.value = DISPLAY_GCLK_MPEG2_CLK81_MASK, .mmio_offset = HHI_GCLK_MPEG2_OFFSET},
    {.value = DISPLAY_VID_CLK_MASK, .mmio_offset = HHI_VID_CLK_DIV_OFFSET},
    {.value = DISPLAY_VID_CLK_MASK, .mmio_offset = HHI_VID_CLK_CNTL_OFFSET},
    {.value = DISPLAY_VID_CLK_MASK, .mmio_offset = HHI_VID_CLK_CNTL2_OFFSET},
    {.value = DISPLAY_VID_PLL_CLK_DIV_MASK, .mmio_offset = HHI_VID_PLL_CLK_DIV_OFFSET},
    {.value = DISPLAY_VPU_CLK_MASK, .mmio_offset = HHI_VPU_CLK_CNTL_OFFSET},
    {.value = DISPLAY_HDMI_CLK_MASK, .mmio_offset = HHI_HDMI_CLK_CNTL_OFFSET},
    {.value = DISPLAY_VAPBCLK_MASK, .mmio_offset = HHI_VAPBCLK_CNTL_OFFSET},
    {.value = DISPLAY_VPU_CLK_MASK, .mmio_offset = HHI_VPU_CLKB_CNTL_OFFSET},
    {.value = DISPLAY_DSI_CLK_MASK, .mmio_offset = HHI_VDIN_MEAS_CLK_CNTL_OFFSET, .count = 2},
    {.value = DISPLAY_VDAC_CNTL_MASK, .mmio_offset = HHI_VDAC_CNTL0_G12A_OFFSET, .count = 2},
    {.value = DISPLAY_HDMI_PLL_MASK, .mmio_offset = HHI_HDMI_PLL_CNTL0_OFFSET, .count = 7},
    {.value = DISPLAY_HDMI_PHY_MASK, .mmio_offset = HHI_HDMI_PHY_CNTL0_OFFSET, .count = 2},
    {.value = DISPLAY_HDMI_PHY_MASK, .mmio_offset = HHI_HDMI_PHY_CNTL3_OFFSET},
    {.value = DISPLAY_HDMI_PHY_MASK, .mmio_offset = HHI_HDMI_PHY_CNTL5_OFFSET},
};

// REGISTER_DISPLAY_AO_RTI constants
// AO_RTI_GEN_PWR_SLEEP0 bits read/written by amlogic-display
// (AlwaysOnGeneralPowerSleep in
// src/graphics/display/drivers/amlogic-display/power-regs.h):
//   bit 8: vpu_hdmi_powered_off
//   bit 9: vpu_hdmi_isolation_enabled_s905d2_a311d
constexpr uint32_t DISPLAY_AO_RTI_SLEEP0_MASK = 0x300;

// REGISTER_ISP_RESET constants
constexpr uint32_t ISP_RESET4_MASK = 0x2;

constexpr uint32_t SPICC0_RESET_MASK = 1 << 1;
constexpr uint32_t SPICC1_RESET_MASK = 1 << 6;

}  // namespace aml_registers

#endif  // SRC_DEVICES_LIB_AMLOGIC_INCLUDE_SOC_AML_COMMON_AML_REGISTERS_H_
