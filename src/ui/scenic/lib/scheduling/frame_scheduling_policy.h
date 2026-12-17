// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCHEDULING_FRAME_SCHEDULING_POLICY_H_
#define SRC_UI_SCENIC_LIB_SCHEDULING_FRAME_SCHEDULING_POLICY_H_

#include <lib/zx/time.h>

#include <algorithm>
#include <optional>
#include <vector>

#include "src/ui/scenic/lib/scheduling/frame_predictor.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduler.h"

namespace scheduling {

struct ScheduledFrameTimes {
  zx::time wakeup_time;
  zx::time target_presentation_time;
};

// Frame completion state passed to `FrameSchedulingPolicy::OnFramePresented()`.
struct PresentedFrameInfo {
  // Actual presentation time, or `std::nullopt` if the frame was dropped (`kTimeDropped`).
  std::optional<zx::time> actual_presentation_time;
  // Target presentation time of the currently pending wakeup, or `std::nullopt` if none is
  // pending.
  std::optional<zx::time> pending_target_presentation_time;
};

// Pending wakeup candidates partitioned by client scheduling mode (`schedule_asap` vs. predicted).
//
// Within each mode, `(wakeup_time, target_presentation_time)` is monotonic in
// `requested_presentation_time`, so callers only need to track the minimum requested timestamp per
// mode and pass them together into `FrameSchedulingPolicy::ComputeNextWakeup()`.
struct WakeupCandidates {
  std::optional<zx::time> asap_requested_time;
  std::optional<zx::time> predicted_requested_time;

  static WakeupCandidates Asap(zx::time requested_time) {
    return {.asap_requested_time = requested_time};
  }

  static WakeupCandidates Predicted(zx::time requested_time) {
    return {.predicted_requested_time = requested_time};
  }

  bool empty() const {
    return !asap_requested_time.has_value() && !predicted_requested_time.has_value();
  }

  void AddAsap(zx::time requested_time) {
    asap_requested_time = asap_requested_time.has_value()
                              ? std::min(*asap_requested_time, requested_time)
                              : requested_time;
  }

  void AddPredicted(zx::time requested_time) {
    predicted_requested_time = predicted_requested_time.has_value()
                                   ? std::min(*predicted_requested_time, requested_time)
                                   : requested_time;
  }
};

// Strategy interface encapsulating display-mode-specific frame scheduling behavior
// (Fixed Refresh Rate vs. Variable Refresh Rate).
//
// `DefaultFrameScheduler` owns session queues, squashability, one-frame-in-flight backpressure,
// trace flows, and frame stats, and delegates target/wakeup calculation (including ASAP vs.
// predicted arbitration), future presentation slot projection, post-present invalidation, and
// expected-present forwarding to a `FrameSchedulingPolicy`.
//
// Threading: not thread-safe; all methods must be called on the owning scheduler's dispatcher
// thread.
class FrameSchedulingPolicy {
 public:
  virtual ~FrameSchedulingPolicy() = default;

  // Evaluates all non-empty candidates in `candidates` at `now` and returns the candidate with the
  // earliest `(wakeup_time, target_presentation_time)`. Guarantees
  // `wakeup_time <= target_presentation_time` (DCHECKed by `ApplyUpdates()`).
  // Precondition: `!candidates.empty()`.
  ScheduledFrameTimes ComputeNextWakeup(zx::time now, const WakeupCandidates& candidates) const;

  // Computes predicted future presentation slots over `[now, now + requested_prediction_span]`.
  // Precondition: `requested_prediction_span >= zx::duration(0)`.
  virtual std::vector<FuturePresentationInfo> GetFuturePresentationInfos(
      zx::time now, zx::duration requested_prediction_span) const = 0;

  // Notifies the policy that a frame started rendering for `target_presentation_time`.
  // Callers must strictly pair each `OnFrameRenderStarted()` 1:1 with a subsequent
  // `OnFramePresented()` (at most one frame in flight at a time).
  virtual void OnFrameRenderStarted(zx::time target_presentation_time) = 0;

  // Notifies the policy that the in-flight frame completed or was dropped, closing the 1:1 pair
  // started by `OnFrameRenderStarted()`. Returns true if an existing pending wakeup targeting
  // `info.pending_target_presentation_time` is invalidated and must be cancelled before
  // re-requesting pending updates.
  [[nodiscard]] virtual bool OnFramePresented(const PresentedFrameInfo& info) = 0;

  // Returns true if `NotifyExpectedPresent` cadence hints should be forwarded to the display for
  // a session with `schedule_asap`.
  virtual bool ShouldForwardExpectedPresent(bool schedule_asap) const = 0;

  // Preconditions: `time_to_update >= zx::duration(0)` and `time_to_render >= zx::duration(0)`.
  virtual void ReportUpdateDuration(zx::duration time_to_update) = 0;
  virtual void ReportRenderDuration(zx::duration time_to_render) = 0;

 protected:
  // Keeps future `schedule_asap` wakeups safely past the preceding VSync boundary so updates
  // cannot be latched early and presented on an earlier tick.
  static constexpr zx::duration kPostVsyncMargin = zx::msec(1);

  struct AsapWakeupParams {
    zx::time now;
    zx::time requested_presentation_time;
    zx::time earliest_target;
    zx::time last_vsync_time;
    zx::duration vsync_interval;
  };

  // Computes `(wakeup_time, target_presentation_time)` for a client `requested_presentation_time`
  // from a `schedule_asap` session (or `ForceRenderFrame()`).
  // Subclass postconditions: `wakeup_time <= target_presentation_time`, and
  // `(wakeup_time, target_presentation_time)` is monotonically non-decreasing in
  // `requested_presentation_time`.
  virtual ScheduledFrameTimes ComputeAsapTargetAndWakeup(
      zx::time now, zx::time requested_presentation_time) const = 0;

  // Computes `(wakeup_time, target_presentation_time)` for a client `requested_presentation_time`
  // from a predicted (non-ASAP) session.
  // Subclass postconditions: `wakeup_time <= target_presentation_time`, and
  // `(wakeup_time, target_presentation_time)` is monotonically non-decreasing in
  // `requested_presentation_time`.
  virtual ScheduledFrameTimes ComputePredictedTargetAndWakeup(
      zx::time now, zx::time requested_presentation_time) const = 0;

  // Shared ASAP wakeup calculation given the policy's `earliest_target` and VSync grid
  // (`last_vsync_time`, `vsync_interval`). Wakes at `min(now, earliest_target)` when
  // `requested_presentation_time <= earliest_target`, and otherwise projects `future_target` onto
  // the VSync grid and paces wakeup `kPostVsyncMargin` after `future_target - vsync_interval` so
  // updates do not present early.
  // Precondition: `params.vsync_interval > zx::duration(0)` and, when
  // `params.requested_presentation_time > params.earliest_target`, the projected `future_target` is
  // `>= params.now`.
  static ScheduledFrameTimes ComputeAsapWakeup(const AsapWakeupParams& params);

  // Shared future-presentation projection loop over `[request.now, request.now +
  // requested_prediction_span]`, returning 1 to 8 entries. Overwrites
  // `request.requested_presentation_time` with `zx::time(0)` and updates
  // `request.last_present_time` per iteration (which is a no-op when `request.min_frame_interval <=
  // request.vsync_interval`). Preconditions: `request.last_vsync_time >= zx::time(0)`,
  // `request.vsync_interval > zx::duration(0)`, and `requested_prediction_span >= zx::duration(0)`.
  static std::vector<FuturePresentationInfo> ProjectFuturePresentationInfos(
      const FramePredictor& frame_predictor, PredictionRequest request,
      zx::duration requested_prediction_span);
};

}  // namespace scheduling

#endif  // SRC_UI_SCENIC_LIB_SCHEDULING_FRAME_SCHEDULING_POLICY_H_
