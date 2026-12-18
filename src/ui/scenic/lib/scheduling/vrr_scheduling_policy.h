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
// Enforces `min_frame_interval` (e.g., 120Hz minimum spacing on a 240Hz TE grid), paces
// `schedule_asap` wakeups while an earlier Scenic frame is in flight, and forwards
// `NotifyExpectedPresent` hints for ASAP sessions.
//
// In-flight ASAP barrier handoff (across `ComputeAsapWakeup()`, `RequestFrame()`,
// `OnFramePresented()`, and `OnHardwareVsyncEdge()`):
// 1. Arming (`ComputeAsapWakeup()`): While a Scenic frame is in flight (`in_flight_target <
//    earliest_target`) and `now < fallback_wakeup`, immediate/earliest-slot ASAP requests arm an
//    in-flight-paced barrier `{edge_time = *in_flight_target, is_in_flight_paced = true}` with
//    fallback `min(earliest_target, *in_flight_target + vsync_interval / 2)`. Keeping the barrier
//    armed across `[in_flight_target, fallback_wakeup)` prevents a second ASAP request arriving
//    during positive jitter from preempting the barrier before the in-flight frame completes.
// 2. Arbitration (`RequestFrame()` / `ComputeNextWakeup()`): Immediate non-barrier wakeups
//    preempt overdue barriers via `ShouldPreempt()`, while non-paced barriers never widen or
//    tighten an active in-flight-paced barrier's fallback timer (rendering cannot start while the
//    earlier frame is still in flight).
// 3. Presentation (`OnFramePresented()`): Always clears `in_flight_target_presentation_time_`, then
//    decides whether to cancel `info.pending_wakeup`:
//    - Non-paced wakeups: cancel only when late presentation violates `min_frame_interval`
//      (`pending_target < earliest_allowed_present_time`).
//    - In-flight-paced barriers (`barrier = pending.vsync_edge_barrier->edge_time`):
//      a. Dropped (`!actual`): cancel so `RequestFrame()` re-arms without in-flight pacing (even
//         on 1x-VRR).
//      b. On-time or positive-jitter present (`actual >= barrier`): cancel so `RequestFrame()`
//         promotes cleanly onto the updated VSync grid instead of keeping a stale target when
//         `now >= actual >= barrier` (or leaving an empty wakeup if the session was removed).
//      c. Early present outside `ResolveHardwareVsyncEdge()`'s match window
//         (`actual + (vsync_interval - vsync_interval / 2) <= barrier`): cancel so
//         `RequestFrame()` re-arms cleanly instead of stranding the barrier until fallback
//         (zero dead zone against `match_threshold` for every `vsync_interval >= 1`).
//      d. Sub-half-VSync negative jitter inside the match window (`actual < barrier` and
//         `actual + (vsync_interval - vsync_interval / 2) > barrier`): preserve the barrier.
//         - If `now < barrier`: `RequestFrame()` does not re-project queued requests onto a later
//           VSync, and `Display::OnVsync()`'s subsequent `OnHardwareVsyncEdge(actual)` matches the
//           preserved barrier and wakes immediately targeting the original `pending_target`.
//         - If `now >= barrier` (callback arrived late after a negative-jitter scanout, or a
//           skipped frame has no hardware edge): because `in_flight_target_presentation_time_` is
//           now cleared, `RequestFrame()` computes an immediate wakeup that preempts the overdue
//           barrier via `ShouldPreempt()` without waiting for fallback.
// 4. Hardware edge (`OnHardwareVsyncEdge()`): Runs immediately after `HandleFramePresented()` on
//    `Display::OnVsync()`, releasing any preserved negative-jitter barrier (or missed-target edge)
//    and clearing `vsync_edge_barrier`.
class VrrSchedulingPolicy final : public FrameSchedulingPolicy {
 public:
  // Preconditions: `vsync_timing != nullptr` (with `vsync_interval() > 0` and
  // `last_vsync_time() >= 0` whenever scheduling queries run) and `frame_predictor != nullptr`.
  VrrSchedulingPolicy(std::shared_ptr<const VsyncTiming> vsync_timing,
                      std::unique_ptr<FramePredictor> frame_predictor);
  ~VrrSchedulingPolicy() override = default;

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
  // Returns the latest known presented or in-flight target presentation time (`zx::time(0)` before
  // any frame has been presented or launched).
  zx::time LastOrInFlightPresentTime() const;

  std::shared_ptr<const VsyncTiming> vsync_timing_;
  std::unique_ptr<FramePredictor> frame_predictor_;

  // Updated by `OnFrameRenderStarted()` and `OnFramePresented()`, and read by
  // `LastOrInFlightPresentTime()` to enforce `min_frame_interval`.
  // `in_flight_target_presentation_time_` is also read by `ComputeAsapTargetAndWakeup()` to pace
  // `schedule_asap` wakeups while a frame is in flight.
  zx::time last_actual_presentation_time_ = zx::time(0);
  std::optional<zx::time> in_flight_target_presentation_time_;
};

}  // namespace scheduling

#endif  // SRC_UI_SCENIC_LIB_SCHEDULING_VRR_SCHEDULING_POLICY_H_
