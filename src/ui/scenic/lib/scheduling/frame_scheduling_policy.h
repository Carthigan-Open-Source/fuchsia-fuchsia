// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCHEDULING_FRAME_SCHEDULING_POLICY_H_
#define SRC_UI_SCENIC_LIB_SCHEDULING_FRAME_SCHEDULING_POLICY_H_

#include <lib/zx/time.h>

#include <algorithm>
#include <optional>
#include <tuple>
#include <vector>

#include "src/ui/scenic/lib/scheduling/frame_predictor.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduler.h"

namespace scheduling {

struct ScheduledFrameTimes {
  // Deterministic timer deadline: the actual wakeup time when `wait_for_vsync_edge` is unset, or
  // the fallback timer (midpoint `target_presentation_time - vsync_interval / 2`, or tightened to
  // a competing predicted session's wakeup) when `wait_for_vsync_edge` is set.
  zx::time wakeup_time;
  zx::time target_presentation_time;
  // When set, Scenic must not commit before the hardware VSync edge at `*wait_for_vsync_edge` has
  // actually occurred.
  //
  // While set, `DefaultFrameScheduler` promotes wakeup to `now` as soon as a real hardware edge
  // arrives at or after `*wait_for_vsync_edge - vsync_interval / 2` (before the fallback timer
  // fires); `wakeup_time` acts as a fallback timer when hardware ticks are unavailable (e.g., dark
  // display, VRR self-refresh idle, or headless unit tests), preserving render headroom.
  std::optional<zx::time> wait_for_vsync_edge;

  // Returns true if this candidate should replace `current` at `now`:
  // - Any immediate non-barrier wakeup (`!wait_for_vsync_edge.has_value() && wakeup_time <= now`)
  //   strictly outranks a non-immediate candidate (including an overdue barrier whose
  //   `*wait_for_vsync_edge <= now`), making `ShouldPreempt()` asymmetric on immediate-vs-barrier
  //   pairs so a later overdue barrier cannot replace a due-now wakeup.
  // - Otherwise compares by `WakeupOrderKey()`.
  bool ShouldPreempt(const ScheduledFrameTimes& current, zx::time now) const {
    const bool this_immediate = !wait_for_vsync_edge.has_value() && wakeup_time <= now;
    const bool current_immediate =
        !current.wait_for_vsync_edge.has_value() && current.wakeup_time <= now;
    if (this_immediate != current_immediate) {
      return this_immediate;
    }
    return Precedes(current);
  }

 private:
  // Expected wakeup time for arbitration (`wait_for_vsync_edge` when waiting on a hardware edge,
  // otherwise `wakeup_time`).
  zx::time effective_wakeup_time() const { return wait_for_vsync_edge.value_or(wakeup_time); }

  // Strict weak ordering key: `(effective_wakeup_time(), target_presentation_time,
  // wait_for_vsync_edge.has_value())`. A deterministic timer (`false`) wins ties against a
  // VSync-edge barrier (`true`) at the same `(effective_wakeup_time(), target_presentation_time)`
  // so non-barrier wakeups are not needlessly held behind an external hardware edge.
  auto WakeupOrderKey() const {
    return std::tuple(effective_wakeup_time(), target_presentation_time,
                      wait_for_vsync_edge.has_value());
  }

  bool Precedes(const ScheduledFrameTimes& other) const {
    return WakeupOrderKey() < other.WakeupOrderKey();
  }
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
// Within each mode, candidate precedence under `ScheduledFrameTimes::ShouldPreempt(..., now)`
// (which orders immediate non-barrier wakeups ahead of `(effective_wakeup_time(),
// target_presentation_time, wait_for_vsync_edge.has_value())`, even when an immediate request
// (`<= now`) has a larger raw `effective_wakeup_time()` than an overdue barrier) is monotonic in
// `requested_presentation_time`. Callers therefore only need to track the minimum requested
// timestamp per mode and pass them together into `FrameSchedulingPolicy::ComputeNextWakeup()`.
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
  // earliest `WakeupOrderKey()` (`(effective_wakeup_time(), target_presentation_time,
  // wait_for_vsync_edge.has_value())`, with immediate non-barrier wakeups preempting overdue
  // barriers). When an armed barrier beats a predicted candidate with an earlier `wakeup_time`,
  // tightens the barrier's fallback `wakeup_time` to `predicted.wakeup_time`. Guarantees
  // `wakeup_time <= target_presentation_time` (DCHECKed by `ApplyUpdates()`).
  // Precondition: `!candidates.empty()`.
  ScheduledFrameTimes ComputeNextWakeup(zx::time now, const WakeupCandidates& candidates) const;

  // Resolves a hardware VSync edge at `edge_time` (observed at `now`) against a `pending` wakeup.
  // Returns updated `ScheduledFrameTimes` (with `wait_for_vsync_edge` cleared,
  // `target_presentation_time = std::max(pending.target_presentation_time, edge_time +
  // vsync_interval)`, and `wakeup_time = std::min(now, target_presentation_time)`) if `pending` has
  // an armed barrier satisfied by `edge_time >= std::max(zx::time(0), *pending.wait_for_vsync_edge
  // - vsync_interval / 2)`, or `std::nullopt` if the edge does not release the barrier.
  // Precondition: `vsync_interval > zx::duration(0)`.
  static std::optional<ScheduledFrameTimes> ResolveHardwareVsyncEdge(
      const ScheduledFrameTimes& pending, zx::time edge_time, zx::time now,
      zx::duration vsync_interval);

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
  // Subtracts non-negative `duration` from `time`, clamping at `zx::time(0)` (rather than
  // saturating negative via `zx::time::operator-`).
  static zx::time ClampSubToZero(zx::time time, zx::duration duration);

  struct AsapWakeupParams {
    zx::time now;
    zx::time requested_presentation_time;
    // Earliest target based on `last_vsync_time` (and VRR `min_frame_interval`) without advancing
    // by `now`, so future requests stay barrier-eligible across `[preceding_vsync,
    // fallback_wakeup)` under single-period positive VSync jitter. `ComputeAsapWakeup()` derives
    // the `now`-advanced `earliest_target` from this value.
    zx::time unadvanced_earliest_target;
    zx::time last_vsync_time;
    zx::duration vsync_interval;
  };

  // Computes `(wakeup_time, target_presentation_time, wait_for_vsync_edge)` for a client
  // `requested_presentation_time` from a `schedule_asap` session (or `ForceRenderFrame()`).
  // Subclass postconditions: `wakeup_time <= target_presentation_time`, and precedence under
  // `ScheduledFrameTimes::ShouldPreempt(..., now)` is monotonically non-decreasing in
  // `requested_presentation_time` (even when an immediate request `<= now` has a larger raw
  // `effective_wakeup_time()` than an overdue barrier).
  virtual ScheduledFrameTimes ComputeAsapTargetAndWakeup(
      zx::time now, zx::time requested_presentation_time) const = 0;

  // Computes `(wakeup_time, target_presentation_time)` for a client `requested_presentation_time`
  // from a predicted (non-ASAP) session.
  // Subclass postconditions: `wakeup_time <= target_presentation_time`, and
  // `(wakeup_time, target_presentation_time)` is monotonically non-decreasing in
  // `requested_presentation_time`.
  virtual ScheduledFrameTimes ComputePredictedTargetAndWakeup(
      zx::time now, zx::time requested_presentation_time) const = 0;

  // Shared ASAP wakeup calculation given `unadvanced_earliest_target` and VSync grid
  // (`last_vsync_time`, `vsync_interval`), deriving `earliest_target` by advancing onto the grid at
  // or after `max(now, unadvanced_earliest_target)`:
  // - Immediate / earliest-slot requests (`requested <= now` or `requested <=
  //   unadvanced_earliest_target`): wake immediately at `min(now, earliest_target)`.
  // - Future requests (`requested > now` and `requested > unadvanced_earliest_target`): project
  //   `future_target` onto the VSync grid. If the preceding edge has already arrived
  //   (`last_vsync_time >= ClampSubToZero(preceding_vsync, vsync_interval / 2)`), the midpoint
  //   fallback has already elapsed (`now >= fallback_wakeup`), or `requested <= earliest_target`
  //   after a multi-period VSync gap (`preceding_vsync - last_vsync_time > vsync_interval`), wake
  //   immediately at `min(now, future_target)` without a barrier; otherwise arm a hardware
  //   VSync-edge barrier at `future_target - vsync_interval` with a midpoint fallback timer at
  //   `future_target - vsync_interval / 2` (never consulting `FramePredictor`), so Scenic wakes
  //   immediately on the real hardware edge with full render headroom and zero early-latch risk
  //   across `+/-vsync_interval / 2` jitter, and still retains `vsync_interval / 2` headroom if
  //   hardware edges are unavailable (e.g., dark display, VRR self-refresh idle, or headless
  //   tests).
  // Precondition: `params.vsync_interval > zx::duration(0)` and, when
  // `params.requested_presentation_time > params.now` and
  // `params.requested_presentation_time > params.unadvanced_earliest_target`, the projected
  // `future_target` is `>= params.now`.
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
