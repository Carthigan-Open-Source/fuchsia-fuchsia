// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/frame_scheduling_policy.h"

#include <lib/syslog/cpp/macros.h>

#include <algorithm>
#include <cstdint>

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
    if (predicted.ShouldPreempt(best, now)) {
      best = predicted;
    } else if (best.vsync_edge_barrier.has_value() &&
               !best.vsync_edge_barrier->is_in_flight_paced &&
               !predicted.vsync_edge_barrier.has_value() &&
               predicted.wakeup_time < best.wakeup_time) {
      // Preserve the predicted session's render budget when hardware ticks are absent or late
      // (skipping in-flight-paced barriers, where rendering cannot start until the in-flight frame
      // completes).
      best.wakeup_time = predicted.wakeup_time;
    }
  }
  return best;
}

// static
zx::time FrameSchedulingPolicy::ClampSubToZero(zx::time time, zx::duration duration) {
  FX_DCHECK(duration >= zx::duration(0));
  return time.get() > duration.get() ? time - duration : zx::time(0);
}

// static
std::optional<ScheduledFrameTimes> FrameSchedulingPolicy::ResolveHardwareVsyncEdge(
    const ScheduledFrameTimes& pending, zx::time edge_time, zx::time now,
    zx::duration vsync_interval) {
  FX_DCHECK(vsync_interval > zx::duration(0));
  if (!pending.vsync_edge_barrier.has_value()) {
    return std::nullopt;
  }

  // Accept any hardware edge arriving within half a VSync early of the barrier; the fallback timer
  // bounds late/absent edges from above.
  const zx::time match_threshold =
      ClampSubToZero(pending.vsync_edge_barrier->edge_time, vsync_interval / 2);
  if (edge_time < match_threshold) {
    return std::nullopt;
  }

  // Extend the target only on late edges (`edge_time + vsync_interval > pending.target`),
  // preserving the originally projected target on early/on-time edges.
  const zx::time target = std::max(pending.target_presentation_time, edge_time + vsync_interval);
  // Clamp wakeup to `target` because `ApplyUpdates()` DCHECKs `latched_time <= target`.
  const zx::time wakeup = std::min(now, target);
  return ScheduledFrameTimes{
      .wakeup_time = wakeup,
      .target_presentation_time = target,
      .vsync_edge_barrier = std::nullopt,
  };
}

// static
ScheduledFrameTimes FrameSchedulingPolicy::ComputeAsapWakeup(const AsapWakeupParams& params) {
  const zx::time earliest_target =
      FramePredictor::ComputeNextVsyncTime(params.last_vsync_time, params.vsync_interval,
                                           std::max(params.now, params.unadvanced_earliest_target));

  if (params.snapped_requested_presentation_time <= params.now ||
      params.snapped_requested_presentation_time <= params.unadvanced_earliest_target) {
    // Defensively uphold `wakeup_time <= target_presentation_time` (DCHECKed by `ApplyUpdates()`)
    // even if a caller passes `earliest_target < now`.
    if (params.now >= earliest_target) {
      return {
          .wakeup_time = earliest_target,
          .target_presentation_time = earliest_target,
      };
    }

    // `params.now < earliest_target`: while an earlier Scenic frame is in flight targeting a VSync
    // before `earliest_target`, pace on a VSync-edge barrier at `*in_flight_target` across the
    // full `[..., fallback_wakeup)` window (including positive jitter past `*in_flight_target`) so
    // arriving ASAP requests cannot preempt an active in-flight-paced barrier before the frame
    // presents or the fallback timer fires.
    if (params.in_flight_target_presentation_time.has_value() &&
        *params.in_flight_target_presentation_time < earliest_target) {
      const zx::time fallback_wakeup = std::min(
          earliest_target, *params.in_flight_target_presentation_time + params.vsync_interval / 2);
      if (params.now < fallback_wakeup) {
        return {
            .wakeup_time = fallback_wakeup,
            .target_presentation_time = earliest_target,
            .vsync_edge_barrier = VsyncEdgeBarrier{
                .edge_time = *params.in_flight_target_presentation_time,
                .is_in_flight_paced = true,
            },
        };
      }
    }

    return {
        .wakeup_time = params.now,
        .target_presentation_time = earliest_target,
    };
  }

  const zx::time future_target =
      std::max(earliest_target,
               FramePredictor::ComputeNextVsyncTime(params.last_vsync_time, params.vsync_interval,
                                                    params.snapped_requested_presentation_time));
  FX_DCHECK(params.now <= future_target);

  // Wait for the real hardware VSync edge immediately preceding `future_target` rather than
  // guessing a fixed post-VSync wall-clock margin or consulting `FramePredictor`. Fall back to the
  // midpoint `future_target - (vsync_interval / 2)` if hardware ticks are unavailable (e.g., dark
  // display, VRR self-refresh idle, or headless tests), preserving `vsync_interval / 2` of render
  // headroom while tolerating up to `+vsync_interval / 2` of positive jitter before fallback.
  const zx::time preceding_vsync = ClampSubToZero(future_target, params.vsync_interval);
  const zx::duration half_vsync = params.vsync_interval / 2;
  const zx::time fallback_wakeup = ClampSubToZero(future_target, half_vsync);
  // Limit past-edge barriers to single-period positive jitter: after a multi-period VSync gap
  // (e.g., VRR self-refresh idle or dark display), a request targeting the earliest slot at or
  // after `now` must wake immediately instead of stalling behind an overdue synthetic barrier.
  const bool multi_period_gap = params.snapped_requested_presentation_time <= earliest_target &&
                                preceding_vsync - params.last_vsync_time > params.vsync_interval;
  if (params.last_vsync_time >= ClampSubToZero(preceding_vsync, half_vsync) ||
      params.now >= fallback_wakeup || multi_period_gap) {
    return {
        .wakeup_time = std::min(params.now, future_target),
        .target_presentation_time = future_target,
    };
  }

  return {
      .wakeup_time = std::clamp(fallback_wakeup, params.now, future_target),
      .target_presentation_time = future_target,
      .vsync_edge_barrier = VsyncEdgeBarrier{.edge_time = preceding_vsync},
  };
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
