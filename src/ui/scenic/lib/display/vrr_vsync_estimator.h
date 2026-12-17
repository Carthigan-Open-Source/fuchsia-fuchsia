// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_DISPLAY_VRR_VSYNC_ESTIMATOR_H_
#define SRC_UI_SCENIC_LIB_DISPLAY_VRR_VSYNC_ESTIMATOR_H_

#include <lib/zx/time.h>

#include <cstdint>
#include <optional>

#include "src/ui/scenic/lib/display/vsync_interval_estimator.h"

namespace display {

// VSync interval estimator for discrete TE-grid Variable Refresh Rate (VRR) displays.
// Continuous-blanking VRR displays permitted by `fuchsia.hardware.display.types/VrrConfig` are
// not exposed by any driver today and would require a `VrrConfig` capability distinction.
//
// Normalizes bounded multiples (`1 <= k <= kMaxHarmonicMultiple`) against
// `current_vsync_interval`, rejecting ambiguous near-half-period jitter
// (`residual > 3/8 * current_vsync_interval`) and candidates outside +/-20% of
// `nominal_vsync_period` (preventing `T/2` and `2*T` lock-in and allowing downward drift on
// >=240Hz TE panels).
//
// Assumes hardware-stamped VSync timestamps and gradual oscillator drift (`< 1 / (2 * k)` per
// step); drivers with large software/IPC delivery jitter could otherwise shift the median into an
// adjacent `k +/- 1` harmonic within +/-20% (tracked under https://fxbug.dev/586679499).
class VrrVsyncEstimator final : public VsyncIntervalEstimator {
 public:
  // Maximum VSync multiple `k = round(time_since_last_vsync / current_vsync_interval)` used to
  // calibrate VRR intervals (covers 240Hz TE down to 15Hz and 120Hz TE down to 7.5Hz while
  // ignoring long idle gaps).
  static constexpr int64_t kMaxHarmonicMultiple = 16;

  // Computes half-up integer division `round(dividend / divisor)` without overflow.
  // Requires `dividend > 0` and `divisor > 0`.
  static int64_t DivideRoundHalfUp(int64_t dividend, int64_t divisor);

  // A non-positive `nominal_vsync_period` disables empirical calibration (all samples return
  // `std::nullopt`).
  explicit VrrVsyncEstimator(zx::duration nominal_vsync_period);
  ~VrrVsyncEstimator() override = default;

  std::optional<zx::duration> EstimateInterval(zx::duration time_since_last_vsync,
                                               zx::duration current_vsync_interval) override;

 private:
  const zx::duration nominal_vsync_period_;
};

}  // namespace display

#endif  // SRC_UI_SCENIC_LIB_DISPLAY_VRR_VSYNC_ESTIMATOR_H_
