// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_DISPLAY_FIXED_RATE_VSYNC_ESTIMATOR_H_
#define SRC_UI_SCENIC_LIB_DISPLAY_FIXED_RATE_VSYNC_ESTIMATOR_H_

#include <lib/zx/time.h>

#include <optional>

#include "src/ui/scenic/lib/display/vsync_interval_estimator.h"

namespace display {

// VSync interval estimator for fixed refresh rate and emulator displays.
//
// Fixed-rate and emulator displays may report an uncalibrated or placeholder refresh rate, or
// experience single-IRQ delivery jitter, so accept empirical inter-VSync deltas in
// `[0, kMaximumVsyncInterval)` (ignoring negative deltas and idle gaps) and clamp accepted deltas
// below at `kMinimumVsyncInterval` for smoothing by `Display`.
class FixedRateVsyncEstimator final : public VsyncIntervalEstimator {
 public:
  // The maximum vsync interval we would ever expect on a fixed-rate or emulator display.
  static constexpr zx::duration kMaximumVsyncInterval = zx::msec(100);
  // 240Hz should be fast enough for anybody when clamping empirical fixed-rate deltas.
  static constexpr zx::duration kMinimumVsyncInterval = zx::usec(/*1000000/240=*/4167);

  FixedRateVsyncEstimator() = default;
  ~FixedRateVsyncEstimator() override = default;

  std::optional<zx::duration> EstimateInterval(zx::duration time_since_last_vsync,
                                               zx::duration current_vsync_interval) override;
};

}  // namespace display

#endif  // SRC_UI_SCENIC_LIB_DISPLAY_FIXED_RATE_VSYNC_ESTIMATOR_H_
