// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCHEDULING_FRAME_SCHEDULING_POLICY_H_
#define SRC_UI_SCENIC_LIB_SCHEDULING_FRAME_SCHEDULING_POLICY_H_

#include <lib/zx/time.h>

#include <algorithm>
#include <memory>
#include <optional>
#include <tuple>
#include <vector>

#include "src/ui/scenic/lib/scheduling/frame_predictor.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduler.h"
#include "src/ui/scenic/lib/scheduling/vsync_timing.h"

namespace scheduling {

// Hardware VSync-edge barrier paired with a fallback timer on `ScheduledFrameTimes::wakeup_time`.
//
// Bundling `edge_time` and `is_in_flight_paced` into a single optional value guarantees that
// `is_in_flight_paced` can never be set without an active barrier.
struct VsyncEdgeBarrier {
  zx::time edge_time;
  // True when armed for VRR in-flight ASAP pacing (waiting on `*in_flight_target` while an earlier
  // Scenic frame is in flight); false when armed for a future `schedule_asap` target.
  bool is_in_flight_paced = false;
};

struct ScheduledFrameTimes {
  // Deterministic timer deadline: the actual wakeup time when `vsync_edge_barrier` is unset, or
  // the fallback timer when `vsync_edge_barrier` is set (see `vsync_edge_barrier` for the two
  // fallback formulas; for non-paced barriers, may also be tightened to a competing predicted
  // session's earlier wakeup).
  zx::time wakeup_time;
  zx::time target_presentation_time;
  // When set, Scenic waits for a real hardware VSync edge at or after
  // `vsync_edge_barrier->edge_time - (vsync_interval / 2)` (before the fallback timer fires)
  // before waking; `wakeup_time` acts as a fallback timer when hardware ticks are unavailable
  // (e.g., dark display, VRR self-refresh idle, or headless unit tests), preserving render
  // headroom.
  //
  // Used in two cases:
  // 1. Future `schedule_asap` requests (`snapped > now` and `snapped >
  //    unadvanced_earliest_target`): `is_in_flight_paced = false`, waiting on the hardware edge
  //    immediately preceding `target_presentation_time` with midpoint fallback
  //    `target_presentation_time - vsync_interval / 2`.
  // 2. VRR `schedule_asap` requests targeting `earliest_allowed_vsync_time` while an earlier
  //    Scenic frame is still in flight (`*in_flight_target < earliest_allowed_vsync_time` and
  //    `now < fallback_wakeup`): `is_in_flight_paced = true`, waiting on `*in_flight_target` with
  //    fallback `min(earliest_target, *in_flight_target + vsync_interval / 2)` so
  //    `HandleFramePresented()` normally promotes first without a premature `MaybeRenderFrame()`
  //    wakeup or spurious drop event.
  std::optional<VsyncEdgeBarrier> vsync_edge_barrier;

  // Returns true if this candidate should replace `current` at `now`:
  // - Any immediate non-barrier wakeup (`!vsync_edge_barrier.has_value() && wakeup_time <= now`)
  //   strictly outranks a non-immediate candidate (including an overdue barrier whose
  //   `vsync_edge_barrier->edge_time <= now`), making `ShouldPreempt()` asymmetric on
  //   immediate-vs-barrier pairs so a later overdue barrier cannot replace a due-now wakeup.
  //   (Active VRR in-flight-paced barriers remain protected while a frame is still in flight
  //   because `ComputeAsapWakeup()` keeps returning a paced barrier across `[in_flight_target,
  //   fallback_wakeup)` until `OnFramePresented()` clears `in_flight_target_presentation_time_`.)
  // - Otherwise compares by `WakeupOrderKey()`.
  bool ShouldPreempt(const ScheduledFrameTimes& current, zx::time now) const {
    const bool this_immediate = !vsync_edge_barrier.has_value() && wakeup_time <= now;
    const bool current_immediate =
        !current.vsync_edge_barrier.has_value() && current.wakeup_time <= now;
    if (this_immediate != current_immediate) {
      return this_immediate;
    }
    return Precedes(current);
  }

 private:
  // Expected wakeup time for arbitration (`vsync_edge_barrier->edge_time` when waiting on a
  // hardware edge, otherwise `wakeup_time`).
  zx::time effective_wakeup_time() const {
    return vsync_edge_barrier.has_value() ? vsync_edge_barrier->edge_time : wakeup_time;
  }

  // Strict weak ordering key: `(effective_wakeup_time(), target_presentation_time,
  // vsync_edge_barrier.has_value(), is_in_flight_paced)`. A deterministic timer (`false`) wins
  // ties against a VSync-edge barrier (`true`), and a non-paced barrier (`false`) wins ties
  // against an in-flight-paced barrier (`true`) so a dropped or early present does not cancel a
  // non-paced wakeup sharing the same `(effective_wakeup_time(), target_presentation_time)`.
  auto WakeupOrderKey() const {
    return std::tuple(effective_wakeup_time(), target_presentation_time,
                      vsync_edge_barrier.has_value(),
                      vsync_edge_barrier.has_value() && vsync_edge_barrier->is_in_flight_paced);
  }

  bool Precedes(const ScheduledFrameTimes& other) const {
    return WakeupOrderKey() < other.WakeupOrderKey();
  }
};

// Frame completion state passed to `FrameSchedulingPolicy::OnFramePresented()`.
struct PresentedFrameInfo {
  // Actual presentation time, or `std::nullopt` if the frame was dropped (`kTimeDropped`).
  std::optional<zx::time> actual_presentation_time;
  // Currently pending wakeup, or `std::nullopt` if none is pending.
  std::optional<ScheduledFrameTimes> pending_wakeup;
};

// Pending wakeup candidates partitioned by client scheduling mode (`schedule_asap` vs. predicted).
//
// Requested timestamps are raw (unsnapped) client presentation times; each policy snaps them
// against current `vsync_timing_` when computing wakeups.
//
// Within each mode, candidate precedence under `ScheduledFrameTimes::ShouldPreempt(..., now)`
// (which orders immediate non-barrier wakeups ahead of `(effective_wakeup_time(),
// target_presentation_time, vsync_edge_barrier.has_value(), is_in_flight_paced)`, even when an
// immediate request (`<= now`) has a larger raw `effective_wakeup_time()` than an overdue barrier)
// is monotonic in `requested_presentation_time`. Callers therefore only need to track the minimum
// requested timestamp per mode and pass them together into
// `FrameSchedulingPolicy::ComputeNextWakeup()`.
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

  // Updates the VSync timing source used by this scheduling policy (e.g., when switching the
  // active display on a multi-display device).
  // Precondition: `vsync_timing != nullptr`.
  virtual void SetVsyncTiming(std::shared_ptr<const VsyncTiming> vsync_timing) = 0;

  // Transfers ownership of the underlying `FramePredictor` out of this policy so
  // `DefaultFrameScheduler` can rebuild a policy with a different `SchedulingMode` without losing
  // predictor history. The policy must not be used after calling this.
  virtual std::unique_ptr<FramePredictor> TakeFramePredictor() = 0;

  // Evaluates all non-empty raw (unsnapped) candidates in `candidates` at `now` (snapping them
  // against current `vsync_timing_` inside the policy) and returns the winning candidate under
  // `ScheduledFrameTimes::ShouldPreempt(..., now)`. When an armed non-paced barrier beats a
  // predicted candidate with an earlier `wakeup_time`, tightens the barrier's fallback
  // `wakeup_time` to `predicted.wakeup_time`. Guarantees `wakeup_time <= target_presentation_time`
  // (DCHECKed by `ApplyUpdates()`).
  // Precondition: `!candidates.empty()`.
  ScheduledFrameTimes ComputeNextWakeup(zx::time now, const WakeupCandidates& candidates) const;

  // Resolves a hardware VSync edge at `edge_time` (observed at `now`) against a `pending` wakeup.
  // Returns updated `ScheduledFrameTimes` (with `vsync_edge_barrier` cleared, including any
  // `is_in_flight_paced` flag, `target_presentation_time =
  // std::max(pending.target_presentation_time, edge_time + vsync_interval)`, and `wakeup_time =
  // std::min(now, target_presentation_time)`) if `pending` has an armed barrier satisfied by
  // `edge_time >= std::max(zx::time(0), pending.vsync_edge_barrier->edge_time - vsync_interval /
  // 2)`, or `std::nullopt` if the edge does not release the barrier.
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
  // started by `OnFrameRenderStarted()`. Returns true if `info.pending_wakeup` is invalidated and
  // must be cancelled before re-requesting pending updates (policy-specific; see
  // `VrrSchedulingPolicy` for VRR invalidation and barrier-handoff rules).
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
    // Client presentation time already snapped against current `vsync_timing_`.
    zx::time snapped_requested_presentation_time;
    // Earliest target based on `last_vsync_time` (and VRR `min_frame_interval`) without advancing
    // by `now`, so future requests stay barrier-eligible across `[preceding_vsync,
    // fallback_wakeup)` under single-period positive VSync jitter. `ComputeAsapWakeup()` derives
    // the `now`-advanced `earliest_target` from this value.
    zx::time unadvanced_earliest_target;
    zx::time last_vsync_time;
    zx::duration vsync_interval;
    std::optional<zx::time> in_flight_target_presentation_time;
  };

  // Computes `(wakeup_time, target_presentation_time, vsync_edge_barrier)` for a raw (unsnapped)
  // client `requested_presentation_time` from a `schedule_asap` session (or `ForceRenderFrame()`),
  // snapping it here against current `vsync_timing_`. On VRR displays, the result also depends on
  // any in-flight frame.
  // Subclass postconditions: `wakeup_time <= target_presentation_time`, and precedence under
  // `ScheduledFrameTimes::ShouldPreempt(..., now)` is monotonically non-decreasing in
  // `requested_presentation_time` (even when an immediate request `<= now` has a larger raw
  // `effective_wakeup_time()` than an overdue barrier).
  virtual ScheduledFrameTimes ComputeAsapTargetAndWakeup(
      zx::time now, zx::time requested_presentation_time) const = 0;

  // Computes `(wakeup_time, target_presentation_time)` for a raw (unsnapped) client
  // `requested_presentation_time` from a predicted (non-ASAP) session, snapping it here against
  // current `vsync_timing_`.
  // Subclass postconditions: `wakeup_time <= target_presentation_time`, and
  // `(wakeup_time, target_presentation_time)` is monotonically non-decreasing in
  // `requested_presentation_time`.
  virtual ScheduledFrameTimes ComputePredictedTargetAndWakeup(
      zx::time now, zx::time requested_presentation_time) const = 0;

  // Shared ASAP wakeup calculation given `unadvanced_earliest_target`, VSync grid
  // (`last_vsync_time`, `vsync_interval`), and optional `in_flight_target_presentation_time`,
  // deriving `earliest_target` by advancing onto the grid at or after
  // `max(now, unadvanced_earliest_target)`:
  // - Immediate / earliest-slot requests (`snapped_requested_presentation_time <= now` or
  //   `snapped_requested_presentation_time <= unadvanced_earliest_target`) with no active
  //   in-flight pacing window (`in_flight_target` unset, `>= earliest_target`, or `now >=
  //   fallback_wakeup`): wake immediately at `min(now, earliest_target)`. On VRR displays this is
  //   safe because drivers hold configs submitted during the previous frame's hardware transfer
  //   across `min_frame_interval`; an earlier Scenic frame still in flight is a separate limit
  //   (the one-frame-in-flight check in `MaybeRenderFrame()`) handled by the next case.
  // - Immediate / earliest-slot requests while an earlier Scenic frame is in flight
  //   (`*in_flight_target < earliest_target` and `now < fallback_wakeup`, e.g., steady-state
  //   120@240): arm an in-flight-paced VSync-edge barrier at `*in_flight_target` (fallback
  //   `min(earliest_target, *in_flight_target + vsync_interval / 2)`). Checking `now <
  //   fallback_wakeup` (rather than `now < *in_flight_target`) keeps a second ASAP request
  //   arriving during positive jitter from preempting the active barrier while the frame is still
  //   in flight; once `OnFramePresented()` clears `in_flight_target_presentation_time_`,
  //   subsequent requests wake immediately. On normal presentation, `Display::OnVsync()` runs
  //   `HandleFramePresented()` before `OnHardwareVsyncEdge()`, promoting wakeup to `now` without a
  //   premature `MaybeRenderFrame()` call or spurious drop event (for callback latency up to
  //   `vsync_interval / 2`). For paced frames, `ApplyUpdates()` runs after the present callback
  //   (just before rendering) so the post-callback window covers both update application and
  //   rendering; in return, each paced frame avoids a wasted wakeup and spurious drop event, and
  //   updates arriving before the callback still squash into the same frame.
  // - Future requests (`snapped_requested_presentation_time > now` and
  //   `snapped_requested_presentation_time > unadvanced_earliest_target`): project `future_target`
  //   onto the VSync grid. If the preceding edge has already arrived (`last_vsync_time >=
  //   ClampSubToZero(preceding_vsync, vsync_interval / 2)`), the midpoint fallback has already
  //   elapsed (`now >= fallback_wakeup`), or `snapped_requested_presentation_time <=
  //   earliest_target` after a multi-period VSync gap (`preceding_vsync - last_vsync_time >
  //   vsync_interval`), wake immediately at `min(now, future_target)` without a barrier; otherwise
  //   arm a hardware VSync-edge barrier at `future_target - vsync_interval` with a midpoint
  //   fallback timer at `future_target - vsync_interval / 2` (never consulting `FramePredictor`),
  //   so Scenic wakes immediately on the real hardware edge with full render headroom and zero
  //   early-latch risk across `+/-vsync_interval / 2` jitter, and still retains `vsync_interval /
  //   2` headroom if hardware edges are unavailable (e.g., dark display, VRR self-refresh idle, or
  //   headless tests).
  // Precondition: `params.vsync_interval > zx::duration(0)` and, when
  // `params.snapped_requested_presentation_time > params.now` and
  // `params.snapped_requested_presentation_time > params.unadvanced_earliest_target`, the
  // projected `future_target` is `>= params.now`.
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
