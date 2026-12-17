// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/fixed_rate_scheduling_policy.h"

#include <lib/syslog/cpp/macros.h>

#include <utility>

namespace scheduling {

FixedRateSchedulingPolicy::FixedRateSchedulingPolicy(
    std::shared_ptr<const VsyncTiming> vsync_timing,
    std::unique_ptr<FramePredictor> frame_predictor)
    : vsync_timing_(std::move(vsync_timing)), frame_predictor_(std::move(frame_predictor)) {
  FX_DCHECK(vsync_timing_);
  FX_DCHECK(frame_predictor_);
}

ScheduledFrameTimes FixedRateSchedulingPolicy::ComputeAsapTargetAndWakeup(
    zx::time now, zx::time requested_presentation_time) const {
  const zx::time last_vsync_time = vsync_timing_->last_vsync_time();
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();
  FX_DCHECK(vsync_interval.get() > 0);
  FX_DCHECK(last_vsync_time.get() >= 0);

  const zx::time snapped_requested_presentation_time =
      FramePredictor::SnapRequestedPresentationTime(requested_presentation_time, last_vsync_time,
                                                    vsync_interval);
  const zx::time unadvanced_earliest_target = last_vsync_time + vsync_interval;
  return ComputeAsapWakeup({
      .now = now,
      .snapped_requested_presentation_time = snapped_requested_presentation_time,
      .unadvanced_earliest_target = unadvanced_earliest_target,
      .last_vsync_time = last_vsync_time,
      .vsync_interval = vsync_interval,
  });
}

ScheduledFrameTimes FixedRateSchedulingPolicy::ComputePredictedTargetAndWakeup(
    zx::time now, zx::time requested_presentation_time) const {
  const zx::time last_vsync_time = vsync_timing_->last_vsync_time();
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();
  FX_DCHECK(vsync_interval.get() > 0);
  FX_DCHECK(last_vsync_time.get() >= 0);

  const zx::time snapped_requested_presentation_time =
      FramePredictor::SnapRequestedPresentationTime(requested_presentation_time, last_vsync_time,
                                                    vsync_interval);
  const PredictedTimes times = frame_predictor_->GetPrediction({
      .now = now,
      .requested_presentation_time = snapped_requested_presentation_time,
      .last_vsync_time = last_vsync_time,
      .vsync_interval = vsync_interval,
  });

  return {
      .wakeup_time = times.latch_point_time,
      .target_presentation_time = times.presentation_time,
  };
}

std::vector<FuturePresentationInfo> FixedRateSchedulingPolicy::GetFuturePresentationInfos(
    zx::time now, zx::duration requested_prediction_span) const {
  PredictionRequest request;
  request.now = now;
  request.last_vsync_time = vsync_timing_->last_vsync_time();
  request.vsync_interval = vsync_timing_->vsync_interval();
  return ProjectFuturePresentationInfos(*frame_predictor_, request, requested_prediction_span);
}

void FixedRateSchedulingPolicy::OnFrameRenderStarted(zx::time target_presentation_time) {}

bool FixedRateSchedulingPolicy::OnFramePresented(const PresentedFrameInfo& info) { return false; }

bool FixedRateSchedulingPolicy::ShouldForwardExpectedPresent(bool schedule_asap) const {
  return false;
}

void FixedRateSchedulingPolicy::ReportUpdateDuration(zx::duration time_to_update) {
  frame_predictor_->ReportUpdateDuration(time_to_update);
}

void FixedRateSchedulingPolicy::ReportRenderDuration(zx::duration time_to_render) {
  frame_predictor_->ReportRenderDuration(time_to_render);
}

}  // namespace scheduling
