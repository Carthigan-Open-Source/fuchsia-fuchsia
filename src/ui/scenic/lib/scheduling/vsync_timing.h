// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCHEDULING_VSYNC_TIMING_H_
#define SRC_UI_SCENIC_LIB_SCHEDULING_VSYNC_TIMING_H_

#include <lib/syslog/cpp/macros.h>
#include <lib/zx/time.h>

#include <atomic>

#include "src/ui/scenic/lib/scheduling/median_duration_predictor.h"

namespace scheduling {

// Tracks the latest display VSync timestamp, VSync interval, and VRR minimum VSync multiple.
//
// Mutations (`set_*`, `AddVsyncInterval`) must occur on a single writer thread (Scenic's main
// dispatcher thread). Individual getters use `std::memory_order_relaxed` loads for independent
// single-field reads without cross-field snapshot atomicity.
class VsyncTiming {
 public:
  VsyncTiming();

  // Obtain the time of the last Vsync, in nanoseconds.
  // Returns `zx::time(0)` if no VSync has been observed yet.
  zx::time last_vsync_time() const {
    return zx::time(last_vsync_time_ns_.load(std::memory_order_relaxed));
  }

  void set_last_vsync_time(zx::time last_vsync_time) {
    last_vsync_time_ns_.store(last_vsync_time.get(), std::memory_order_relaxed);
  }

  // Obtain the current VSync interval, in nanoseconds.
  // Always returns a positive duration; defaults to `kNsecsFor60fps` (16.666667ms) before
  // `set_vsync_interval()` or `AddVsyncInterval()` is called.
  zx::duration vsync_interval() const {
    return zx::duration(vsync_interval_ns_.load(std::memory_order_relaxed));
  }

  // Obtain the current minimum interval between consecutive presented frames, in nanoseconds.
  // Scales automatically with `vsync_interval()` via `min_vsync_multiple_` to preserve the
  // discrete TE-grid multiple as empirical panel clock drift is tracked.
  zx::duration min_frame_interval() const {
    return vsync_interval() * min_vsync_multiple_.load(std::memory_order_relaxed);
  }

  // Set an authoritative display VSync interval directly and seed the empirical median filter
  // window with it so transient post-attach outliers cannot overwrite `vsync_interval()`.
  void set_vsync_interval(zx::duration vsync_interval) {
    FX_DCHECK(vsync_interval.get() > 0);
    vsync_interval_predictor_.Reset(vsync_interval);
    for (size_t i = 0; i < kVsyncIntervalWindowSize; ++i) {
      vsync_interval_predictor_.InsertNewMeasurement(vsync_interval);
    }
    vsync_interval_ns_.store(vsync_interval.get(), std::memory_order_relaxed);
  }

  // Set the minimum number of VSync (TE) ticks between consecutive presented frames (`>= 1`).
  void set_min_vsync_multiple(int64_t multiple) {
    FX_DCHECK(multiple >= 1);
    min_vsync_multiple_.store(multiple, std::memory_order_relaxed);
  }

  // Feed a single-period empirical VSync interval estimate (normalized for any skipped VRR VSyncs)
  // into the median filter.
  void AddVsyncInterval(zx::duration vsync_interval) {
    FX_DCHECK(vsync_interval.get() > 0);
    vsync_interval_predictor_.InsertNewMeasurement(vsync_interval);
    vsync_interval_ns_.store(vsync_interval_predictor_.GetPrediction().get(),
                             std::memory_order_relaxed);
  }

 private:
  // Used as a default value before real timings arrive.
  static constexpr zx::duration kNsecsFor60fps = zx::nsec(16'666'667);  // 16.666667ms
  static constexpr size_t kVsyncIntervalWindowSize = 5;

  std::atomic<zx_time_t> last_vsync_time_ns_{0};
  std::atomic<zx_duration_t> vsync_interval_ns_{kNsecsFor60fps.get()};
  std::atomic<int64_t> min_vsync_multiple_{1};
  MedianDurationPredictor vsync_interval_predictor_{kNsecsFor60fps, kVsyncIntervalWindowSize};
};

}  // namespace scheduling

#endif  // SRC_UI_SCENIC_LIB_SCHEDULING_VSYNC_TIMING_H_
