// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCHEDULING_FIXED_RATE_SCHEDULING_POLICY_H_
#define SRC_UI_SCENIC_LIB_SCHEDULING_FIXED_RATE_SCHEDULING_POLICY_H_

#include <lib/zx/time.h>

#include <memory>
#include <vector>

#include "src/ui/scenic/lib/scheduling/frame_predictor.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduling_policy.h"
#include "src/ui/scenic/lib/scheduling/vsync_timing.h"

namespace scheduling {

// Frame scheduling policy for fixed refresh rate displays (`SchedulingMode::kFixedRate`).
//
// Assumes a fixed periodic VSync grid without discrete TE-grid `min_frame_interval` constraints.
class FixedRateSchedulingPolicy final : public FrameSchedulingPolicy {
 public:
  // Preconditions: `vsync_timing != nullptr` (with `vsync_interval() > 0` and
  // `last_vsync_time() >= 0` whenever scheduling queries run) and `frame_predictor != nullptr`.
  FixedRateSchedulingPolicy(std::shared_ptr<const VsyncTiming> vsync_timing,
                            std::unique_ptr<FramePredictor> frame_predictor);
  ~FixedRateSchedulingPolicy() override = default;

  void SetVsyncTiming(std::shared_ptr<const VsyncTiming> vsync_timing) override {
    vsync_timing_ = std::move(vsync_timing);
  }

  std::unique_ptr<FramePredictor> TakeFramePredictor() override {
    return std::move(frame_predictor_);
  }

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
  std::shared_ptr<const VsyncTiming> vsync_timing_;
  std::unique_ptr<FramePredictor> frame_predictor_;
};

}  // namespace scheduling

#endif  // SRC_UI_SCENIC_LIB_SCHEDULING_FIXED_RATE_SCHEDULING_POLICY_H_
