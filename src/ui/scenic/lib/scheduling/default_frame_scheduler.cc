// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/default_frame_scheduler.h"

#include <lib/async/default.h>
#include <lib/async/time.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/trace/event.h>

#include <algorithm>
#include <iterator>
#include <limits>
#include <sstream>

#include "src/ui/scenic/lib/scheduling/fixed_rate_scheduling_policy.h"
#include "src/ui/scenic/lib/scheduling/vrr_scheduling_policy.h"
#include "src/ui/scenic/lib/utils/logging.h"

namespace {

static const uint64_t kNumDebugFrames = 3;

template <class T>
static void RemoveSessionIdFromMap(scheduling::SessionId session_id,
                                   std::map<scheduling::SchedulingIdPair, T>* map) {
  auto start = map->lower_bound({session_id, 0});
  auto end = map->lower_bound({session_id + 1, 0});
  map->erase(start, end);
}

}  // namespace

namespace scheduling {

DefaultFrameScheduler::DefaultFrameScheduler(std::unique_ptr<FramePredictor> predictor,
                                             inspect::Node inspect_node,
                                             metrics::Metrics* metrics_logger)
    : dispatcher_(async_get_default_dispatcher()),
      frame_predictor_(std::move(predictor)),
      inspect_node_(std::move(inspect_node)),
      stats_(inspect_node_.CreateChild("Frame Stats"), metrics_logger),
      weak_factory_(this) {
  FX_DCHECK(frame_predictor_);

  inspect_frame_number_ = inspect_node_.CreateUint("most_recent_frame_number", frame_number_);
  inspect_lazy_values_ = inspect_node_.CreateLazyValues("FrameSchedulerStats", [this] {
    inspect::Inspector inspector;
    inspect::Node& root = inspector.GetRoot();
    root.CreateUint("wakeups_without_rendering", wakeups_without_render_, &inspector);
    root.CreateUint("last_successful_update_start_time", last_successful_update_start_time_.get(),
                    &inspector);
    root.CreateUint("last_successful_target_presentation_time",
                    last_successful_target_presentation_time_.get(), &inspector);
    return fpromise::make_ok_promise(std::move(inspector));
  });
}

DefaultFrameScheduler::~DefaultFrameScheduler() {}

void DefaultFrameScheduler::Initialize(std::shared_ptr<const VsyncTiming> vsync_timing,
                                       UpdateSessions update_sessions,
                                       OnCpuWorkDone on_cpu_work_done,
                                       OnFramePresented on_frame_presented,
                                       RenderScheduledFrame render_scheduled_frame,
                                       SchedulingMode scheduling_mode,
                                       NotifyExpectedPresentCallback notify_expected_present) {
  FX_CHECK(vsync_timing_ == nullptr) << "Tried to initialize twice";
  FX_CHECK(vsync_timing != nullptr);
  vsync_timing_ = std::move(vsync_timing);
  scheduling_mode_ = scheduling_mode;
  switch (scheduling_mode_) {
    case SchedulingMode::kVrr:
      scheduling_policy_ =
          std::make_unique<VrrSchedulingPolicy>(vsync_timing_, std::move(frame_predictor_));
      break;
    case SchedulingMode::kFixedRate:
      scheduling_policy_ =
          std::make_unique<FixedRateSchedulingPolicy>(vsync_timing_, std::move(frame_predictor_));
      break;
  }
  update_sessions_ = std::move(update_sessions);
  on_cpu_work_done_ = std::move(on_cpu_work_done);
  on_frame_presented_ = std::move(on_frame_presented);
  render_scheduled_frame_ = std::move(render_scheduled_frame);
  notify_expected_present_ = std::move(notify_expected_present);
}

bool DefaultFrameScheduler::SkipsOnFramePresented(SessionId session_id) const {
  return std::ranges::contains(sessions_skipping_on_frame_presented_, session_id);
}

void DefaultFrameScheduler::SetSessionSkipsOnFramePresented(SessionId session_id) {
  FX_DCHECK(!SkipsOnFramePresented(session_id));
  FX_DCHECK(presents_.lower_bound({.session_id = session_id, .present_id = 0}) ==
            presents_.upper_bound(
                {.session_id = session_id, .present_id = std::numeric_limits<PresentId>::max()}))
      << "SetSessionSkipsOnFramePresented() must be called before scheduling updates";
  sessions_skipping_on_frame_presented_.push_back(session_id);
}

size_t DefaultFrameScheduler::GetPresentCountForTest(SessionId session_id) const {
  const auto begin_it = presents_.lower_bound({.session_id = session_id, .present_id = 0});
  const auto end_it = presents_.upper_bound(
      {.session_id = session_id, .present_id = std::numeric_limits<PresentId>::max()});
  return static_cast<size_t>(std::distance(begin_it, end_it));
}

void DefaultFrameScheduler::OnHardwareVsyncEdge(zx::time edge_time) {
  if (!vsync_timing_ || !frame_render_task_.is_pending() ||
      !pending_vsync_edge_barrier_.has_value()) {
    return;
  }

  const zx::time now = zx::time(async_now(dispatcher_));
  const ScheduledFrameTimes pending{
      .wakeup_time = wakeup_time_,
      .target_presentation_time = next_target_presentation_time_,
      .vsync_edge_barrier = pending_vsync_edge_barrier_,
  };
  const std::optional<ScheduledFrameTimes> resolved =
      FrameSchedulingPolicy::ResolveHardwareVsyncEdge(pending, edge_time, now,
                                                      vsync_timing_->vsync_interval());
  if (!resolved.has_value()) {
    return;
  }

  const zx::time barrier = pending_vsync_edge_barrier_->edge_time;
  pending_vsync_edge_barrier_ = resolved->vsync_edge_barrier;
  next_target_presentation_time_ = resolved->target_presentation_time;
  wakeup_time_ = resolved->wakeup_time;

  TRACE_INSTANT("gfx", "DefaultFrameScheduler::OnHardwareVsyncEdge", TRACE_SCOPE_THREAD,
                "edge_time", edge_time.get(), "barrier", barrier.get(), "target_presentation_time",
                next_target_presentation_time_.get(), "wakeup_time", wakeup_time_.get());
  FLATLAND_VERBOSE_LOG << "FrameScheduler::OnHardwareVsyncEdge() edge_time=" << edge_time.get()
                       << "  barrier=" << barrier.get()
                       << "  target=" << next_target_presentation_time_.get()
                       << "  wakeup=" << wakeup_time_.get();

  frame_render_task_.Cancel();
  frame_render_task_.PostForTime(dispatcher_, wakeup_time_);
}

void DefaultFrameScheduler::SetVsyncTiming(std::shared_ptr<const VsyncTiming> vsync_timing,
                                           std::optional<SchedulingMode> scheduling_mode) {
  FX_CHECK(vsync_timing_ != nullptr) << "SetVsyncTiming() called before Initialize()";
  FX_CHECK(vsync_timing != nullptr);
  const SchedulingMode target_mode = scheduling_mode.value_or(scheduling_mode_);
  if (vsync_timing_ == vsync_timing && scheduling_mode_ == target_mode) {
    return;
  }
  vsync_timing_ = std::move(vsync_timing);
  if (scheduling_mode_ != target_mode) {
    scheduling_mode_ = target_mode;
    auto predictor = scheduling_policy_->TakeFramePredictor();
    switch (scheduling_mode_) {
      case SchedulingMode::kVrr:
        scheduling_policy_ =
            std::make_unique<VrrSchedulingPolicy>(vsync_timing_, std::move(predictor));
        break;
      case SchedulingMode::kFixedRate:
        scheduling_policy_ =
            std::make_unique<FixedRateSchedulingPolicy>(vsync_timing_, std::move(predictor));
        break;
    }
    if (in_flight_target_presentation_time_.has_value()) {
      scheduling_policy_->OnFrameRenderStarted(*in_flight_target_presentation_time_);
    }
  } else {
    scheduling_policy_->SetVsyncTiming(vsync_timing_);
  }
  if (frame_render_task_.is_pending()) {
    frame_render_task_.Cancel();
    pending_vsync_edge_barrier_.reset();
    ReschedulePendingWakeup();
  }
}

void DefaultFrameScheduler::NotifyExpectedPresent(SessionId session_id,
                                                  zx::time expected_present_time,
                                                  zx::duration frame_interval, bool schedule_asap) {
  TRACE_DURATION("gfx", "DefaultFrameScheduler::NotifyExpectedPresent", "session_id", session_id,
                 "expected_present_time", expected_present_time.get(), "frame_interval",
                 frame_interval.get(), "schedule_asap", schedule_asap);
  if (!scheduling_policy_ || !scheduling_policy_->ShouldForwardExpectedPresent(schedule_asap)) {
    return;
  }
  if (notify_expected_present_) {
    notify_expected_present_(expected_present_time, frame_interval);
  }
}

void DefaultFrameScheduler::SetRenderContinuously(bool render_continuously) {
  render_continuously_ = render_continuously;
  if (render_continuously_) {
    RequestFrame(WakeupCandidates::Predicted(zx::time(0)));
  }
}

void DefaultFrameScheduler::ForceRenderFrame() {
  force_render_next_frame_ = true;
  RequestFrame(WakeupCandidates::Asap(zx::time(0)));
}

void DefaultFrameScheduler::RequestFrame(const WakeupCandidates& candidates) {
  FX_DCHECK(!candidates.empty());
  FX_DCHECK(HaveUpdatableSessions() || render_continuously_ || deferred_render_.has_value() ||
            force_render_next_frame_);
  FX_DCHECK(scheduling_policy_);

  const zx::time now = zx::time(async_now(dispatcher_));
  const ScheduledFrameTimes next = scheduling_policy_->ComputeNextWakeup(now, candidates);

  TRACE_DURATION("gfx", "DefaultFrameScheduler::RequestFrame", "target_presentation_time",
                 next.target_presentation_time.get() / 1'000'000, "candidate wakeup time",
                 next.wakeup_time.get() / 1'000'000, "current wakeup time",
                 wakeup_time_.get() / 1'000'000, "now", now.get() / 1'000'000, "has_asap",
                 candidates.asap_requested_time.has_value(), "has_predicted",
                 candidates.predicted_requested_time.has_value(), "has_vsync_edge_barrier",
                 next.vsync_edge_barrier.has_value());

  // Output target and wakeup times in nanoseconds.
  // Logging the first few frames to find common startup bugs.
  if (frame_number_ <= kNumDebugFrames) {
    FX_LOGS(DEBUG) << "FrameScheduler::RequestFrame() target="
                   << next.target_presentation_time.get() << "  wakeup=" << next.wakeup_time.get();
  } else {
    FLATLAND_VERBOSE_LOG << "FrameScheduler::RequestFrame() target="
                         << next.target_presentation_time.get()
                         << "  wakeup=" << next.wakeup_time.get();
  }

  // If there is no render waiting we should schedule a frame. Likewise, if the candidate precedes
  // the current wakeup (or an immediate non-barrier candidate preempts an overdue non-paced
  // barrier), reschedule so `next_target_presentation_time_` does not stay pointed at a later
  // VSync or stall behind a late hardware edge. If an armed non-paced barrier still wins but the
  // candidate needs an earlier deterministic wakeup, tighten `wakeup_time_` to preserve its
  // fallback render budget.
  const ScheduledFrameTimes current{
      .wakeup_time = wakeup_time_,
      .target_presentation_time = next_target_presentation_time_,
      .vsync_edge_barrier = pending_vsync_edge_barrier_,
  };
  const bool was_pending = frame_render_task_.is_pending();
  if (!was_pending || next.ShouldPreempt(current, now)) {
    frame_render_task_.Cancel();

    next_target_presentation_time_ = next.target_presentation_time;
    const bool tighten_non_paced_barrier = was_pending && next.vsync_edge_barrier.has_value() &&
                                           !next.vsync_edge_barrier->is_in_flight_paced;
    wakeup_time_ = tighten_non_paced_barrier ? std::min(next.wakeup_time, current.wakeup_time)
                                             : next.wakeup_time;
    pending_vsync_edge_barrier_ = next.vsync_edge_barrier;
    frame_render_task_.PostForTime(dispatcher_, wakeup_time_);
  } else if (pending_vsync_edge_barrier_.has_value() &&
             !pending_vsync_edge_barrier_->is_in_flight_paced && next.wakeup_time < wakeup_time_) {
    // `next.vsync_edge_barrier` may still be set here because `ComputeNextWakeup()` folds a
    // competing predicted session's earlier `wakeup_time` into the winning barrier candidate.
    frame_render_task_.Cancel();

    wakeup_time_ = next.wakeup_time;
    frame_render_task_.PostForTime(dispatcher_, wakeup_time_);
  }
}

WakeupCandidates DefaultFrameScheduler::CollectPendingWakeupCandidates() const {
  // ASAP and predicted sessions map `requested_presentation_time` to `(wakeup_time, target_time)`
  // via different rules: e.g., a predicted `Present(0)` sleeps until its predicted latch point,
  // whereas a future ASAP `Present(V5)` wakes after `V4`. Partitioning by scheduling mode lets
  // `FrameSchedulingPolicy::ComputeNextWakeup()` arbitrate between the earliest ready request of
  // each group.
  WakeupCandidates candidates;
  SessionId last_session = scheduling::kInvalidSessionId;
  for (const auto& [id_pair, request] : pending_present_requests_) {
    // `pending_present_requests_` is sorted by `(session_id, present_id)`, so the first entry seen
    // for each session is its next present in order. Skip sessions blocked on an in-flight
    // unsquashable present.
    if (id_pair.session_id != last_session &&
        !sessions_with_unsquashable_updates_pending_presentation_.contains(id_pair.session_id)) {
      last_session = id_pair.session_id;
      if (request.schedule_asap) {
        candidates.AddAsap(request.requested_presentation_time);
      } else {
        candidates.AddPredicted(request.requested_presentation_time);
      }
    }
  }
  return candidates;
}

void DefaultFrameScheduler::HandleNextFrameRequest() {
  const WakeupCandidates candidates = CollectPendingWakeupCandidates();
  if (!candidates.empty()) {
    RequestFrame(candidates);
  }
}

void DefaultFrameScheduler::ReschedulePendingWakeup() {
  WakeupCandidates candidates = CollectPendingWakeupCandidates();
  if (force_render_next_frame_) {
    // Re-arm a pending `ForceRenderFrame()` immediately because `OnFramePresented()` or
    // `SetVsyncTiming()` may have cancelled its wakeup with no pending session request.
    candidates.AddAsap(zx::time(0));
  } else if (deferred_render_.has_value()) {
    // Deferred renders (including empty ones under `render_continuously_` or
    // `force_render_next_frame_`) were already erased from `pending_present_requests_`, so
    // `CollectPendingWakeupCandidates()` cannot recover their scheduling mode or requested
    // presentation time. Preserve the minimum deferred ASAP timestamp so immediate ASAP requests
    // wake at `now` while future ASAP requests pace post-VSync instead of presenting early; keep
    // non-ASAP deferred frames paced via `FramePredictor` to avoid waking immediately after
    // presentation and contending with sysmem buffer teardown.
    if (deferred_render_->min_asap_requested_time.has_value()) {
      candidates.AddAsap(*deferred_render_->min_asap_requested_time);
    } else {
      candidates.AddPredicted(zx::time(0));
    }
  } else if (render_continuously_) {
    candidates.AddPredicted(zx::time(0));
  }
  if (!candidates.empty()) {
    RequestFrame(candidates);
  }
}

void DefaultFrameScheduler::MaybeRenderFrame(async_dispatcher_t*, async::TaskBase*, zx_status_t) {
  pending_vsync_edge_barrier_.reset();
  const uint64_t frame_number = frame_number_;

  {
    // Trace event to track the delta between the targeted `wakeup_time_` and the actual wakeup
    // time. It is used to detect delays (i.e. if this thread is blocked on the cpu). The intended
    // `wakeup_time_` is used to track the canonical "start" of this frame at various points during
    // the frame's execution.
    const zx::duration wakeup_delta = zx::time(async_now(dispatcher_)) - wakeup_time_;
    TRACE_COUNTER("gfx", "Wakeup Time Delta", /* counter_id */ 0, "delta", wakeup_delta.get());
  }

  const auto target_presentation_time = next_target_presentation_time_;
  TRACE_DURATION("gfx", "FrameScheduler::MaybeRenderFrame", "target_presentation_time",
                 target_presentation_time.get() / 1'000'000);

  // Logging the first few frames to find common startup bugs.
  if (frame_number < kNumDebugFrames) {
    FX_LOGS(DEBUG) << "FrameScheduler::MaybeRenderFrame() frame_number=" << frame_number
                   << "  target_presentation_time=" << target_presentation_time.get()
                   << "  wakeup_time=" << wakeup_time_.get();
  } else {
    FLATLAND_VERBOSE_LOG << "FrameScheduler::MaybeRenderFrame() frame_number=" << frame_number
                         << "  target_presentation_time=" << target_presentation_time.get()
                         << "  wakeup_time=" << wakeup_time_.get();
  }

  // Apply all updates
  const zx::time update_start_time = zx::time(async_now(dispatcher_));

  // The second value, `wakeup_time_`, here is important for ensuring our flows stay connected.
  // If you change it please ensure the "request_to_render" flow stays connected.
  const auto [needs_render, min_asap_requested_time] =
      ApplyUpdates(target_presentation_time, wakeup_time_, frame_number);

  if (needs_render) {
    last_successful_update_start_time_ = update_start_time;
  }

  // TODO(https://fxbug.dev/42098890) Revisit how we do this.
  const zx::time update_end_time = zx::time(async_now(dispatcher_));
  const zx::time render_start_time = update_end_time;
  scheduling_policy_->ReportUpdateDuration(zx::duration(update_end_time - update_start_time));

  if (!needs_render && !deferred_render_.has_value() && !render_continuously_ &&
      !force_render_next_frame_) {
    FLATLAND_VERBOSE_LOG << "FrameScheduler::MaybeRenderFrame() frame_number=" << frame_number
                         << "  target_presentation_time=" << target_presentation_time.get()
                         << "  skipping render because there is nothing to render.";

    ++wakeups_without_render_;

    TRACE_FLOW_END("gfx", "scenic_frame", frame_number);

    // Nothing to render. Continue with next request in the queue.
    HandleNextFrameRequest();
    return;
  }

  // TODO(https://fxbug.dev/42098738) Remove the presentation check, and pipeline frames within a
  // VSYNC interval.
  FX_DCHECK(last_presented_frame_number_ <= frame_number);

  // Only one frame is allowed "in flight" at any given time.
  // Don't start rendering another frame until the previous frame is on the display.
  if (last_presented_frame_number_ < (frame_number - 1)) {
    TRACE_INSTANT("gfx", "scenic_frame_dropped: too many frames in flight", TRACE_SCOPE_THREAD,
                  "frame_number", frame_number);

    FLATLAND_VERBOSE_LOG << "FrameScheduler::MaybeRenderFrame() frame_number=" << frame_number
                         << "  target_presentation_time=" << target_presentation_time.get()
                         << "  skipping render because frame_number="
                         << (last_presented_frame_number_ + 1) << "  is still in flight";

    TRACE_FLOW_END("gfx", "scenic_frame", frame_number);

    if (!deferred_render_.has_value()) {
      deferred_render_.emplace();
    }
    if (min_asap_requested_time.has_value()) {
      deferred_render_->AddAsap(*min_asap_requested_time);
    }
    return;
  }

  deferred_render_.reset();

  // Logging the first few frames to find common startup bugs.
  if (frame_number < kNumDebugFrames) {
    FX_LOGS(INFO) << "FrameScheduler::MaybeRenderFrame() frame_number=" << frame_number
                  << "  target_presentation_time=" << target_presentation_time.get()
                  << "  ... calling RenderFrame";
  } else {
    FLATLAND_VERBOSE_LOG << "FrameScheduler::MaybeRenderFrame() frame_number=" << frame_number
                         << "  target_presentation_time=" << target_presentation_time.get()
                         << "  ... calling RenderFrame";
  }

  TRACE_INSTANT("gfx", "Render start", TRACE_SCOPE_PROCESS, "Expected presentation time",
                target_presentation_time.get(), "frame_number", frame_number);

  const trace_flow_id_t frame_render_trace_id = TRACE_CATEGORY_ENABLED("gfx") ? TRACE_NONCE() : 0;
  if (frame_render_trace_id) {
    TRACE_FLOW_BEGIN("gfx", "render_to_presented", frame_render_trace_id);
  }
  auto on_presented_callback = [=,
                                weak = weak_factory_.GetWeakPtr()](const Timestamps& timestamps) {
    if (frame_render_trace_id) {
      TRACE_FLOW_END("gfx", "render_to_presented", frame_render_trace_id);
    }
    if (weak) {
      weak->HandleFramePresented(frame_number, render_start_time, target_presentation_time,
                                 timestamps);
    } else {
      FX_LOGS(ERROR) << "Error, cannot record presentation time: FrameScheduler does not exist";
    }
  };
  outstanding_latch_points_.push_back(update_end_time);

  inspect_frame_number_.Set(frame_number);

  force_render_next_frame_ = false;
  in_flight_target_presentation_time_ = target_presentation_time;
  scheduling_policy_->OnFrameRenderStarted(target_presentation_time);

  // Render the frame.
  render_scheduled_frame_(frame_number, target_presentation_time, std::move(on_presented_callback));

  // Let all Session Updaters know of the timing of the end of `RenderFrame()`.
  on_cpu_work_done_();

  // Schedule next frame if any unhandled presents are left.
  ++frame_number_;
  HandleNextFrameRequest();
}

void DefaultFrameScheduler::ScheduleUpdateForSession(zx::time requested_presentation_time,
                                                     SchedulingIdPair id_pair, bool squashable,
                                                     bool schedule_asap) {
  FX_DCHECK(id_pair.present_id != kInvalidPresentId);
  FX_DCHECK(id_pair.session_id != scheduling::kInvalidSessionId);
  if (!SkipsOnFramePresented(id_pair.session_id)) {
    FX_DCHECK((presents_.lower_bound(id_pair) == presents_.end()) ||
              (presents_.lower_bound(id_pair)->first.session_id != id_pair.session_id))
        << "PresentIds for a Session must be submitted in order";

    // Reserve a slot so we can track and report the time that this present was latched, even if it
    // is squashed with later ones.
    presents_[id_pair] = std::nullopt;
  }

  TRACE_DURATION("gfx", "DefaultFrameScheduler::ScheduleUpdateForSession",
                 "requested_presentation_time", requested_presentation_time.get() / 1'000'000);

  // Utilized in low-hanging optimizations below.  If desired, we could also optimize
  // `TRACE_DURATION` calls, although (because we could no longer rely on a RAII scope for duration)
  // we would need to split each into a `TRACE_DURATION_BEGIN`/`TRACE_DURATION_END` pair.
  const bool trace_enabled = TRACE_CATEGORY_ENABLED("gfx");

  // Micro-optimize tracing.
  if (trace_enabled) {
    // TODO(https://fxbug.dev/414450649): remove this, since it is a subset of the
    // `scenic_session_present` flow.  This will require updating trace-processing scripts.
    TRACE_FLOW_END("gfx", "ScheduleUpdate", id_pair.present_id);

    TRACE_INSTAFLOW_STEP("gfx", "scenic_session_present", "request_frame",
                         SESSION_TRACE_ID(id_pair.session_id, id_pair.present_id), "session_id",
                         TA_UINT64(id_pair.session_id), "present_id",
                         TA_UINT64(id_pair.present_id));
  }

  // Logging the first few frames to find common startup bugs.
  if (frame_number_ < kNumDebugFrames) {
    FX_LOGS(DEBUG) << "FrameScheduler::ScheduleUpdateForSession() session_id=" << id_pair.session_id
                   << "  present_id=" << id_pair.present_id
                   << "  requested_presentation_time=" << requested_presentation_time.get();
  } else {
    FLATLAND_VERBOSE_LOG << "FrameScheduler::ScheduleUpdateForSession() session_id="
                         << id_pair.session_id << "  present_id=" << id_pair.present_id
                         << "  requested_presentation_time=" << requested_presentation_time.get();
  }

  const trace_flow_id_t flow_id = trace_enabled ? TRACE_NONCE() : 0;
  if (trace_enabled) {
    TRACE_FLOW_BEGIN("gfx", "request_to_render", flow_id);
  }
  pending_present_requests_.emplace(std::make_pair(
      id_pair, PresentRequest{.requested_presentation_time = requested_presentation_time,
                              .flow_id = flow_id,
                              .squashable = squashable,
                              .schedule_asap = schedule_asap}));

  HandleNextFrameRequest();
}

std::vector<FuturePresentationInfo> DefaultFrameScheduler::GetFuturePresentationInfos(
    zx::duration requested_prediction_span) {
  FX_DCHECK(scheduling_policy_);
  return scheduling_policy_->GetFuturePresentationInfos(zx::time(async_now(dispatcher_)),
                                                        requested_prediction_span);
}

void DefaultFrameScheduler::HandleFramePresented(uint64_t frame_number, zx::time render_start_time,
                                                 zx::time target_presentation_time,
                                                 const Timestamps& timestamps) {
  FX_DCHECK(frame_number == last_presented_frame_number_ + 1);
  FX_DCHECK(vsync_timing_->vsync_interval().get() >= 0);

  if (frame_number < kNumDebugFrames) {
    FX_LOGS(INFO) << "DefaultFrameScheduler::HandleFramePresented() frame_number=" << frame_number;
  } else {
    FLATLAND_VERBOSE_LOG << "FrameScheduler::HandleFramePresented() frame_number=" << frame_number;
  }

  last_presented_frame_number_ = frame_number;

  FrameStats::Timestamps frame_stats = {
      .latch_point_time = outstanding_latch_points_.front(),
      .render_start_time = render_start_time,
      .render_done_time = timestamps.render_done_time,
      .target_presentation_time = target_presentation_time,
      .actual_presentation_time = timestamps.actual_presentation_time,
  };

  stats_.RecordFrame(frame_stats, vsync_timing_->vsync_interval());

  if (timestamps.render_done_time != kTimeDropped) {
    zx::duration duration =
        std::max(timestamps.render_done_time - render_start_time, zx::duration(0));
    scheduling_policy_->ReportRenderDuration(zx::duration(duration));
    last_successful_target_presentation_time_ = target_presentation_time;
  }

  const bool frame_dropped = timestamps.actual_presentation_time == kTimeDropped;
  in_flight_target_presentation_time_.reset();
  const std::optional<ScheduledFrameTimes> pending_wakeup =
      frame_render_task_.is_pending()
          ? std::optional<ScheduledFrameTimes>({
                .wakeup_time = wakeup_time_,
                .target_presentation_time = next_target_presentation_time_,
                .vsync_edge_barrier = pending_vsync_edge_barrier_,
            })
          : std::nullopt;
  const bool cancel_pending_wakeup = scheduling_policy_->OnFramePresented({
      .actual_presentation_time =
          frame_dropped ? std::nullopt
                        : std::optional<zx::time>(timestamps.actual_presentation_time),
      .pending_wakeup = pending_wakeup,
  });
  if (cancel_pending_wakeup) {
    // Cancel explicitly instead of relying on `RequestFrame()`, which only replaces a pending
    // wakeup with an earlier `(effective_wakeup_time, target_presentation_time)`.
    frame_render_task_.Cancel();
    pending_vsync_edge_barrier_.reset();
  }

  if (frame_dropped) {
    TRACE_INSTANT("gfx", "FrameDropped", TRACE_SCOPE_PROCESS, "frame_number", frame_number);
  } else {
    if (TRACE_CATEGORY_ENABLED("gfx")) {
      // Log trace data..
      zx::duration target_vs_actual =
          timestamps.actual_presentation_time - target_presentation_time;

      zx::time now = zx::time(async_now(dispatcher_));
      zx::duration elapsed_since_presentation = now - timestamps.actual_presentation_time;
      FX_DCHECK(elapsed_since_presentation.get() >= 0);

      TRACE_INSTANT("gfx", "FramePresented", TRACE_SCOPE_PROCESS, "frame_number", frame_number,
                    "presentation time", timestamps.actual_presentation_time.get(),
                    "target time missed by", target_vs_actual.get(),
                    "elapsed time since presentation", elapsed_since_presentation.get());
    }

    SignalPresentedUpTo(frame_number,
                        /*actual_presentation_time*/ timestamps.actual_presentation_time,
                        /*presentation_interval*/ vsync_timing_->vsync_interval());
  }
  outstanding_latch_points_.pop_front();

  sessions_with_unsquashable_updates_pending_presentation_.clear();

  ReschedulePendingWakeup();
}

void DefaultFrameScheduler::RemoveSession(SessionId session_id) {
  RemoveSessionIdFromMap(session_id, &pending_present_requests_);
  const auto begin_it = presents_.lower_bound({session_id, 0});
  const auto end_it = presents_.upper_bound({session_id, std::numeric_limits<PresentId>::max()});
  presents_.erase(begin_it, end_it);
  std::erase(sessions_skipping_on_frame_presented_, session_id);
}

DefaultFrameScheduler::CollectedUpdates DefaultFrameScheduler::CollectUpdatesForThisFrame(
    zx::time target_presentation_time) {
  CollectedUpdates result;
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();

  SessionId current_session = scheduling::kInvalidSessionId;
  bool hit_limit = false;
  bool preceding_update_is_squashable = true;
  auto it = pending_present_requests_.begin();
  while (it != pending_present_requests_.end()) {
    auto& [id_pair, present_request] = *it;

    if (current_session != id_pair.session_id) {
      current_session = id_pair.session_id;
      hit_limit = false;
      preceding_update_is_squashable = true;
    }

    // Snap against `target_presentation_time` rather than `last_vsync_time` so any request within
    // the snap threshold past `target_presentation_time` is still collected even if a later VSync
    // arrived with positive jitter before wakeup.
    const zx::time snapped_requested_presentation_time =
        FramePredictor::SnapRequestedPresentationTime(present_request.requested_presentation_time,
                                                      target_presentation_time, vsync_interval);
    if (!hit_limit && snapped_requested_presentation_time <= target_presentation_time &&
        preceding_update_is_squashable &&
        !sessions_with_unsquashable_updates_pending_presentation_.contains(id_pair.session_id)) {
      if (present_request.flow_id) {
        TRACE_FLOW_END("gfx", "request_to_render", present_request.flow_id);
      }
      // Return only the last relevant present id for each session.
      result.updates[current_session] = id_pair.present_id;
      if (present_request.schedule_asap) {
        result.min_asap_requested_time = result.min_asap_requested_time.has_value()
                                             ? std::min(*result.min_asap_requested_time,
                                                        present_request.requested_presentation_time)
                                             : present_request.requested_presentation_time;
      }
      if (!present_request.squashable) {
        sessions_with_unsquashable_updates_pending_presentation_.emplace(id_pair.session_id);
      }

      preceding_update_is_squashable = present_request.squashable;
      it = pending_present_requests_.erase(it);
    } else {
      hit_limit = true;
      ++it;
    }
  }

  if (utils::IsFlatlandVerboseLoggingEnabled()) {
    if (result.updates.empty()) {
      FLATLAND_VERBOSE_LOG << "FrameScheduler::CollectUpdatesForThisFrame() frame_number="
                           << frame_number_ << "  no updates for target_presentation_time="
                           << target_presentation_time.get();
    } else {
      std::ostringstream oss;
      for (const auto& [session_id, present_id] : result.updates) {
        oss << "\n                    session_id=" << session_id << " present_id=" << present_id;
      }
      FLATLAND_VERBOSE_LOG << "FrameScheduler::CollectUpdatesForThisFrame() frame_number="
                           << frame_number_ << "  updates for target_presentation_time="
                           << target_presentation_time.get() << oss.str();
    }
  }

  return result;
}

void DefaultFrameScheduler::PrepareUpdates(const std::unordered_map<SessionId, PresentId>& updates,
                                           zx::time latched_time, uint64_t frame_number) {
  TRACE_DURATION("gfx", "FrameScheduler::PrepareUpdates");

  FrameUpdate frame_update{.frame_number = frame_number, .latched_time = latched_time};
  const bool trace_enabled = TRACE_CATEGORY_ENABLED("gfx");
  for (const auto& [session_id, present_id] : updates) {
    const bool skips = SkipsOnFramePresented(session_id);
    if (!skips) {
      SetLatchedTimeForPresentsUpTo({.session_id = session_id, .present_id = present_id},
                                    latched_time);
    }
    // See `latched_updates_` for the inclusion rule for opted-out sessions.
    if (!skips || trace_enabled) {
      frame_update.AddSession({.session_id = session_id, .present_id = present_id});
    }
  }
  if (!frame_update.empty()) {
    latched_updates_.push(std::move(frame_update));
  }
}

void DefaultFrameScheduler::SetLatchedTimeForPresentsUpTo(SchedulingIdPair id_pair,
                                                          zx::time latched_time) {
  const auto begin_it = presents_.lower_bound({id_pair.session_id, 0});
  const auto end_it = presents_.upper_bound(id_pair);
  std::for_each(begin_it, end_it,
                [latched_time](std::pair<const SchedulingIdPair, std::optional<zx::time>>& pair) {
                  // Update latched time for `Present2Infos` that haven't already been latched on
                  // previous frames.
                  if (pair.second == std::nullopt)
                    pair.second = latched_time;
                });
}

DefaultFrameScheduler::ApplyUpdatesResult DefaultFrameScheduler::ApplyUpdates(
    zx::time target_presentation_time, zx::time latched_time, uint64_t frame_number) {
  FX_DCHECK(latched_time <= target_presentation_time)
      << "latched_time=" << latched_time.get()
      << " target_presentation_time=" << target_presentation_time.get()
      << " frame number=" << frame_number;

  // Logging the first few frames to find common startup bugs.
  if (frame_number < kNumDebugFrames) {
    FX_LOGS(DEBUG) << "FrameScheduler::ApplyScheduledSessionUpdates() frame_number=" << frame_number
                   << "  target_presentation_time=" << target_presentation_time.get();
  } else {
    FLATLAND_VERBOSE_LOG << "FrameScheduler::ApplyScheduledSessionUpdates() frame_number="
                         << frame_number
                         << "  target_presentation_time=" << target_presentation_time.get();
  }

  // NOTE: this name is used by `scenic_frame_stats.dart`
  TRACE_DURATION("gfx", "ApplyScheduledSessionUpdates", "target_presentation_time",
                 target_presentation_time.get() / 1'000'000, "frame_number", frame_number);

  TRACE_FLOW_BEGIN("gfx", "scenic_frame", frame_number);

  // TODO(https://fxbug.dev/460278647): together these take significant time.  There are several
  // possibilities for optimization:
  //   - return vector instead of `unordered_map`
  //   - reuse memory instead of allocating extra frame (more effective with vectors than maps)
  const CollectedUpdates collected = CollectUpdatesForThisFrame(target_presentation_time);
  PrepareUpdates(collected.updates, latched_time, frame_number);

  // Micro-optimize tracing.
  if (TRACE_CATEGORY_ENABLED("gfx")) {
    // The straightforward approach would be to use `TRACE_INSTAFLOW_STEP` for each session-present,
    // but there is a non-negligible cost if there are multiple presents.
    TRACE_DURATION("gfx", "scenic_session_present/prepare_to_render", "frame_number",
                   TA_UINT64(frame_number), "latched_time", TA_INT64(latched_time.get()));
    for (auto [session_id, present_id] : collected.updates) {
      TRACE_FLOW_STEP("gfx", "scenic_session_present/prepare_to_render",
                      SESSION_TRACE_ID(session_id, present_id));
    }
  }

  update_sessions_(collected.updates, frame_number);

  // If anything was updated, we need to render.
  return {.needs_render = !collected.updates.empty(),
          .min_asap_requested_time = collected.min_asap_requested_time};
}

void DefaultFrameScheduler::SignalPresentedUpTo(uint64_t frame_number,
                                                zx::time actual_presentation_time,
                                                zx::duration presentation_interval) {
  // Get last `present_id` up to `frame_number` for each session that receives `OnFramePresented`.
  std::optional<SchedulingIdPair> first_update;
  reusable_last_updates_.clear();
  auto record_last_update = [&](SessionId session_id, PresentId present_id) {
    // Opted-out sessions may be present in `latched_updates_` when "gfx" tracing was enabled at
    // latch time; drop them before building `latched_times` (see `latched_updates_`).
    if (SkipsOnFramePresented(session_id)) {
      return;
    }
    if (!first_update.has_value()) {
      first_update = SchedulingIdPair{.session_id = session_id, .present_id = present_id};
      return;
    }
    if (first_update->session_id == session_id) {
      first_update->present_id = present_id;
      return;
    }
    for (SchedulingIdPair& entry : reusable_last_updates_) {
      if (entry.session_id == session_id) {
        entry.present_id = present_id;
        return;
      }
    }
    reusable_last_updates_.push_back(
        SchedulingIdPair{.session_id = session_id, .present_id = present_id});
  };

  const bool trace_enabled = TRACE_CATEGORY_ENABLED("gfx");
  while (!latched_updates_.empty() && latched_updates_.front().frame_number <= frame_number) {
    const FrameUpdate& latched_update = latched_updates_.front();

    // Micro-optimize tracing.
    if (trace_enabled) {
      // The straightforward approach would be to use `TRACE_INSTAFLOW_STEP` for each
      // session-present, but there is a non-negligible cost if there are multiple presents.
      TRACE_DURATION("gfx", "scenic_session_present/frame_presented", "frame_number",
                     TA_UINT64(frame_number), "latched_time",
                     TA_INT64(latched_update.latched_time.get()), "presentation_time",
                     TA_INT64(actual_presentation_time.get()));
      latched_update.ForEachSession([&](SessionId session_id, PresentId present_id) {
        TRACE_FLOW_STEP("gfx", "scenic_session_present/frame_presented",
                        SESSION_TRACE_ID(session_id, present_id));
        record_last_update(session_id, present_id);
      });
    } else {
      latched_update.ForEachSession(record_last_update);
    }

    latched_updates_.pop();
  }

  if (!first_update.has_value()) {
    if (render_continuously_) {
      const std::unordered_map<SessionId, std::map<PresentId, zx::time>> empty_latched_times;
      on_frame_presented_(empty_latched_times,
                          PresentTimestamps{
                              .presented_time = zx::time(actual_presentation_time),
                              .vsync_interval = zx::duration(presentation_interval),
                          });
    }
    return;
  }

  std::unordered_map<SessionId, std::map<PresentId, zx::time>> latched_times;
  latched_times[first_update->session_id] = ExtractLatchTimestampsUpTo(*first_update);
  for (const SchedulingIdPair& entry : reusable_last_updates_) {
    latched_times[entry.session_id] = ExtractLatchTimestampsUpTo(entry);
  }

  on_frame_presented_(latched_times, PresentTimestamps{
                                         .presented_time = zx::time(actual_presentation_time),
                                         .vsync_interval = zx::duration(presentation_interval),
                                     });
}

std::map<PresentId, zx::time> DefaultFrameScheduler::ExtractLatchTimestampsUpTo(
    SchedulingIdPair id_pair) {
  std::map<PresentId, zx::time> timestamps;

  auto begin_it = presents_.lower_bound({id_pair.session_id, 0});
  auto end_it = presents_.upper_bound(id_pair);
  FX_DCHECK(std::distance(begin_it, end_it) >= 0);
  std::for_each(begin_it, end_it,
                [&timestamps](std::pair<const SchedulingIdPair, std::optional<zx::time>>& pair) {
                  FX_DCHECK(pair.second.has_value());
                  timestamps[pair.first.present_id] = pair.second.value();
                });
  presents_.erase(begin_it, end_it);

  return timestamps;
}

void DefaultFrameScheduler::LogPeriodicDebugInfo() {
  FX_LOGS(INFO) << "DefaultFrameScheduler::LogPeriodicDebugInfo()"
                << "\n\t frame number: " << frame_number_
                << "\n\t current time: " << async_now(dispatcher_)
                << "\n\t last successful update start time: "
                << last_successful_update_start_time_.get()
                << "\n\t last successful target presentation time: "
                << last_successful_target_presentation_time_.get();
}

}  // namespace scheduling
