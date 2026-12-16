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

#include <optional>
#include <queue>

#include "src/lib/fxl/macros.h"
#include "src/lib/fxl/memory/weak_ptr.h"
#include "src/ui/scenic/lib/scheduling/frame_predictor.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduler.h"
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

  // Set the renderer and session updaters to be used. Can only be called once.
  // `session_updaters` will be called in this order for every event.
  void Initialize(std::shared_ptr<const VsyncTiming> vsync_timing, UpdateSessions update_sessions,
                  OnCpuWorkDone on_cpu_work_done, OnFramePresented on_frame_presented,
                  RenderScheduledFrame render_scheduled_frame,
                  NotifyExpectedPresentCallback notify_expected_present = nullptr);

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
  void NotifyExpectedPresent(SessionId session_id, zx::time expected_present_time,
                             zx::duration frame_interval, bool schedule_asap) override;

  // `FrameScheduler`
  std::vector<FuturePresentationInfo> GetFuturePresentationInfos(
      zx::duration requested_prediction_span) override;

  // `FrameScheduler`
  void RemoveSession(SessionId session_id) override;

  // Returns the scheduled frame wakeup time while `frame_render_task_` is pending, or
  // `std::nullopt` when no frame wakeup is scheduled. Main thread only.
  std::optional<zx::time> next_wakeup() const {
    return frame_render_task_.is_pending() ? std::optional<zx::time>(wakeup_time_) : std::nullopt;
  }

  constexpr static zx::duration kMinPredictedFrameDuration = zx::msec(0);
  constexpr static zx::duration kInitialRenderDuration = zx::msec(5);
  constexpr static zx::duration kInitialUpdateDuration = zx::msec(1);

  // Log some information that can be used to decide if Scenic is making progress.
  void LogPeriodicDebugInfo();

 private:
  void HandleFramePresented(uint64_t frame_number, zx::time render_start_time,
                            zx::time target_presentation_time, const Timestamps& timestamps);

  // Requests a new frame to be drawn, which schedules the next wake up time for rendering. If we've
  // already scheduled a wake up time, it checks if it needs rescheduling and deals with it
  // appropriately.
  // If `schedule_asp` is given, immediately starts the render.
  void RequestFrame(zx::time requested_presentation_time, bool schedule_asap);

  // Check if there are pending updates across updatable sessions, and if so request a frame for
  // whichever session's next update requires the earliest wakeup.
  void HandleNextFrameRequest();

  // Update the global scene and then draw it... maybe.  There are multiple reasons why this might
  // not happen.  For example, the swapchain might apply back-pressure if we can't hit our target
  // frame rate. Or, the frame before this one has yet to finish rendering. Etc.
  void MaybeRenderFrame(async_dispatcher_t*, async::TaskBase*, zx_status_t);

  // Computes the target presentation time for the requested presentation time, and a wake-up time
  // that is early enough to start rendering in order to hit the target presentation time. These
  // times are guaranteed to be in the future.
  std::pair<zx::time, zx::time> ComputePresentationAndWakeupTimesForTargetTime(
      const zx::time& requested_presentation_time, bool schedule_asap) const;

  // Returns the latest known presented or in-flight target presentation time (`zx::time(0)` before
  // any frame has been presented or launched).
  zx::time LastOrInFlightPresentTime() const;

  // Cancels any pending frame wakeup whose target VSync now violates `min_frame_interval` after a
  // late presentation. Reads `last_actual_presentation_time_` without re-posting, so callers must
  // reset `in_flight_target_presentation_time_` first and re-request all pending wakeup reasons.
  void CancelPendingWakeupIfViolatesMinFrameInterval();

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

  // Prepares all per-present data for later `OnFrameRendered` and `OnFramePresented` events.
  void PrepareUpdates(const std::unordered_map<SessionId, PresentId>& updates,
                      zx::time latched_time, uint64_t frame_number);

  struct PresentRequest {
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
    uint64_t frame_number;
    std::unordered_map<SessionId, PresentId> updated_sessions;
    zx::time latched_time;
  };
  // Queue of session updates mapped to frame numbers. Used in `OnFramePresented`.
  std::queue<FrameUpdate> latched_updates_;

  // Map of all presents to their latched presentation time.
  std::map<SchedulingIdPair, std::optional<zx::time>> presents_;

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
  bool last_frame_is_presented_ = false;
  // Minimum `requested_presentation_time` across `schedule_asap` updates latched while the
  // previous frame was still in flight. Invariant: `!latched_asap_requested_time_.has_value() ||
  // !last_frame_is_presented_`. Cleared once those latched updates start rendering.
  std::optional<zx::time> latched_asap_requested_time_;
  std::deque<zx::time> outstanding_latch_points_;
  bool render_continuously_ = false;
  // Set by `ForceRenderFrame()`; cleared when the forced frame starts rendering.
  bool force_render_next_frame_ = false;
  zx::time wakeup_time_;
  zx::time next_target_presentation_time_;
  // Updated by `MaybeRenderFrame()` and `HandleFramePresented()`, and read by
  // `LastOrInFlightPresentTime()` to enforce `min_frame_interval`.
  zx::time last_actual_presentation_time_ = zx::time(0);
  std::optional<zx::time> in_flight_target_presentation_time_;
  const std::unique_ptr<FramePredictor> frame_predictor_;

  // The async task that wakes up to start rendering.
  async::TaskMethod<DefaultFrameScheduler, &DefaultFrameScheduler::MaybeRenderFrame>
      frame_render_task_{this};

  uint64_t wakeups_without_render_ = 0;

  inspect::Node inspect_node_;
  inspect::UintProperty inspect_frame_number_;
  inspect::UintProperty inspect_wakeups_without_render_;
  inspect::UintProperty inspect_last_successful_update_start_time_;
  inspect::UintProperty inspect_last_successful_target_presentation_time_;

  // These mirror the inspect properties above, which are write-only.  They are used only for
  // logging, not for the frame-scheduling algorithm.
  zx::time last_successful_update_start_time_ = zx::time(0);
  zx::time last_successful_target_presentation_time_ = zx::time(0);

  FrameStats stats_;

  fxl::WeakPtrFactory<DefaultFrameScheduler> weak_factory_;  // must be last

  FXL_DISALLOW_COPY_AND_ASSIGN(DefaultFrameScheduler);
};

}  // namespace scheduling

#endif  // SRC_UI_SCENIC_LIB_SCHEDULING_DEFAULT_FRAME_SCHEDULER_H_
