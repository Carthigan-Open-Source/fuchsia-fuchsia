// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "meson_gate.h"

#include <lib/driver/logging/cpp/logger.h>

namespace vim3_clock {

void MesonGate::Enable() {
  vote_count_++;

  if (vote_count_ == 1) {
    EnableHw();
  }
}

void MesonGate::Disable() {
  // Disabling a clock that is not enabled is a caller bug, but it must not take down the driver
  // (and with it every clock consumer). Log it and leave the clock alone.
  if (vote_count_ <= 0) {
    fdf::error("Attempted to Disable a clock that's not enabled, id = {}", id_);
    return;
  }

  vote_count_--;

  if (vote_count_ == 0) {
    DisableHw();
  }
}

void MesonGate::EnableHw() {
  if (hiu_mask_ != 0) {
    hiu_mmio_.ModifyBits32(hiu_enable_val_, hiu_mask_, hiu_reg_);
  }
  if (offset_ == kG12bHhiTsClkCntl) {
    HhiTsClkCntl::Get()
        .ReadFrom(&mmio_)
        .set_clk_div(HhiTsClkCntl::kDefaultDiv)
        .set_clk_en(1)
        .WriteTo(&mmio_);
    return;
  }
  if (offset_ == kG12bHhiVipnanoqClkCntl) {
    auto reg = HhiVipnanoqClkCntl::Get().ReadFrom(&mmio_);
    if (mask_ == HhiVipnanoqClkCntl::kCoreClkEnMask) {
      reg.set_core_clk_sel(HhiVipnanoqClkCntl::kClkSrcFclkDiv2p5)
          .set_core_clk_div(0)
          .set_core_clk_en(1);
    } else if (mask_ == HhiVipnanoqClkCntl::kAxiClkEnMask) {
      reg.set_axi_clk_sel(HhiVipnanoqClkCntl::kClkSrcFclkDiv2p5)
          .set_axi_clk_div(0)
          .set_axi_clk_en(1);
    }
    reg.WriteTo(&mmio_);
    return;
  }
  mmio_.SetBits32(mask_, offset_);
}

void MesonGate::DisableHw() {
  if (offset_ == kG12bHhiTsClkCntl) {
    HhiTsClkCntl::Get().ReadFrom(&mmio_).set_clk_en(0).WriteTo(&mmio_);
    return;
  }
  if (offset_ == kG12bHhiVipnanoqClkCntl) {
    auto reg = HhiVipnanoqClkCntl::Get().ReadFrom(&mmio_);
    if (mask_ == HhiVipnanoqClkCntl::kCoreClkEnMask) {
      reg.set_core_clk_en(0);
    } else if (mask_ == HhiVipnanoqClkCntl::kAxiClkEnMask) {
      reg.set_axi_clk_en(0);
    }
    reg.WriteTo(&mmio_);
    return;
  }
  mmio_.ClearBits32(mask_, offset_);
  if (hiu_mask_ != 0) {
    hiu_mmio_.ModifyBits32(hiu_disable_val_, hiu_mask_, hiu_reg_);
  }
}

}  // namespace vim3_clock
