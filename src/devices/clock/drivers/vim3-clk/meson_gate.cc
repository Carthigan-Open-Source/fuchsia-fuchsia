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
  mmio_.SetBits32(mask_, offset_);
}

void MesonGate::DisableHw() {
  mmio_.ClearBits32(mask_, offset_);
  if (hiu_mask_ != 0) {
    hiu_mmio_.ModifyBits32(hiu_disable_val_, hiu_mask_, hiu_reg_);
  }
}

}  // namespace vim3_clock
