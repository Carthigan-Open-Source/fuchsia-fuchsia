// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCHEDULING_VRR_SCHEDULING_POLICY_H_
#define SRC_UI_SCENIC_LIB_SCHEDULING_VRR_SCHEDULING_POLICY_H_

#include <lib/zx/time.h>

#include <memory>
#include <optional>
#include <vector>

#include "src/ui/scenic/lib/scheduling/frame_predictor.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduling_policy.h"
#include "src/ui/scenic/lib/scheduling/vsync_timing.h"

namespace scheduling {

// Frame scheduling policy for discrete TE-grid Variable Refresh Rate (VRR) displays
// (`SchedulingMode::kVrr`).
//
// Enforces `min_frame_interval` (e.g., 120Hz minimum spacing on a 240Hz TE grid), cancels stale
// pending wakeups after late presentations that violate `min_frame_interval`, and forwards
// `NotifyExpectedPresent` hints for ASAP sessions.
class VrrSchedulingPolicy final : public FrameSchedulingPolicy {
 public:
  // Preconditions: `vsync_timing != nullptr` (with `vsync_interval() > 0` and
  // `last_vsync_time() >= 0` whenever scheduling queries run) and `frame_predictor != nullptr`.
  VrrSchedulingPolicy(std::shared_ptr<const VsyncTiming> vsync_timing,
                      std::unique_ptr<FramePredictor> frame_predictor);
  ~VrrSchedulingPolicy() override = default;

  std::vector<FuturePresentationInfo> GetFuturePresentationInfos(
      zx::time now, zx::duration requested_prediction_span) const override;

  void OnFrameRenderStarted(zx::time target_presentation_time) override;

  [[nodiscard]] bool OnFramePresented(const PresentedFrameInfo& info) override;

  bool ShouldForwardExpectedPresent(bool schedule_asap) const override;

  void ReportUpdateDuration(zx::duration time_to_update) override;
  void ReportRenderDuration(zx::duration time_to_render) override;

 protected:
  ScheduledFrameTimes ComputeAsapTargetAndWakeup(
      zx::time now, zx::time requested_presentation_time) const override;
  ScheduledFrameTimes ComputePredictedTargetAndWakeup(
      zx::time now, zx::time requested_presentation_time) const override;

 private:
  // Returns the latest known presented or in-flight target presentation time (`zx::time(0)` before
  // any frame has been presented or launched).
  zx::time LastOrInFlightPresentTime() const;

  const std::shared_ptr<const VsyncTiming> vsync_timing_;
  const std::unique_ptr<FramePredictor> frame_predictor_;

  // Updated by `OnFrameRenderStarted()` and `OnFramePresented()`, and read by
  // `LastOrInFlightPresentTime()` to enforce `min_frame_interval`.
  zx::time last_actual_presentation_time_ = zx::time(0);
  std::optional<zx::time> in_flight_target_presentation_time_;
};

}  // namespace scheduling

#endif  // SRC_UI_SCENIC_LIB_SCHEDULING_VRR_SCHEDULING_POLICY_H_
