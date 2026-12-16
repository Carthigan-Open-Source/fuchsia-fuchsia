// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_AML_USB_PHY_POWER_REGS_H_
#define SRC_DEVICES_USB_DRIVERS_AML_USB_PHY_POWER_REGS_H_

#include <zircon/types.h>

#include <hwreg/bitfields.h>
#include <soc/aml-common/aml-registers.h>

namespace aml_usb_phy {

class AO_RTI_GEN_PWR_SLEEP0 : public hwreg::RegisterBase<AO_RTI_GEN_PWR_SLEEP0, uint32_t> {
 public:
  static constexpr uint32_t kUsbCombBit = 17;
  static constexpr uint32_t kPciCombBit = 18;
  static constexpr uint32_t kGe2dBit = 19;

  DEF_BIT(0, dos_hcodec_power_off);
  DEF_BIT(1, dos_vdec_power_off);
  DEF_BIT(2, dos_hevc_power_off);
  DEF_BIT(3, dos_hevc_encoder_power_off);
  DEF_BIT(8, dos_hdmi_vpu_power_off);
  DEF_BIT(kUsbCombBit, usb_comb_power_off);
  DEF_BIT(kPciCombBit, pci_comb_power_off);
  DEF_BIT(kGe2dBit, ge2d_power_off);
  static auto Get() {
    return hwreg::RegisterAddr<AO_RTI_GEN_PWR_SLEEP0>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET);
  }
};

class AO_RTI_GEN_PWR_ISO0 : public hwreg::RegisterBase<AO_RTI_GEN_PWR_ISO0, uint32_t> {
 public:
  static constexpr uint32_t kUsbCombBit = 17;
  static constexpr uint32_t kPciCombBit = 18;
  static constexpr uint32_t kGe2dBit = 19;

  DEF_BIT(0, dos_hcodec_isolation_enable);
  DEF_BIT(1, dos_vdec_isolation_enable);
  DEF_BIT(2, dos_hevc_isolation_enable);
  DEF_BIT(3, dos_hevc_encoder_isolation_enable);
  DEF_BIT(8, dos_hdmi_vpu_isolation_enable);
  DEF_BIT(kUsbCombBit, usb_comb_isolation_enable);
  DEF_BIT(kPciCombBit, pci_comb_isolation_enable);
  DEF_BIT(kGe2dBit, ge2d_isolation_enable);
  static auto Get() {
    return hwreg::RegisterAddr<AO_RTI_GEN_PWR_ISO0>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET);
  }
};

static_assert(aml_registers::USB_COMB_AO_RTI_MASK == (1u << AO_RTI_GEN_PWR_SLEEP0::kUsbCombBit));
static_assert(aml_registers::PCI_COMB_AO_RTI_MASK == (1u << AO_RTI_GEN_PWR_SLEEP0::kPciCombBit));
static_assert(aml_registers::GE2D_AO_RTI_MASK == (1u << AO_RTI_GEN_PWR_SLEEP0::kGe2dBit));
static_assert(aml_registers::USB_COMB_AO_RTI_MASK == (1u << AO_RTI_GEN_PWR_ISO0::kUsbCombBit));
static_assert(aml_registers::PCI_COMB_AO_RTI_MASK == (1u << AO_RTI_GEN_PWR_ISO0::kPciCombBit));
static_assert(aml_registers::GE2D_AO_RTI_MASK == (1u << AO_RTI_GEN_PWR_ISO0::kGe2dBit));

// TODO: See https://fxbug.dev/42120085
class HHI_MEM_PD_REG0 : public hwreg::RegisterBase<HHI_MEM_PD_REG0, uint32_t> {
 public:
  static constexpr uint32_t kGe2dPdShift = 18;
  static constexpr uint32_t kGe2dPdBits = 8;
  static constexpr uint32_t kUsbCombPdShift = 30;
  static constexpr uint32_t kUsbCombPdBits = 2;

  DEF_FIELD(3, 2, __reserved_ethernet_memory_pd);
  DEF_FIELD(5, 4, __reserved_audio_memory_pd);
  DEF_FIELD(15, 8, __reserved_hdmi_memory_pd);
  DEF_FIELD(17, 16, __reserved_ddr_memory_pd);

  DEF_FIELD(kGe2dPdShift + kGe2dPdBits - 1, kGe2dPdShift, ge2d_pd);
  DEF_FIELD(29, 26, pcie_comb_pd);
  DEF_FIELD(kUsbCombPdShift + kUsbCombPdBits - 1, kUsbCombPdShift, usb_comb_pd);

  static auto Get() {
    return hwreg::RegisterAddr<HHI_MEM_PD_REG0>(aml_registers::HHI_MEM_PD_REG0_OFFSET);
  }
};

static_assert(aml_registers::GE2D_PD_MASK ==
              (((1u << HHI_MEM_PD_REG0::kGe2dPdBits) - 1u) << HHI_MEM_PD_REG0::kGe2dPdShift));
static_assert(aml_registers::USB_COMB_PD_MASK ==
              (((1u << HHI_MEM_PD_REG0::kUsbCombPdBits) - 1u) << HHI_MEM_PD_REG0::kUsbCombPdShift));

}  // namespace aml_usb_phy

#endif  // SRC_DEVICES_USB_DRIVERS_AML_USB_PHY_POWER_REGS_H_
