// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCHEDULING_DEFAULT_FRAME_SCHEDULER_H_
#define SRC_UI_SCENIC_LIB_SCHEDULING_DEFAULT_FRAME_SCHEDULER_H_

#include <lib/async/cpp/task.h>
#include <lib/async/dispatcher.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/trace/event.h>
#include <lib/zx/time.h>

#include <algorithm>
#include <cstdint>
#include <deque>
#include <map>
#include <memory>
#include <optional>
#include <queue>
#include <unordered_map>
#include <unordered_set>
#include <vector>

#include "src/lib/fxl/macros.h"
#include "src/lib/fxl/memory/weak_ptr.h"
#include "src/ui/scenic/lib/scheduling/frame_predictor.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduler.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduling_policy.h"
#include "src/ui/scenic/lib/scheduling/frame_stats.h"
#include "src/ui/scenic/lib/scheduling/vsync_timing.h"

namespace scheduling {

using UpdateSessions = fit::function<void(
    const std::unordered_map<SessionId, PresentId>& sessions_to_update, uint64_t trace_id)>;
using OnCpuWorkDone = fit::function<void()>;
using OnFramePresented = fit::function<void(
    const std::unordered_map<SessionId, std::map<PresentId, /*latched_time*/ zx::time>>&
        latched_times,
    PresentTimestamps present_times)>;
using RenderScheduledFrame =
    fit::function<void(uint64_t frame_number, zx::time presentation_time, FramePresentedCallback)>;
using NotifyExpectedPresentCallback =
    fit::function<void(zx::time expected_present_time, zx::duration frame_interval)>;

// Selects the display-mode scheduling policy used by `DefaultFrameScheduler`.
enum class SchedulingMode : uint8_t {
  kFixedRate,
  kVrr,
};

// TODOs can be found in the frame scheduler epic: https://fxbug.dev/42098599. Any new bugs filed
// concerning the frame scheduler should be added to it as well.

// `DefaultFrameScheduler` is the source of a number of events:
// - `UpdateSessions`: Fired when CPU should be done apply any pending updates to the scene graph
//   and prepare for rendering.
// - `OnCpuWorkDone`: Fired when CPU work has completed.
// - `OnFramePresented`: Fired when the renderer has signaled that the previous frame was presented
//   to the display.
// - `RenderScheduledFrame`: Fired when non-CPU-based rendering should begin.
class DefaultFrameScheduler final : public FrameScheduler {
 public:
  explicit DefaultFrameScheduler(std::unique_ptr<FramePredictor> predictor,
                                 inspect::Node inspect_node = inspect::Node(),
                                 metrics::Metrics* metrics_logger = nullptr);
  ~DefaultFrameScheduler();

  // Set the renderer, session updaters, and display scheduling mode to be used. Can only be called
  // once.
  // - `vsync_timing`: must be non-null (enforced by `FX_CHECK`).
  // - `scheduling_mode`: selects fixed-rate (`kFixedRate`) vs. VRR (`kVrr`) frame scheduling.
  //   `kFixedRate` ignores `vsync_timing->min_frame_interval()` and never invokes
  //   `notify_expected_present`.
  // - `notify_expected_present`: optional callback invoked for forwarded VRR cadence hints; may be
  //   null if the display does not consume expected-present hints.
  void Initialize(std::shared_ptr<const VsyncTiming> vsync_timing, UpdateSessions update_sessions,
                  OnCpuWorkDone on_cpu_work_done, OnFramePresented on_frame_presented,
                  RenderScheduledFrame render_scheduled_frame, SchedulingMode scheduling_mode,
                  NotifyExpectedPresentCallback notify_expected_present = nullptr);

  // Notifies the scheduler that a real hardware VSync edge occurred at `edge_time`.
  //
  // Contracts:
  // - Main thread only (must run on the owning dispatcher thread).
  // - Must be invoked after `VsyncTiming` has been updated for `edge_time` and after any
  //   `FramePresentedCallback` for the same VSync has been delivered. For GPU-composited frames,
  //   deferred callbacks in `ReleaseFenceManager` rely on `render_finished_fence` signaling before
  //   scanout so `HandleFramePresented()` runs before `OnHardwareVsyncEdge()`.
  //
  // Handles both future-target and VRR in-flight-paced VSync-edge barriers: if a pending wakeup is
  // waiting on a barrier satisfied by `edge_time >= barrier - vsync_interval / 2`, clears the
  // barrier (including `is_in_flight_paced`) via
  // `FrameSchedulingPolicy::ResolveHardwareVsyncEdge()`, extends `next_target_presentation_time_`
  // to `edge_time + vsync_interval` if `edge_time` arrived late, clamps `wakeup_time_` to `min(now,
  // next_target_presentation_time_)`, and reposts `frame_render_task_`.
  void OnHardwareVsyncEdge(zx::time edge_time);

  // Switches the active VSync timing source (and optionally `SchedulingMode`) used for frame
  // scheduling (e.g. when switching the active display on a foldable device).
  // Preconditions: must be called after `Initialize()`, on the main thread, with
  // `vsync_timing != nullptr`.
  void SetVsyncTiming(std::shared_ptr<const VsyncTiming> vsync_timing,
                      std::optional<SchedulingMode> scheduling_mode = std::nullopt);

  // `FrameScheduler`
  void SetRenderContinuously(bool render_continuously) override;

  // Renders a frame as soon as possible even if no session has a pending update.
  // Used when the display is powered on again, so that the current scene is shown
  // without waiting for a client to present.
  void ForceRenderFrame();

  // `FrameScheduler`
  void ScheduleUpdateForSession(zx::time presentation_time, SchedulingIdPair id_pair,
                                bool squashable, bool schedule_asap) override;

  // `FrameScheduler`
  // Calls before `Initialize()`, or outside `SchedulingMode::kVrr` with `schedule_asap`, are
  // dropped.
  void NotifyExpectedPresent(SessionId session_id, zx::time expected_present_time,
                             zx::duration frame_interval, bool schedule_asap) override;

  // `FrameScheduler`
  std::vector<FuturePresentationInfo> GetFuturePresentationInfos(
      zx::duration requested_prediction_span) override;

  // `FrameScheduler`
  void SetSessionSkipsOnFramePresented(SessionId session_id) override;

  // `FrameScheduler`
  void RemoveSession(SessionId session_id) override;

  // Returns the scheduled frame wakeup time while `frame_render_task_` is pending (or the target
  // hardware edge when waiting on a VSync-edge barrier), or `std::nullopt` when idle. Main thread
  // only.
  std::optional<zx::time> next_wakeup() const {
    if (!frame_render_task_.is_pending()) {
      return std::nullopt;
    }
    return pending_vsync_edge_barrier_.has_value() ? pending_vsync_edge_barrier_->edge_time
                                                   : wakeup_time_;
  }

  // Test-only: returns the number of `presents_` entries currently tracked for `session_id`.
  size_t GetPresentCountForTest(SessionId session_id) const;

  constexpr static zx::duration kMinPredictedFrameDuration = zx::msec(0);
  constexpr static zx::duration kInitialRenderDuration = zx::msec(5);
  constexpr static zx::duration kInitialUpdateDuration = zx::msec(1);

  // Log some information that can be used to decide if Scenic is making progress.
  void LogPeriodicDebugInfo();

 private:
  bool SkipsOnFramePresented(SessionId session_id) const;

  void HandleFramePresented(uint64_t frame_number, zx::time render_start_time,
                            zx::time target_presentation_time, const Timestamps& timestamps);

  // Requests a new frame to be drawn for `candidates`, delegating target/wakeup calculation to
  // `FrameSchedulingPolicy::ComputeNextWakeup()`. Replaces a pending wakeup when
  // `next.ShouldPreempt(current, now)` holds, or tightens a pending non-paced barrier's fallback
  // `wakeup_time_` when an arriving candidate needs an earlier deterministic wakeup.
  void RequestFrame(const WakeupCandidates& candidates);

  // Collects the earliest ready `schedule_asap` and predicted requests across all updatable
  // sessions in `pending_present_requests_`.
  WakeupCandidates CollectPendingWakeupCandidates() const;

  // Check if there are pending updates across updatable sessions, and if so request a frame for
  // whichever session's next update requires the earliest wakeup.
  void HandleNextFrameRequest();

  // Re-arms `frame_render_task_` for any pending session updates, `force_render_next_frame_`,
  // `deferred_render_`, or `render_continuously_`.
  void ReschedulePendingWakeup();

  // Update the global scene and then draw it... maybe.  There are multiple reasons why this might
  // not happen.  For example, the swapchain might apply back-pressure if we can't hit our target
  // frame rate. Or, the frame before this one has yet to finish rendering. Etc.
  void MaybeRenderFrame(async_dispatcher_t*, async::TaskBase*, zx_status_t);

  struct ApplyUpdatesResult {
    bool needs_render = false;
    std::optional<zx::time> min_asap_requested_time;
  };

  // Executes updates that are scheduled up to and including a given presentation time.
  ApplyUpdatesResult ApplyUpdates(zx::time target_presentation_time, zx::time latched_time,
                                  uint64_t frame_number);

  // Return true if there are any scheduled session updates that have not yet been applied.
  bool HaveUpdatableSessions() const { return !pending_present_requests_.empty(); }

  // Signal all `SessionUpdaters` that frames up to `frame_number` have been presented.
  void SignalPresentedUpTo(uint64_t frame_number, zx::time actual_presentation_time,
                           zx::duration presentation_interval);

  // Get map of latch times for each present up to `id_pair.present_id` for `id_pair.session_id`.
  std::map<PresentId, zx::time> ExtractLatchTimestampsUpTo(SchedulingIdPair id_pair);

  // Set all unset latched times for each registered present of `session_id`, up to and including
  // `present_id`.
  void SetLatchedTimeForPresentsUpTo(SchedulingIdPair id_pair, zx::time latched_time);

  struct CollectedUpdates {
    std::unordered_map<SessionId, PresentId> updates;
    std::optional<zx::time> min_asap_requested_time;
  };

  // Extracts all presents that should be updated this frame and returns them as a map of
  // `SessionIds` to the last `PresentId` that should be updated for that session, along with the
  // minimum `requested_presentation_time` across any collected `schedule_asap` presents.
  CollectedUpdates CollectUpdatesForThisFrame(zx::time target_presentation_time);

  // Records latch times for sessions that receive `OnFramePresented` and queues the frame's
  // updates for `SignalPresentedUpTo()`.
  void PrepareUpdates(const std::unordered_map<SessionId, PresentId>& updates,
                      zx::time latched_time, uint64_t frame_number);

  struct PresentRequest {
    // Unsnapped requested presentation time from `ScheduleUpdateForSession()`. Snapped against
    // current `vsync_timing_` at scheduling time and against `target_presentation_time` at
    // collection time so VSync jitter or `vsync_interval` updates do not stale-snap queued
    // requests.
    zx::time requested_presentation_time;
    trace_flow_id_t flow_id;
    // Determines if this Present can be combined with following Presents, or must be displayed for
    // at least one frame.
    bool squashable;
    bool schedule_asap;
  };
  // Map of all pending `Present` calls ordered by `SessionId` and then `PresentId`.
  std::map<SchedulingIdPair, PresentRequest> pending_present_requests_;

  std::unordered_set<SessionId> sessions_with_unsquashable_updates_pending_presentation_;

  struct FrameUpdate {
    uint64_t frame_number = 0;
    zx::time latched_time = zx::time(0);
    // Inline storage for the common single-session frame to avoid a per-frame heap allocation.
    std::optional<SchedulingIdPair> first_session;
    std::vector<SchedulingIdPair> extra_sessions;

    bool empty() const { return !first_session.has_value() && extra_sessions.empty(); }

    void AddSession(SchedulingIdPair id_pair) {
      if (!first_session.has_value()) {
        first_session = id_pair;
      } else {
        extra_sessions.push_back(id_pair);
      }
    }

    template <typename Fn>
    void ForEachSession(Fn&& fn) const {
      if (first_session.has_value()) {
        fn(first_session->session_id, first_session->present_id);
      }
      for (const SchedulingIdPair& pair : extra_sessions) {
        fn(pair.session_id, pair.present_id);
      }
    }
  };
  // Queue of per-frame session updates consumed by `SignalPresentedUpTo()`. A frame gets an entry
  // only if it has a session to report or trace: opted-out sessions are included only if "gfx"
  // tracing was on at latch time, for their flow steps, and `SignalPresentedUpTo()` must drop them
  // before building `latched_times`.
  std::queue<FrameUpdate> latched_updates_;

  // Sessions that opted out of `OnFramePresented` callbacks (every `FlatlandFactory` session with
  // `use_flatland2`, plus trusted sessions that set `skips_on_frame_presented`). Kept as a flat
  // vector because live Scenic session counts are small (typically single-digit to low tens), so a
  // cache-friendly linear scan avoids hash-table overhead.
  std::vector<SessionId> sessions_skipping_on_frame_presented_;

  // Reusable scratch buffer for multi-session `SignalPresentedUpTo()` calls.
  std::vector<SchedulingIdPair> reusable_last_updates_;

  // Map of presents to their latched presentation time, holding presents only of sessions that
  // receive `OnFramePresented`.
  std::map<SchedulingIdPair, std::optional<zx::time>> presents_;

  // State for a frame whose updates were latched while a previous frame was still in flight
  // (or before the first frame has ever rendered).
  struct DeferredRender {
    // Minimum `requested_presentation_time` across `schedule_asap` updates latched while deferred.
    std::optional<zx::time> min_asap_requested_time;

    void AddAsap(zx::time requested_time) {
      min_asap_requested_time = min_asap_requested_time.has_value()
                                    ? std::min(*min_asap_requested_time, requested_time)
                                    : requested_time;
    }
  };

  // References.
  async_dispatcher_t* const dispatcher_;
  std::shared_ptr<const VsyncTiming> vsync_timing_ = nullptr;
  UpdateSessions update_sessions_;
  OnCpuWorkDone on_cpu_work_done_;
  OnFramePresented on_frame_presented_;
  RenderScheduledFrame render_scheduled_frame_;
  NotifyExpectedPresentCallback notify_expected_present_;

  // State.
  // Frame number is 1-based so that `last_presented_frame_number_` can remain unsigned.
  uint64_t frame_number_ = 1;
  uint64_t last_presented_frame_number_ = 0;
  // Non-empty when a frame still needs to be rendered. Starts active before frame 1 so the first
  // frame renders on initial wakeup even if no session updates remain (preserving the prior
  // `last_frame_is_presented_ = false` startup behavior), and is also set whenever
  // `MaybeRenderFrame()` defers due to the one-frame-in-flight limit. Cleared once a render starts.
  std::optional<DeferredRender> deferred_render_{DeferredRender{}};
  std::deque<zx::time> outstanding_latch_points_;
  bool render_continuously_ = false;
  // Set by `ForceRenderFrame()`; cleared when the forced frame starts rendering.
  bool force_render_next_frame_ = false;
  zx::time wakeup_time_;
  zx::time next_target_presentation_time_;
  // When set while `frame_render_task_` is pending, `frame_render_task_` holds a fallback timer
  // (`wakeup_time_`, either the barrier's fallback or tightened to a competing predicted session's
  // wakeup for non-paced barriers) while waiting for a real hardware edge at or after
  // `pending_vsync_edge_barrier_->edge_time - (vsync_interval / 2)`. Cleared on cancel, task fire,
  // hardware-edge promotion, or replacement by a non-barrier wakeup.
  std::optional<VsyncEdgeBarrier> pending_vsync_edge_barrier_;
  // Moved into `scheduling_policy_` when `Initialize()` selects fixed-rate vs. VRR scheduling.
  std::unique_ptr<FramePredictor> frame_predictor_;
  std::unique_ptr<FrameSchedulingPolicy> scheduling_policy_;
  SchedulingMode scheduling_mode_ = SchedulingMode::kFixedRate;
  std::optional<zx::time> in_flight_target_presentation_time_;

  // The async task that wakes up to start rendering.
  async::TaskMethod<DefaultFrameScheduler, &DefaultFrameScheduler::MaybeRenderFrame>
      frame_render_task_{this};

  uint64_t wakeups_without_render_ = 0;
  zx::time last_successful_update_start_time_ = zx::time(0);
  zx::time last_successful_target_presentation_time_ = zx::time(0);

  inspect::Node inspect_node_;
  inspect::UintProperty inspect_frame_number_;
  inspect::LazyNode inspect_lazy_values_;

  FrameStats stats_;

  fxl::WeakPtrFactory<DefaultFrameScheduler> weak_factory_;  // must be last

  FXL_DISALLOW_COPY_AND_ASSIGN(DefaultFrameScheduler);
};

}  // namespace scheduling

#endif  // SRC_UI_SCENIC_LIB_SCHEDULING_DEFAULT_FRAME_SCHEDULER_H_
