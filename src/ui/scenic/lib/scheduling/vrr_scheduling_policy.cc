// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/vrr_scheduling_policy.h"

#include <lib/syslog/cpp/macros.h>

#include <algorithm>
#include <utility>

namespace scheduling {

VrrSchedulingPolicy::VrrSchedulingPolicy(std::shared_ptr<const VsyncTiming> vsync_timing,
                                         std::unique_ptr<FramePredictor> frame_predictor)
    : vsync_timing_(std::move(vsync_timing)), frame_predictor_(std::move(frame_predictor)) {
  FX_DCHECK(vsync_timing_);
  FX_DCHECK(frame_predictor_);
}

zx::time VrrSchedulingPolicy::LastOrInFlightPresentTime() const {
  if (in_flight_target_presentation_time_.has_value()) {
    return std::max(last_actual_presentation_time_, *in_flight_target_presentation_time_);
  }
  return last_actual_presentation_time_;
}

ScheduledFrameTimes VrrSchedulingPolicy::ComputeAsapTargetAndWakeup(
    zx::time now, zx::time requested_presentation_time) const {
  const zx::time last_vsync_time = vsync_timing_->last_vsync_time();
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();
  const zx::duration min_frame_interval = vsync_timing_->min_frame_interval();
  const zx::time last_present_time = LastOrInFlightPresentTime();
  FX_DCHECK(vsync_interval.get() > 0);
  FX_DCHECK(last_vsync_time.get() >= 0);

  const zx::time earliest_allowed_present_time = FramePredictor::ComputeEarliestAllowedPresentTime(
      last_present_time, vsync_interval, min_frame_interval);

  // Project `earliest_allowed_vsync_time` onto the grid at or after `now` (so an idle gap or VRR
  // self-refresh does not leave the target in the past) and at or after
  // `earliest_allowed_present_time`. Waking immediately when targeting
  // `earliest_allowed_vsync_time` is safe because VRR display drivers hold configs submitted while
  // the previous frame's transfer is still in flight across `min_frame_interval`, preserving full
  // render headroom (including deferred-render recovery for frames taking longer than
  // `vsync_interval`).
  const zx::time unadvanced_earliest_target = FramePredictor::ComputeNextVsyncTime(
      last_vsync_time, vsync_interval,
      std::max(last_vsync_time + vsync_interval, earliest_allowed_present_time));
  return ComputeAsapWakeup({
      .now = now,
      .requested_presentation_time = requested_presentation_time,
      .unadvanced_earliest_target = unadvanced_earliest_target,
      .last_vsync_time = last_vsync_time,
      .vsync_interval = vsync_interval,
  });
}

ScheduledFrameTimes VrrSchedulingPolicy::ComputePredictedTargetAndWakeup(
    zx::time now, zx::time requested_presentation_time) const {
  const zx::time last_vsync_time = vsync_timing_->last_vsync_time();
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();
  const zx::duration min_frame_interval = vsync_timing_->min_frame_interval();
  const zx::time last_present_time = LastOrInFlightPresentTime();
  FX_DCHECK(vsync_interval.get() > 0);
  FX_DCHECK(last_vsync_time.get() >= 0);

  const PredictedTimes times = frame_predictor_->GetPrediction({
      .now = now,
      .requested_presentation_time = requested_presentation_time,
      .last_vsync_time = last_vsync_time,
      .vsync_interval = vsync_interval,
      .min_frame_interval = min_frame_interval,
      .last_present_time = last_present_time,
  });

  return {
      .wakeup_time = times.latch_point_time,
      .target_presentation_time = times.presentation_time,
  };
}

std::vector<FuturePresentationInfo> VrrSchedulingPolicy::GetFuturePresentationInfos(
    zx::time now, zx::duration requested_prediction_span) const {
  PredictionRequest request;
  request.now = now;
  request.last_vsync_time = vsync_timing_->last_vsync_time();
  request.vsync_interval = vsync_timing_->vsync_interval();
  request.min_frame_interval = vsync_timing_->min_frame_interval();
  request.last_present_time = LastOrInFlightPresentTime();
  return ProjectFuturePresentationInfos(*frame_predictor_, request, requested_prediction_span);
}

void VrrSchedulingPolicy::OnFrameRenderStarted(zx::time target_presentation_time) {
  FX_DCHECK(!in_flight_target_presentation_time_.has_value());
  in_flight_target_presentation_time_ = target_presentation_time;
}

bool VrrSchedulingPolicy::OnFramePresented(const PresentedFrameInfo& info) {
  // At most one frame is ever in flight; clear unconditionally to cover dropped frames and any
  // callback invoked synchronously during `RenderScheduledFrame()`.
  FX_DCHECK(in_flight_target_presentation_time_.has_value());
  in_flight_target_presentation_time_.reset();
  if (!info.actual_presentation_time.has_value()) {
    return false;
  }

  // Skipped frames report `now`, which conservatively constrains the next real frame by
  // `min_frame_interval`.
  last_actual_presentation_time_ = *info.actual_presentation_time;
  if (!info.pending_target_presentation_time.has_value()) {
    return false;
  }

  const zx::time earliest_allowed_present_time = FramePredictor::ComputeEarliestAllowedPresentTime(
      last_actual_presentation_time_, vsync_timing_->vsync_interval(),
      vsync_timing_->min_frame_interval());
  return *info.pending_target_presentation_time < earliest_allowed_present_time;
}

bool VrrSchedulingPolicy::ShouldForwardExpectedPresent(bool schedule_asap) const {
  // TODO(https://fxbug.dev/582304167): Arbitrate per-session VRR cadence hints across concurrent
  // sessions. Until multi-session aggregation is implemented, only forward hints from
  // `schedule_asap` sessions so background or child views cannot override the primary composer's
  // cadence.
  return schedule_asap;
}

void VrrSchedulingPolicy::ReportUpdateDuration(zx::duration time_to_update) {
  frame_predictor_->ReportUpdateDuration(time_to_update);
}

void VrrSchedulingPolicy::ReportRenderDuration(zx::duration time_to_render) {
  frame_predictor_->ReportRenderDuration(time_to_render);
}

}  // namespace scheduling
