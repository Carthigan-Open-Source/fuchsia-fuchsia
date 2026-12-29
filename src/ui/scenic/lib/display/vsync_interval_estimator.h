// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_DISPLAY_VSYNC_INTERVAL_ESTIMATOR_H_
#define SRC_UI_SCENIC_LIB_DISPLAY_VSYNC_INTERVAL_ESTIMATOR_H_

#include <lib/zx/time.h>

#include <optional>

namespace display {

// Display-mode-specific VSync interval estimator owned by `Display`.
class VsyncIntervalEstimator {
 public:
  virtual ~VsyncIntervalEstimator() = default;

  // Estimates a single-period VSync interval from `time_since_last_vsync` and
  // `current_vsync_interval`, or returns `std::nullopt` if the sample should be ignored.
  virtual std::optional<zx::duration> EstimateInterval(zx::duration time_since_last_vsync,
                                                       zx::duration current_vsync_interval) = 0;
};

}  // namespace display

#endif  // SRC_UI_SCENIC_LIB_DISPLAY_VSYNC_INTERVAL_ESTIMATOR_H_
