// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/frame_scheduling_policy.h"

#include <lib/syslog/cpp/macros.h>

#include <algorithm>
#include <cstdint>
#include <tuple>

namespace scheduling {

ScheduledFrameTimes FrameSchedulingPolicy::ComputeNextWakeup(
    zx::time now, const WakeupCandidates& candidates) const {
  if (!candidates.asap_requested_time.has_value()) {
    if (candidates.predicted_requested_time.has_value()) {
      return ComputePredictedTargetAndWakeup(now, *candidates.predicted_requested_time);
    }
    FX_NOTREACHED() << "WakeupCandidates must not be empty";
    return {.wakeup_time = now, .target_presentation_time = now};
  }

  ScheduledFrameTimes best = ComputeAsapTargetAndWakeup(now, *candidates.asap_requested_time);
  if (candidates.predicted_requested_time.has_value()) {
    const ScheduledFrameTimes predicted =
        ComputePredictedTargetAndWakeup(now, *candidates.predicted_requested_time);
    if (std::tie(predicted.wakeup_time, predicted.target_presentation_time) <
        std::tie(best.wakeup_time, best.target_presentation_time)) {
      best = predicted;
    }
  }
  return best;
}

// static
ScheduledFrameTimes FrameSchedulingPolicy::ComputeAsapWakeup(const AsapWakeupParams& params) {
  if (params.requested_presentation_time <= params.earliest_target) {
    // Defensively uphold `wakeup_time <= target_presentation_time` (DCHECKed by `ApplyUpdates()`)
    // even if a caller passes `earliest_target < now`.
    return {
        .wakeup_time = std::min(params.now, params.earliest_target),
        .target_presentation_time = params.earliest_target,
    };
  }

  const zx::time future_target = FramePredictor::ComputeNextVsyncTime(
      params.last_vsync_time, params.vsync_interval, params.requested_presentation_time);
  FX_DCHECK(params.now <= future_target);
  const zx::time wakeup_time = std::clamp(future_target - params.vsync_interval + kPostVsyncMargin,
                                          params.now, future_target);
  return {.wakeup_time = wakeup_time, .target_presentation_time = future_target};
}

// static
std::vector<FuturePresentationInfo> FrameSchedulingPolicy::ProjectFuturePresentationInfos(
    const FramePredictor& frame_predictor, PredictionRequest request,
    zx::duration requested_prediction_span) {
  FX_DCHECK(request.last_vsync_time.get() >= 0);
  FX_DCHECK(request.vsync_interval.get() > 0);
  FX_DCHECK(requested_prediction_span >= zx::duration(0));

  constexpr uint64_t kMaxPredictionCount = 8;
  std::vector<FuturePresentationInfo> infos;
  infos.reserve(kMaxPredictionCount);

  uint64_t count = 0;
  const zx::time prediction_limit = request.now + requested_prediction_span;
  while (request.now <= prediction_limit && count < kMaxPredictionCount) {
    // We ask for a "0 time" in order to give us the next possible presentation time. It also fits
    // the `Present()` pattern most Scenic clients currently use.
    request.requested_presentation_time = zx::time(0);

    PredictedTimes times = frame_predictor.GetPrediction(request);
    infos.push_back(
        {.latch_point = times.latch_point_time, .presentation_time = times.presentation_time});
    request.last_present_time = times.presentation_time;

    // The new `now` time is one tick after the returned latch point. This ensures uniqueness in
    // the results we give to the client since we know we cannot schedule a frame for a latch point
    // in the past.
    //
    // We also guarantee loop termination by the same token. Latch points are monotonically
    // increasing, which means so is `request.now`, so it will eventually reach `prediction_limit`.
    request.now = times.latch_point_time + zx::duration(1);

    // `last_vsync_time` should be the greatest value less than `request.now` where a vsync
    // occurred. We can calculate this inductively by adding `vsync_interval`s to
    // `last_vsync_time`. Therefore what we add to `last_vsync_time` is the difference between
    // `now` and `last_vsync_time`, integer divided by `vsync_interval`, then multiplied by
    // `vsync_interval`.
    //
    // Because `now'` is the `latch_point`, and latch points are monotonically increasing, we
    // guarantee that `difference` and therefore `last_vsync_time` is also monotonically
    // increasing.
    const zx::duration difference = request.now - request.last_vsync_time;
    const int64_t num_intervals = difference / request.vsync_interval;
    request.last_vsync_time += request.vsync_interval * num_intervals;

    ++count;
  }

  FX_DCHECK(!infos.empty());
  return infos;
}

}  // namespace scheduling
