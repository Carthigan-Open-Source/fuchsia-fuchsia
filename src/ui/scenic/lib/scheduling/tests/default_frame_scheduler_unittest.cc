// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/default_frame_scheduler.h"

#include <lib/async/cpp/time.h>
#include <lib/async/default.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/syslog/cpp/log_level.h>
#include <lib/syslog/cpp/log_settings.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/trace/event.h>

#include <algorithm>
#include <initializer_list>
#include <map>
#include <optional>
#include <string>
#include <unordered_map>
#include <vector>

#include <gmock/gmock.h>
#include <trace-test-utils/fixture.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/scenic/lib/scheduling/constant_frame_predictor.h"
#include "src/ui/scenic/lib/scheduling/windowed_frame_predictor.h"
#include "src/ui/scenic/lib/utils/logging.h"

namespace scheduling::test {
namespace {

class FrameSchedulerTest : public ::gtest::TestLoopFixture {
 protected:
  FrameSchedulerTest()
      : scheduler_(std::make_unique<WindowedFramePredictor>(
            DefaultFrameScheduler::kMinPredictedFrameDuration,
            DefaultFrameScheduler::kInitialRenderDuration,
            DefaultFrameScheduler::kInitialUpdateDuration)) {
    vsync_timing_ = std::make_shared<VsyncTiming>();

    // Set up default vsync values.
    // Needs to be big enough so that `FrameScheduler` can always fit a latch point
    // in the frame.
    const auto vsync_interval = zx::msec(100);
    vsync_timing_->set_vsync_interval(vsync_interval);
    vsync_timing_->set_last_vsync_time(zx::time(0));

    scheduler_.Initialize(
        vsync_timing_,
        /*update_sessions*/
        [this](auto& sessions_to_update, auto trace_id) {
          ++update_sessions_call_count_;
          last_sessions_to_update_ = sessions_to_update;
        },
        /*on_cpu_work_done*/
        [this]() { cpu_work_done_count_++; },
        /*on_frame_presented*/
        [this](std::unordered_map<SessionId, std::map<PresentId, zx::time>> latched_times,
               auto present_times) {
          last_latched_times_ = std::move(latched_times);
          last_presented_time_ = present_times.presented_time;
          on_frame_presented_call_count_++;
        },
        /*render_scheduled_frame*/
        [this](auto frame_number, auto presentation_time, auto callback) {
          FX_CHECK(!frame_presented_callback_.has_value())
              << "Currently only support a single frame in flight.";
          frame_presented_callback_ = std::move(callback);
        },
        SchedulingMode::kFixedRate);
  }

  Timestamps CreateTimestamps() {
    return Timestamps{
        .render_done_time = Now(),
        .actual_presentation_time = Now(),
    };
  }

  void ScheduleUpdate(SessionId session_id, zx::time presentation_time, bool squashable = true,
                      bool schedule_asap = false) {
    scheduler_.ScheduleUpdateForSession(
        presentation_time, {session_id, scheduling::GetNextPresentId()}, squashable, schedule_asap);
  }

  void FireFramePresentedCallback(std::optional<Timestamps> timestamps = std::nullopt) {
    frame_presented_callback_.value()(timestamps.value_or(CreateTimestamps()));
    frame_presented_callback_.reset();
  }

  void ScheduleRenderAndPresent(std::initializer_list<SessionId> sessions,
                                std::optional<Timestamps> timestamps = std::nullopt) {
    for (SessionId session_id : sessions) {
      ScheduleUpdate(session_id, zx::time(0));
    }
    RunLoopFor(vsync_timing_->vsync_interval());
    ASSERT_TRUE(frame_presented_callback_.has_value());
    FireFramePresentedCallback(timestamps);
    RunLoopUntilIdle();
  }

  // This function runs a single frame through the `scheduler_`, updater, and renderer. It performs
  // a positive test for timing behavior, confirming that the requested update (triggered at
  // `presentation_time`) is not triggered before `early_time`, but has been triggered after
  // `update_time`.
  void SingleRenderTest(zx::time presentation_time, zx::time early_time, zx::time update_time) {
    constexpr SessionId kSessionId = 1;

    EXPECT_EQ(update_sessions_call_count_, 0u);
    EXPECT_FALSE(frame_presented_callback_.has_value());
    EXPECT_EQ(cpu_work_done_count_, 0u);

    ScheduleUpdate(kSessionId, presentation_time);

    EXPECT_GE(early_time, Now());
    test_loop().RunUntil(early_time);

    EXPECT_EQ(update_sessions_call_count_, 0u);
    EXPECT_FALSE(frame_presented_callback_.has_value());
    EXPECT_EQ(cpu_work_done_count_, 0u);

    EXPECT_GE(update_time, Now());
    test_loop().RunUntil(update_time);

    // Present should have been scheduled and handled.
    EXPECT_EQ(update_sessions_call_count_, 1u);
    EXPECT_TRUE(frame_presented_callback_.has_value());
    EXPECT_EQ(cpu_work_done_count_, 1u);

    // Wait for a very long time.
    test_loop().RunFor(zx::sec(10));

    // No further render calls should have been made.
    EXPECT_EQ(update_sessions_call_count_, 1u);
    EXPECT_TRUE(frame_presented_callback_.has_value());
    EXPECT_EQ(cpu_work_done_count_, 1u);

    // End the pending frame.
    EXPECT_EQ(on_frame_presented_call_count_, 0u);
    FireFramePresentedCallback();
    EXPECT_FALSE(frame_presented_callback_.has_value());
    EXPECT_EQ(on_frame_presented_call_count_, 1u);
    ASSERT_EQ(last_latched_times_.count(kSessionId), 1u);
    EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 1u);
    EXPECT_EQ(cpu_work_done_count_, 1u);

    // Wait for a very long time.
    test_loop().RunFor(zx::sec(10));

    // No further render calls should have been made.
    EXPECT_EQ(update_sessions_call_count_, 1u);
    EXPECT_FALSE(frame_presented_callback_.has_value());
    EXPECT_EQ(cpu_work_done_count_, 1u);
    EXPECT_EQ(on_frame_presented_call_count_, 1u);
  }

  DefaultFrameScheduler scheduler_;

  uint64_t update_sessions_call_count_ = 0;
  uint64_t on_frame_presented_call_count_ = 0;
  uint64_t cpu_work_done_count_ = 0;
  std::unordered_map<scheduling::SessionId, scheduling::PresentId> last_sessions_to_update_;
  std::unordered_map<scheduling::SessionId,
                     std::map<scheduling::PresentId, /*latched_time*/ zx::time>>
      last_latched_times_;
  zx::time last_presented_time_;

  std::optional<FramePresentedCallback> frame_presented_callback_;

  std::shared_ptr<VsyncTiming> vsync_timing_;
  PresentId next_present_id_ = 1;
};

namespace {
class StaticFramePredictor : public FramePredictor {
 public:
  explicit StaticFramePredictor(PredictedTimes times) : times_(times) {}
  PredictedTimes GetPrediction(PredictionRequest request) const override { return times_; }
  void ReportRenderDuration(zx::duration time_to_render) override {}
  void ReportUpdateDuration(zx::duration time_to_update) override {}

 private:
  PredictedTimes times_;
};
}  // namespace

TEST_F(FrameSchedulerTest, PresentTimeZero_ShouldBeScheduledBeforeNextVsync) {
  SingleRenderTest(zx::time(0), zx::time(0), zx::time(0) + vsync_timing_->vsync_interval());
}

TEST_F(FrameSchedulerTest, PresentBiggerThanNextVsync_ShouldBeScheduledAfterNextVsync) {
  // Schedule an update for in between the next two vsyncs.
  const auto vsync_interval = vsync_timing_->vsync_interval();
  const zx::time early_time = vsync_timing_->last_vsync_time() + vsync_interval;
  const zx::time update_time = vsync_timing_->last_vsync_time() + vsync_interval * 2;
  const zx::time presentation_time = early_time + (update_time - early_time) / 2;

  SingleRenderTest(presentation_time, early_time, update_time);
}

TEST_F(FrameSchedulerTest, SinglePresent_ShouldGetSingleRenderCallExactlyOnTime) {
  // Set the `LastVsyncTime` arbitrarily in the future.
  //
  // We want to test our ability to schedule a frame "next time" given an arbitrary start,
  // vs in a certain duration from `Now()` = 0, so this makes that distinction clear.
  const auto vsync_interval = vsync_timing_->vsync_interval();
  const zx::time early_time = vsync_timing_->last_vsync_time() + vsync_interval * 6;
  const zx::time update_time = vsync_timing_->last_vsync_time() + vsync_interval * 7;
  const zx::time presentation_time = update_time;
  vsync_timing_->set_last_vsync_time(early_time);

  SingleRenderTest(presentation_time, early_time, update_time);
}

TEST_F(FrameSchedulerTest, PresentsForTheSameFrame_ShouldGetSquashedAndSingleRenderCall) {
  // Schedule an extra update for now.
  constexpr SessionId kSessionId = 2;
  const zx::time now = Now();
  ScheduleUpdate(kSessionId, now);
  ScheduleUpdate(kSessionId, now);

  test_loop().RunUntil(now + vsync_timing_->vsync_interval());

  // Present should have been scheduled and applied.
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_EQ(on_frame_presented_call_count_, 0u);

  // Present the frame.
  FireFramePresentedCallback();

  // The two updates should be squashed and presented together.
  EXPECT_EQ(on_frame_presented_call_count_, 1u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  ASSERT_EQ(last_latched_times_.count(kSessionId), 1u);
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 2u);
}

TEST_F(FrameSchedulerTest, SquashedPresents_ShouldScheduleForInitialPresent) {
  // Schedule two updates. The first with a later `requested_presentation_time` than the second.
  // They should be squashed.
  constexpr SessionId kSessionId = 1;
  ScheduleUpdate(kSessionId,
                 zx::time(static_cast<zx_time_t>(
                     1.5 * static_cast<double>(vsync_timing_->vsync_interval().get()))));
  ScheduleUpdate(kSessionId, zx::time(0));

  // Run loop past when a frame would have been scheduled in case update #2 was used.
  // Observe no attempt to apply changes.
  const zx::time now = Now();
  test_loop().RunUntil(now + vsync_timing_->vsync_interval());
  EXPECT_EQ(update_sessions_call_count_, 0u);

  // Wait for the requested time for update 1 to pass. Should now see an attempted update.
  test_loop().RunUntil(now + zx::duration(2 * vsync_timing_->vsync_interval().get()));
  EXPECT_EQ(update_sessions_call_count_, 1u);

  // Both updates should have been applied.
  FireFramePresentedCallback();
  EXPECT_EQ(last_latched_times_.size(), 1u);
  ASSERT_EQ(last_latched_times_.count(kSessionId), 1u);
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 2u);
}

TEST_F(FrameSchedulerTest, UnsquashablePresents_ShouldNeverBeSquashed) {
  EXPECT_EQ(update_sessions_call_count_, 0u);

  // Schedule four updates with the same presentation time, but different squashability.
  constexpr SessionId kSessionId = 1;
  ScheduleUpdate(kSessionId, zx::time(0), /*squashable=*/false);
  ScheduleUpdate(kSessionId, zx::time(0), /*squashable=*/false);
  ScheduleUpdate(kSessionId, zx::time(0), /*squashable=*/true);
  ScheduleUpdate(kSessionId, zx::time(0), /*squashable=*/false);

  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));

  // Present should have been scheduled and applied.
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_EQ(on_frame_presented_call_count_, 0u);

  // Present the frame.
  FireFramePresentedCallback();

  // Only one update should have been applied.
  EXPECT_EQ(on_frame_presented_call_count_, 1u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  ASSERT_EQ(last_latched_times_.count(kSessionId), 1u);
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 1u);

  // Next frame should also apply a single one.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_EQ(update_sessions_call_count_, 2u);
  FireFramePresentedCallback();
  EXPECT_EQ(on_frame_presented_call_count_, 2u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  ASSERT_EQ(last_latched_times_.count(kSessionId), 1u);
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 1u);

  // Third update is squashable, so next frame should contain update 3+4.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_EQ(update_sessions_call_count_, 3u);
  FireFramePresentedCallback();
  EXPECT_EQ(on_frame_presented_call_count_, 3u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  ASSERT_EQ(last_latched_times_.count(kSessionId), 1u);
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 2u);

  // All updates should have been completed.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_EQ(update_sessions_call_count_, 3u);
}

TEST_F(FrameSchedulerTest, PresentsForDifferentFrames_ShouldGetSeparateRenderCalls) {
  constexpr SessionId kSessionId = 1;

  const zx::time now = Now();
  EXPECT_EQ(now, vsync_timing_->last_vsync_time());

  EXPECT_EQ(update_sessions_call_count_, 0u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  // Schedule an update for now.
  ScheduleUpdate(kSessionId, now);

  // Schedule an update for in between the next two vsyncs.
  const auto vsync_interval = vsync_timing_->vsync_interval();
  const zx::time early_time = vsync_timing_->last_vsync_time() + vsync_interval;
  const zx::time update_time = vsync_timing_->last_vsync_time() + vsync_interval * 2;
  const zx::time presentation_time = early_time + (update_time - early_time) / 2;

  ScheduleUpdate(kSessionId, presentation_time);

  EXPECT_EQ(update_sessions_call_count_, 0u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  // Wait for one vsync period.
  RunLoopUntil(early_time);

  // First Present should have been scheduled and applied.
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
  EXPECT_EQ(on_frame_presented_call_count_, 0u);

  FireFramePresentedCallback();
  // First Present should have been completed.
  EXPECT_FALSE(frame_presented_callback_.has_value());
  EXPECT_EQ(on_frame_presented_call_count_, 1u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  ASSERT_EQ(last_latched_times_.count(kSessionId), 1u);
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 1u);

  // Wait for one more vsync period.
  RunLoopUntil(update_time);

  // Second Present should have been scheduled and applied.
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
  EXPECT_EQ(on_frame_presented_call_count_, 1u);

  FireFramePresentedCallback();
  // Second Present should have been completed.
  EXPECT_FALSE(frame_presented_callback_.has_value());
  EXPECT_EQ(on_frame_presented_call_count_, 2u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  ASSERT_EQ(last_latched_times_.count(kSessionId), 1u);
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 1u);
}

TEST_F(FrameSchedulerTest, SecondPresentDuringRender_ShouldApplyUpdatesAndReschedule) {
  constexpr SessionId kSessionId = 1;

  EXPECT_EQ(update_sessions_call_count_, 0u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  // Schedule an update for now.
  zx::time now = Now();
  ScheduleUpdate(kSessionId, now);

  // Wait for one vsync period.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));

  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // Schedule another update for now.
  ScheduleUpdate(kSessionId, now);
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));

  // Updates should be applied, but not rendered.
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // End previous frame.
  FireFramePresentedCallback();
  EXPECT_FALSE(frame_presented_callback_.has_value());

  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));

  // Second render should have occurred.
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest, SignalSuccessfulPresentCallbackOnlyWhenFramePresented) {
  constexpr SessionId kSessionId = 1;

  EXPECT_EQ(update_sessions_call_count_, 0u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  // Schedule an update for now.
  zx::time now = Now();
  ScheduleUpdate(kSessionId, now);

  // Wait for one vsync period.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // Schedule another update.
  ScheduleUpdate(kSessionId, now);
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  // Next render doesn't trigger until the previous render is finished.
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // Drop frame #0. This should not trigger a frame presented signal.
  FireFramePresentedCallback(
      Timestamps{.render_done_time = kTimeDropped, .actual_presentation_time = kTimeDropped});
  EXPECT_FALSE(frame_presented_callback_.has_value());
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_TRUE(frame_presented_callback_.has_value());
  EXPECT_EQ(on_frame_presented_call_count_, 0u);

  // Presenting frame #1 should trigger frame presented signal for both updates.
  FireFramePresentedCallback();
  EXPECT_EQ(on_frame_presented_call_count_, 1u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  ASSERT_EQ(last_latched_times_.count(kSessionId), 1u);
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 2u);
}

TEST_F(FrameSchedulerTest, FailedUpdateWithRender_ShouldNotCrash) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  uint64_t present_counts[2] = {0, 0};
  ScheduleUpdate(kSessionId1, Now());
  ScheduleUpdate(kSessionId2, Now());

  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
  EXPECT_EQ(on_frame_presented_call_count_, 0u);
  EXPECT_NO_FATAL_FAILURE(FireFramePresentedCallback());
  EXPECT_EQ(on_frame_presented_call_count_, 1u);
  // TODO(): The session with the failed update should not receive an `OnFramePresented` call.
  EXPECT_EQ(last_latched_times_.size(), 2u);
  EXPECT_TRUE(last_latched_times_.count(kSessionId1));
  EXPECT_TRUE(last_latched_times_.count(kSessionId2));
}

TEST_F(FrameSchedulerTest, NoOpUpdateWithSecondPendingUpdate_ShouldBeRescheduled) {
  constexpr SessionId kSessionId = 1;

  EXPECT_EQ(update_sessions_call_count_, 0u);

  ScheduleUpdate(kSessionId, Now() + vsync_timing_->vsync_interval());
  // Schedule a second update with an offset of 4ms beyond the vsync interval.
  // This offset is chosen to be greater than the maximum vsync snapping threshold
  // (`kMaxSnapThreshold` = 3ms), preventing the scheduler from snapping the target
  // presentation time back to the vsync interval and coalescing the updates.
  ScheduleUpdate(kSessionId, Now() + (vsync_timing_->vsync_interval() + zx::msec(4)));

  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_EQ(update_sessions_call_count_, 1u);

  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_EQ(update_sessions_call_count_, 2u);
}

TEST_F(FrameSchedulerTest, LongRenderTime_ShouldTriggerAReschedule_WithALatePresent) {
  constexpr SessionId kSessionId = 1;

  // Guarantee the vsync interval here is what we expect.
  zx::duration interval = zx::msec(100);
  vsync_timing_->set_vsync_interval(interval);
  EXPECT_EQ(0, Now().get());

  // Schedule a frame
  ScheduleUpdate(kSessionId, zx::time(0));

  EXPECT_EQ(update_sessions_call_count_, 0u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  // Trigger an update
  auto update_time = zx::time(vsync_timing_->last_vsync_time() + vsync_timing_->vsync_interval());

  // Go to vsync.
  RunLoopUntil(update_time);
  vsync_timing_->set_last_vsync_time(Now());

  // Present should have been scheduled and handled.
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // End the frame, more than halfway through the vsync, so that the next update cannot complete in
  // time, given prediction.
  RunLoopFor(zx::msec(91));
  FireFramePresentedCallback(
      Timestamps{.render_done_time = Now(), .actual_presentation_time = Now()});
  EXPECT_FALSE(frame_presented_callback_.has_value());

  ScheduleUpdate(kSessionId, zx::time(0));

  // Go to vsync.
  RunLoopUntil(zx::time(vsync_timing_->last_vsync_time() + vsync_timing_->vsync_interval()));
  vsync_timing_->set_last_vsync_time(Now());

  // Nothing should have been scheduled yet.
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  // Wait for one more vsync period.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest, SinglePredictedPresentation_ShouldBeReasonable) {
  zx::time next_vsync = vsync_timing_->last_vsync_time() + vsync_timing_->vsync_interval();

  // Ask for a prediction for one frame into the future.
  std::vector<scheduling::FuturePresentationInfo> predicted_presents =
      scheduler_.GetFuturePresentationInfos(zx::duration(0));

  EXPECT_GE(predicted_presents.size(), 1u);
  EXPECT_EQ(predicted_presents[0].presentation_time, next_vsync);

  for (size_t i = 0; i < predicted_presents.size(); i++) {
    auto current = std::move(predicted_presents[i]);
    EXPECT_LT(current.latch_point, current.presentation_time);
    EXPECT_GE(current.latch_point, Now());
  }
}

TEST_F(FrameSchedulerTest, ArbitraryPredictedPresentation_ShouldBeReasonable) {
  // The main and only difference between this test and
  // `SinglePredictedPresentation_ShouldBeReasonable` above is that we advance the clock before
  // asking for a prediction, to ensure that `GetPredictions()` works in a more general sense.

  // Advance the clock to vsync1.
  zx::time vsync0 = vsync_timing_->last_vsync_time();
  zx::time vsync1 = vsync0 + vsync_timing_->vsync_interval();
  zx::time vsync = vsync1 + vsync_timing_->vsync_interval();

  EXPECT_GT(vsync_timing_->vsync_interval(), zx::duration(0));
  EXPECT_EQ(vsync0, Now());

  RunLoopUntil(vsync1);

  // Ask for a prediction.
  std::vector<scheduling::FuturePresentationInfo> predicted_presents =
      scheduler_.GetFuturePresentationInfos(zx::duration(0));

  EXPECT_GE(predicted_presents.size(), 1u);
  EXPECT_EQ(predicted_presents[0].presentation_time, vsync);

  for (size_t i = 0; i < predicted_presents.size(); i++) {
    auto current = std::move(predicted_presents[i]);
    EXPECT_LT(current.latch_point, current.presentation_time);
    EXPECT_GE(current.latch_point, Now());
  }
}

TEST_F(FrameSchedulerTest, MultiplePredictedPresentations_ShouldBeReasonable) {
  zx::time vsync0 = vsync_timing_->last_vsync_time();
  zx::time vsync1 = vsync0 + vsync_timing_->vsync_interval();
  zx::time vsync = vsync1 + vsync_timing_->vsync_interval();
  zx::time vsync3 = vsync + vsync_timing_->vsync_interval();
  zx::time vsync4 = vsync3 + vsync_timing_->vsync_interval();

  // What we really want is a positive difference between each vsync.
  EXPECT_GT(vsync_timing_->vsync_interval(), zx::duration(0));

  // Ask for a prediction a few frames into the future.
  std::vector<scheduling::FuturePresentationInfo> predicted_presents =
      scheduler_.GetFuturePresentationInfos(zx::duration((vsync4 - vsync0).get()));

  // Expect at least one frame of prediction.
  EXPECT_GE(predicted_presents.size(), 1u);

  auto past_prediction = std::move(predicted_presents[0]);

  for (size_t i = 0; i < predicted_presents.size(); i++) {
    auto current = std::move(predicted_presents[i]);
    EXPECT_LT(current.latch_point, current.presentation_time);
    EXPECT_GE(current.latch_point, Now());

    if (i > 0)
      EXPECT_LT(past_prediction.presentation_time, current.presentation_time);

    past_prediction = std::move(current);
  }
}

TEST_F(FrameSchedulerTest, InfinitelyLargePredictionRequest_ShouldBeTruncated) {
  zx::time next_vsync = vsync_timing_->last_vsync_time() + vsync_timing_->vsync_interval();

  // Ask for an extremely large prediction duration.
  std::vector<scheduling::FuturePresentationInfo> predicted_presents =
      scheduler_.GetFuturePresentationInfos(zx::duration(INTMAX_MAX));

  constexpr static const uint64_t kOverlyLargeRequestCount = 100u;

  EXPECT_LE(predicted_presents.size(), kOverlyLargeRequestCount);
  EXPECT_EQ(predicted_presents[0].presentation_time, next_vsync);

  for (size_t i = 0; i < predicted_presents.size(); i++) {
    auto current = std::move(predicted_presents[i]);
    EXPECT_LT(current.latch_point, current.presentation_time);
    EXPECT_GE(current.latch_point, Now());
  }
}

// Tests whether the `OnPresented` is called at the correct times with the correct
// data.
TEST_F(FrameSchedulerTest, SessionUpdater_OnPresented_Test) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  // Schedule a couple of updates, all of which should be handled this frame.
  ScheduleUpdate(kSessionId1, zx::time(0));
  ScheduleUpdate(kSessionId1, zx::time(0));
  ScheduleUpdate(kSessionId1, zx::time(0));
  ScheduleUpdate(kSessionId2, zx::time(0));

  // Schedule updates for next frame.
  ScheduleUpdate(kSessionId1,
                 zx::time(0) + zx::duration(2 * vsync_timing_->vsync_interval().get()));
  ScheduleUpdate(kSessionId2,
                 zx::time(0) + zx::duration(2 * vsync_timing_->vsync_interval().get()));

  EXPECT_TRUE(last_latched_times_.empty());

  RunLoopFor(vsync_timing_->vsync_interval());
  const zx::time kPresentationTime1 = Now();
  FireFramePresentedCallback();
  RunLoopUntilIdle();
  {
    // The first batch of updates should have been presented.
    auto result_map = last_latched_times_;
    EXPECT_EQ(last_presented_time_, kPresentationTime1);
    EXPECT_EQ(result_map.size(), 2u);  // Both sessions should have updates.
    EXPECT_EQ(result_map.at(kSessionId1).size(), 3u);
    EXPECT_EQ(result_map.at(kSessionId2).size(), 1u);
    for (auto& [session_id, present_map] : result_map) {
      for (auto& [present_id, latched_time] : present_map) {
        // We don't know latched time, but it should have been set.
        EXPECT_NE(latched_time, zx::time(0));
      }
    }
  }

  // End next frame.
  RunLoopFor(zx::sec(2));
  const zx::time kPresentationTime2 = Now();
  FireFramePresentedCallback();
  RunLoopUntilIdle();
  {
    // The second batch of updates should have been presented.
    auto result_map = last_latched_times_;
    EXPECT_EQ(last_presented_time_, kPresentationTime2);
    EXPECT_EQ(result_map.size(), 2u);
    EXPECT_EQ(result_map.at(kSessionId1).size(), 1u);
    EXPECT_EQ(result_map.at(kSessionId2).size(), 1u);
    for (auto& [session_id, present_map] : result_map) {
      for (auto& [present_id, latched_time] : present_map) {
        EXPECT_NE(latched_time, zx::time(0));
      }
    }
  }
}

TEST_F(FrameSchedulerTest, DelayedRendering_ShouldProduceLatchedTimes) {
  constexpr SessionId kSessionId = 1;
  EXPECT_EQ(update_sessions_call_count_, 0u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  // Schedule an update for now.
  zx::time now = Now();
  ScheduleUpdate(kSessionId, now);

  // Wait for one vsync period.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));

  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // Schedule 2 other updates for now, while Scenic is still rendering.
  ScheduleUpdate(kSessionId, now);
  ScheduleUpdate(kSessionId, now);
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));

  // Updates should be applied, but not rendered.
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // Schedule 2 other updates for now, again while Scenic is still rendering.
  ScheduleUpdate(kSessionId, now);
  ScheduleUpdate(kSessionId, now);
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));

  // Updates should be applied, but not rendered.
  EXPECT_EQ(update_sessions_call_count_, 3u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // End previous frame.
  FireFramePresentedCallback();
  EXPECT_FALSE(frame_presented_callback_.has_value());
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));

  // We expect 1 latched time submitted in the first frame.
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 1u);

  // Second render should have occurred.
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // End second frame.
  FireFramePresentedCallback();
  EXPECT_FALSE(frame_presented_callback_.has_value());
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));

  // We expect 4 latched times submitted in the second frame.
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 4u);
}

TEST_F(FrameSchedulerTest, RenderContinuously_ShouldCauseRenders_WithoutScheduledUpdates) {
  // No scheduled update. Run a vsync interval and observe no attempted renders.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_FALSE(frame_presented_callback_.has_value());

  scheduler_.SetRenderContinuously(true);

  // Still no scheduled updates. Run a vsync interval and observe an attempted render.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // With a frame pending we should see no more attempted renders until it is completed.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_TRUE(frame_presented_callback_.has_value());
  EXPECT_EQ(on_frame_presented_call_count_, 0u);

  FireFramePresentedCallback();
  EXPECT_EQ(on_frame_presented_call_count_, 1u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  // With the previous frame complete, we should now see another attempted render in the next vsync
  // interval.
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // After disabling continuous rendering we should no longer see attempted renders.
  scheduler_.SetRenderContinuously(false);
  FireFramePresentedCallback();
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_FALSE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest, ForceRenderFrameRendersWithoutUpdates) {
  constexpr SessionId kSessionId = 1;

  ScheduleUpdate(kSessionId, Now());
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_TRUE(frame_presented_callback_.has_value());
  FireFramePresentedCallback();
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_FALSE(frame_presented_callback_.has_value());
  EXPECT_EQ(update_sessions_call_count_, 1u);

  scheduler_.ForceRenderFrame();
  RunLoopUntilIdle();
  EXPECT_TRUE(frame_presented_callback_.has_value());
  EXPECT_EQ(update_sessions_call_count_, 2u);

  FireFramePresentedCallback();
  RunLoopFor(zx::duration(vsync_timing_->vsync_interval()));
  EXPECT_FALSE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest, ScheduleAsap_ShouldBeScheduledAsap) {
  constexpr SessionId kSessionId = 1;

  EXPECT_EQ(update_sessions_call_count_, 0u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  // Schedule an update for the next vsync, with `schedule_asap=true`.
  // It should be scheduled immediately because it IS within the next vsync interval.
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();
  zx::time next_vsync_time = vsync_timing_->last_vsync_time() + vsync_interval;

  ScheduleUpdate(kSessionId, next_vsync_time, /*squashable*/ true,
                 /*schedule_asap*/ true);

  // The update SHOULD be applied immediately.
  RunLoopUntilIdle();

  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest, AsapUpdate_ShouldPreemptNormallyScheduledUpdate) {
  constexpr SessionId kSessionId = 1;
  constexpr SessionId kScheduleAsapSessionId = 2;

  // Schedule a normal update far in the future.
  ScheduleUpdate(kSessionId, Now() + zx::sec(10), /*squashable*/ true, /*schedule_asap*/ false);

  // The task should be scheduled, but not run yet.
  // Let the first schedule request go through.
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 0u);

  // Now schedule an ASAP update for "now".
  ScheduleUpdate(kScheduleAsapSessionId, Now(), /*squashable*/ true, /*schedule_asap*/ true);

  // The ASAP update should cause an immediate render.
  RunLoopUntilIdle();

  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // The frame should only contain the ASAP update, because the other one is for the future.
  FireFramePresentedCallback();
  EXPECT_EQ(last_latched_times_.at(kScheduleAsapSessionId).size(), 1u);

  // Now run until the original update should have been processed.
  RunLoopFor(zx::sec(11));
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
  FireFramePresentedCallback();
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 1u);
}

TEST_F(FrameSchedulerTest, AsapAndNormalUpdateForSameTime_ShouldBeScheduledAsap) {
  constexpr SessionId kSessionId = 1;
  constexpr SessionId kScheduleAsapSessionId = 2;

  // Schedule a normal update and an ASAP update for the next vsync.
  zx::time presentation_time = vsync_timing_->last_vsync_time() + vsync_timing_->vsync_interval();

  ScheduleUpdate(kSessionId, presentation_time, /*squashable*/ true, /*schedule_asap*/ false);
  ScheduleUpdate(kScheduleAsapSessionId, presentation_time, /*squashable*/ true,
                 /*schedule_asap*/ true);

  // The ASAP flag should cause them to be scheduled immediately since it's the next vsync.
  RunLoopUntilIdle();

  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // The frame should contain both updates.
  FireFramePresentedCallback();
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 1u);
  EXPECT_EQ(last_latched_times_.at(kScheduleAsapSessionId).size(), 1u);
}

TEST_F(FrameSchedulerTest, UnsquashableAsapUpdate_ShouldNotBeSquashedWithNextAsap) {
  constexpr SessionId kSessionId = 1;

  // Schedule an unsquashable ASAP update, then a squashable one.
  ScheduleUpdate(kSessionId, Now(), /*squashable*/ false, /*schedule_asap*/ true);
  ScheduleUpdate(kSessionId, Now(), /*squashable*/ true, /*schedule_asap*/ true);

  // The first update should be rendered immediately.
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());

  // It should only contain the first update. Present the frame to allow the next update to be
  // scheduled.
  FireFramePresentedCallback();
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 1u);

  // The second update should be rendered in the next frame.
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
  FireFramePresentedCallback();
  EXPECT_EQ(last_latched_times_.at(kSessionId).size(), 1u);
}

TEST_F(FrameSchedulerTest, ScheduleAsap_WhenNowExceedsPredictedTarget_ShouldClampWakeupTime) {
  // Create a local scheduler for this test.
  DefaultFrameScheduler local_scheduler(
      std::make_unique<WindowedFramePredictor>(DefaultFrameScheduler::kMinPredictedFrameDuration,
                                               DefaultFrameScheduler::kInitialRenderDuration,
                                               DefaultFrameScheduler::kInitialUpdateDuration));

  zx::time captured_presentation_time = zx::time(0);
  zx::time captured_latched_time = zx::time(0);
  FramePresentedCallback presented_callback;

  local_scheduler.Initialize(
      vsync_timing_, /*update_sessions*/ [](auto&, auto) {}, /*on_cpu_work_done*/ []() {},
      /*on_frame_presented*/
      [&](auto latched_times, auto) {
        if (latched_times.contains(1) && latched_times.at(1).contains(1)) {
          captured_latched_time = latched_times.at(1).at(1);
        }
      },
      /*render_scheduled_frame*/
      [&](auto, auto presentation_time, auto callback) {
        captured_presentation_time = presentation_time;
        presented_callback = std::move(callback);
      },
      SchedulingMode::kFixedRate);

  // Advance clock to a time past the next vsync (simulating an idle gap or delayed VSync).
  // `vsync_interval` = 100ms. `last_vsync` = 0. `next_vsync` = 100ms (stale).
  // We advance to 120ms, so the next projected vsync on the VSync grid is 200ms.
  zx::time past_vsync_time =
      vsync_timing_->last_vsync_time() + vsync_timing_->vsync_interval() + zx::msec(20);
  RunLoopUntil(past_vsync_time);

  // Schedule update ASAP.
  const SchedulingIdPair kIdPair = {1, 1};
  local_scheduler.ScheduleUpdateForSession(zx::time(0), kIdPair, /*squashable=*/true,
                                           /*schedule_asap=*/true);

  // Trigger `MaybeRenderFrame`.
  RunLoopUntilIdle();

  // Verify `target_presentation_time` was projected forward onto the VSync grid (200ms >= now).
  // Even though we are at 120ms, the scheduler projects forward using the known vsync timing
  // rather than targeting the stale 100ms vsync in the past.
  zx::time expected_target = vsync_timing_->last_vsync_time() + vsync_timing_->vsync_interval() * 2;
  EXPECT_EQ(captured_presentation_time, expected_target);

  // Verify `wakeup_time` (and thus `latched_time`) was `now` (120ms <= target=200ms) rather than
  // clamped backward to a past target.
  ASSERT_TRUE(presented_callback);
  presented_callback(CreateTimestamps());
  EXPECT_EQ(captured_latched_time, past_vsync_time);
}

TEST_F(FrameSchedulerTest, ScheduleAsapWithFutureTime_ShouldScheduleForFuture) {
  constexpr SessionId kSessionId = 1;
  const zx::time now = Now();
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();

  // Schedule a frame for 5 vsyncs in the future, but with `schedule_asap=true`.
  // This should NOT be scheduled immediately because the requested time is far in the future.
  const zx::time future_time = now + vsync_interval * 5;

  ScheduleUpdate(kSessionId, future_time, /*squashable=*/true, /*schedule_asap=*/true);

  // Run loop for a short time (less than `future_time`). Should NOT render yet.
  RunLoopFor(vsync_interval * 2);
  EXPECT_EQ(update_sessions_call_count_, 0u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  // Run loop until the future time. NOW it should render.
  RunLoopUntil(future_time);
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest, ScheduleAsapWithImmediateTime_ShouldScheduleASAP) {
  constexpr SessionId kSessionId = 1;
  const zx::time now = Now();
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();

  // Schedule a frame for "now" (which is within the current vsync interval), with
  // `schedule_asap=true`. This SHOULD be scheduled immediately.
  const zx::time immediate_time = now;

  ScheduleUpdate(kSessionId, immediate_time, /*squashable=*/true, /*schedule_asap=*/true);

  // It should run immediately (or at least very soon), not waiting for a full latch point if we are
  // "ASAP". However, the test fixture's `Now()` simulates time. Check that it's scheduled.
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest, ScheduleAsapWithZeroTime_ShouldScheduleASAP) {
  constexpr SessionId kSessionId = 1;

  // Schedule a frame for time 0, with `schedule_asap=true`.
  // This SHOULD be scheduled immediately.
  ScheduleUpdate(kSessionId, zx::time(0), /*squashable=*/true, /*schedule_asap=*/true);

  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest,
       ScheduleAsap_WhenPreviousFrameStillInFlight_ShouldRenderImmediatelyAfterPresentation) {
  constexpr SessionId kSessionId = 1;

  // Render frame 1 and leave it in flight.
  ScheduleUpdate(kSessionId, Now(), /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 1u);
  ASSERT_TRUE(frame_presented_callback_.has_value());

  // Advance slightly and schedule frame 2 with `schedule_asap=true` while frame 1 is still in
  // flight. Frame 2 will latch updates and then skip rendering until frame 1 completes.
  RunLoopFor(zx::msec(5));
  ScheduleUpdate(kSessionId, Now(), /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_EQ(cpu_work_done_count_, 1u);

  // Completing frame 1 should reschedule the skipped ASAP frame to render immediately (`now`), not
  // defer it to the next predicted latch point.
  FireFramePresentedCallback();
  RunLoopUntilIdle();
  EXPECT_EQ(cpu_work_done_count_, 2u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest,
       NormalSession_WhenPreviousFrameStillInFlight_ShouldPaceViaFramePredictorAfterPresentation) {
  constexpr SessionId kSessionId = 1;
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();

  // Render frame 1 for a normal session and leave it in flight.
  ScheduleUpdate(kSessionId, zx::time(0), /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopFor(vsync_interval);
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_EQ(cpu_work_done_count_, 1u);
  ASSERT_TRUE(frame_presented_callback_.has_value());

  // Schedule normal frame 2 while frame 1 is still in flight; it latches updates and skips
  // rendering until frame 1 completes.
  vsync_timing_->set_last_vsync_time(Now());
  ScheduleUpdate(kSessionId, zx::time(0), /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopFor(vsync_interval);
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_EQ(cpu_work_done_count_, 1u);

  // Completing frame 1 must pace the latched normal frame via `FramePredictor` instead of waking
  // immediately (`schedule_asap=true`).
  vsync_timing_->set_last_vsync_time(Now());
  FireFramePresentedCallback();
  RunLoopUntilIdle();
  EXPECT_EQ(cpu_work_done_count_, 1u);
  EXPECT_FALSE(frame_presented_callback_.has_value());
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  EXPECT_GT(*scheduler_.next_wakeup(), Now());

  RunLoopFor(vsync_interval);
  EXPECT_EQ(cpu_work_done_count_, 2u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest,
       NormalSession_WithUncollectedFutureAsapWhileInFlight_ShouldPaceViaFramePredictor) {
  constexpr SessionId kAsapSessionId = 1;
  constexpr SessionId kNormalSessionId = 2;
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();

  // Render normal frame 1 and leave it in flight.
  ScheduleUpdate(kNormalSessionId, zx::time(0), /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopFor(vsync_interval);
  ASSERT_EQ(cpu_work_done_count_, 1u);
  ASSERT_TRUE(frame_presented_callback_.has_value());
  vsync_timing_->set_last_vsync_time(Now());

  // Schedule a future ASAP present on session 1 and a normal present on session 2 while frame 1 is
  // in flight. Only session 2 should latch; session 1's future ASAP request remains pending.
  ScheduleUpdate(kAsapSessionId, Now() + vsync_interval * 5, /*squashable=*/true,
                 /*schedule_asap=*/true);
  ScheduleUpdate(kNormalSessionId, zx::time(0), /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopFor(vsync_interval);
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_EQ(last_sessions_to_update_.size(), 1u);
  EXPECT_EQ(cpu_work_done_count_, 1u);

  // Completing frame 1 must pace session 2's latched normal frame via `FramePredictor`, not wake
  // immediately due to session 1's uncollected future ASAP request.
  vsync_timing_->set_last_vsync_time(Now());
  FireFramePresentedCallback();
  RunLoopUntilIdle();
  EXPECT_EQ(cpu_work_done_count_, 1u);
  EXPECT_FALSE(frame_presented_callback_.has_value());
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  EXPECT_GT(*scheduler_.next_wakeup(), Now());
}

TEST_F(FrameSchedulerTest,
       ScheduleAsap_CoLatchedWithHigherIdNormalSessionWhileInFlight_ShouldRenderImmediately) {
  constexpr SessionId kAsapSessionId = 1;
  constexpr SessionId kNormalSessionId = 2;

  // Render frame 1 and leave it in flight.
  ScheduleUpdate(kAsapSessionId, Now(), /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntilIdle();
  ASSERT_EQ(cpu_work_done_count_, 1u);
  ASSERT_TRUE(frame_presented_callback_.has_value());

  // Co-latch a higher-ID normal session with a lower-ID ASAP session in the same collection pass
  // while frame 1 is still in flight.
  RunLoopFor(zx::msec(5));
  ScheduleUpdate(kNormalSessionId, zx::time(0), /*squashable=*/true, /*schedule_asap=*/false);
  ScheduleUpdate(kAsapSessionId, Now(), /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_EQ(last_sessions_to_update_.size(), 2u);
  EXPECT_EQ(cpu_work_done_count_, 1u);

  // Completing frame 1 must reschedule immediately because session 1's ASAP present was collected.
  FireFramePresentedCallback();
  RunLoopUntilIdle();
  EXPECT_EQ(cpu_work_done_count_, 2u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest,
       ScheduleAsap_FollowedByNormalLatchWhileInFlight_PreservesAsapThenClearsAfterRender) {
  constexpr SessionId kAsapSessionId = 1;
  constexpr SessionId kNormalSessionId = 2;
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();

  // Render frame 1 and leave it in flight.
  ScheduleUpdate(kAsapSessionId, Now(), /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 1u);
  ASSERT_TRUE(frame_presented_callback_.has_value());

  // Latch an ASAP update while frame 1 is in flight.
  RunLoopFor(zx::msec(5));
  ScheduleUpdate(kAsapSessionId, Now(), /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_EQ(cpu_work_done_count_, 1u);

  // Also latch a normal update on another session while frame 1 is still in flight.
  ScheduleUpdate(kNormalSessionId, zx::time(0), /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopFor(vsync_interval);
  EXPECT_EQ(update_sessions_call_count_, 3u);
  EXPECT_EQ(cpu_work_done_count_, 1u);

  // Completing frame 1 must still reschedule immediately because the latched frame included an
  // ASAP update.
  FireFramePresentedCallback();
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 4u);
  EXPECT_EQ(cpu_work_done_count_, 2u);
  ASSERT_TRUE(frame_presented_callback_.has_value());

  // Once rendered, the latched-ASAP flag must be cleared so a subsequent normal dropped-in-flight
  // frame paces via `FramePredictor`.
  vsync_timing_->set_last_vsync_time(Now());
  ScheduleUpdate(kNormalSessionId, zx::time(0), /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopFor(vsync_interval);
  EXPECT_EQ(update_sessions_call_count_, 5u);
  EXPECT_EQ(cpu_work_done_count_, 2u);

  vsync_timing_->set_last_vsync_time(Now());
  FireFramePresentedCallback();
  RunLoopUntilIdle();
  EXPECT_EQ(cpu_work_done_count_, 2u);
  EXPECT_FALSE(frame_presented_callback_.has_value());
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  EXPECT_GT(*scheduler_.next_wakeup(), Now());

  RunLoopFor(vsync_interval);
  EXPECT_EQ(cpu_work_done_count_, 3u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest,
       ScheduleAsap_FutureAsapUpdateOnOtherSession_ShouldNotForceImmediateWakeupForNormalSession) {
  constexpr SessionId kAsapSessionId = 1;
  constexpr SessionId kNormalSessionId = 2;
  const zx::duration vsync_interval = vsync_timing_->vsync_interval();

  // Session 1 schedules a future ASAP update (5 VSyncs out).
  // Session 2 schedules a normal (non-ASAP) update for the next VSync.
  ScheduleUpdate(kAsapSessionId, Now() + vsync_interval * 5, /*squashable=*/true,
                 /*schedule_asap=*/true);
  ScheduleUpdate(kNormalSessionId, Now() + vsync_interval, /*squashable=*/true,
                 /*schedule_asap=*/false);

  // Session 2's normal update should wait for its predicted latch point, not wake immediately at
  // `Now() = 0` due to Session 1's `schedule_asap` flag.
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_call_count_, 0u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  RunLoopUntil(Now() + vsync_interval);
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(frame_presented_callback_.has_value());
}

TEST_F(FrameSchedulerTest,
       ScheduleAsap_FutureTargetAt60FpsOn120HzDisplay_WakesAfterPrecedingVsyncWithoutEarlyPresent) {
  class TrackingFramePredictor : public FramePredictor {
   public:
    TrackingFramePredictor(uint64_t* prediction_count, uint64_t* update_count,
                           uint64_t* render_count)
        : prediction_count_(prediction_count),
          update_count_(update_count),
          render_count_(render_count) {}
    PredictedTimes GetPrediction(PredictionRequest request) const override {
      ++(*prediction_count_);
      const zx::time next_vsync =
          ComputeNextVsyncTime(request.last_vsync_time, request.vsync_interval,
                               std::max(request.now, request.requested_presentation_time));
      // Simulate an unseeded 9ms frame duration (> 8.489ms 120Hz interval) that would otherwise
      // wake before V_1 and cause an Early Present.
      return {.latch_point_time = next_vsync - zx::msec(9), .presentation_time = next_vsync};
    }
    void ReportRenderDuration(zx::duration) override { ++(*render_count_); }
    void ReportUpdateDuration(zx::duration) override { ++(*update_count_); }

   private:
    uint64_t* prediction_count_;
    uint64_t* update_count_;
    uint64_t* render_count_;
  };

  constexpr zx::duration k120HzInterval = zx::nsec(8'489'396);
  auto vsync_timing = std::make_shared<VsyncTiming>();
  vsync_timing->set_last_vsync_time(zx::time(0));
  vsync_timing->set_vsync_interval(k120HzInterval);

  uint64_t prediction_calls = 0;
  uint64_t update_duration_reports = 0;
  uint64_t render_duration_reports = 0;
  DefaultFrameScheduler local_scheduler(std::make_unique<TrackingFramePredictor>(
      &prediction_calls, &update_duration_reports, &render_duration_reports));

  zx::time captured_presentation_time = zx::time(0);
  zx::time captured_render_time = zx::time(0);
  FramePresentedCallback presented_callback;
  local_scheduler.Initialize(
      vsync_timing, /*update_sessions*/ [](auto&, auto) {}, /*on_cpu_work_done*/ []() {},
      /*on_frame_presented*/ [](auto, auto) {},
      /*render_scheduled_frame*/
      [&](auto, auto presentation_time, auto callback) {
        captured_presentation_time = presentation_time;
        captured_render_time = Now();
        presented_callback = std::move(callback);
      },
      SchedulingMode::kFixedRate);

  // At 60 fps on a 120 Hz TE display, no frame is in flight during [V_0, V_1], and the client
  // submits the frame for V_2 at `now = 4ms` (before V_1).
  RunLoopUntil(zx::time(0) + zx::msec(4));
  const zx::time vsync_1 = zx::time(0) + k120HzInterval;
  const zx::time vsync_2 = zx::time(0) + k120HzInterval * 2;
  local_scheduler.ScheduleUpdateForSession(vsync_2, {1, 1}, /*squashable=*/true,
                                           /*schedule_asap=*/true);

  // Must NOT consult `FramePredictor` or wake before V_1 (which would Early Present on V_1).
  // Instead, arms a hardware VSync-edge barrier at V_1 with a midpoint fallback timer.
  EXPECT_EQ(prediction_calls, 0u);
  EXPECT_EQ(local_scheduler.next_wakeup(), vsync_1);
  RunLoopUntil(vsync_1);
  EXPECT_FALSE(presented_callback);

  // Once the real hardware V_1 edge arrives, the scheduler wakes immediately at `now` with zero
  // post-VSync margin loss.
  local_scheduler.OnHardwareVsyncEdge(vsync_1);
  RunLoopUntilIdle();
  ASSERT_TRUE(presented_callback);
  EXPECT_EQ(captured_presentation_time, vsync_2);
  EXPECT_EQ(captured_render_time, vsync_1);

  // Duration reports still seed `FramePredictor` for `GetFuturePresentationInfos()` / non-ASAP.
  presented_callback(CreateTimestamps());
  EXPECT_EQ(update_duration_reports, 1u);
  EXPECT_EQ(render_duration_reports, 1u);
}

TEST_F(FrameSchedulerTest, NextWakeupReflectsPendingFrameRenderTask) {
  EXPECT_FALSE(scheduler_.next_wakeup().has_value());

  constexpr SessionId kSessionId = 1;
  const zx::time future_time = Now() + vsync_timing_->vsync_interval() * 3;
  ScheduleUpdate(kSessionId, future_time, /*squashable=*/true, /*schedule_asap=*/false);

  const std::optional<zx::time> scheduled_wakeup = scheduler_.next_wakeup();
  ASSERT_TRUE(scheduled_wakeup.has_value());
  EXPECT_GT(*scheduled_wakeup, Now());
  EXPECT_LT(*scheduled_wakeup, future_time);

  RunLoopUntil(*scheduled_wakeup - zx::nsec(1));
  EXPECT_EQ(update_sessions_call_count_, 0u);
  EXPECT_EQ(scheduler_.next_wakeup(), scheduled_wakeup);

  RunLoopUntil(*scheduled_wakeup);
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_FALSE(scheduler_.next_wakeup().has_value());

  const zx::time later_time = Now() + vsync_timing_->vsync_interval() * 4;
  ScheduleUpdate(kSessionId, later_time, /*squashable=*/true, /*schedule_asap=*/false);
  const std::optional<zx::time> later_wakeup = scheduler_.next_wakeup();
  ASSERT_TRUE(later_wakeup.has_value());

  constexpr SessionId kSecondSessionId = 2;
  const zx::time earlier_time = Now() + vsync_timing_->vsync_interval() * 2;
  ScheduleUpdate(kSecondSessionId, earlier_time, /*squashable=*/true, /*schedule_asap=*/false);
  const std::optional<zx::time> earlier_wakeup = scheduler_.next_wakeup();
  ASSERT_TRUE(earlier_wakeup.has_value());
  EXPECT_LT(*earlier_wakeup, *later_wakeup);
}

TEST_F(FrameSchedulerTest, VrrIdleGap_PreservesPeakTeGrid) {
  constexpr SessionId kSessionId = 1;
  constexpr zx::duration kPeakTePeriod = zx::nsec(8'489'396);
  vsync_timing_->set_vsync_interval(kPeakTePeriod);
  vsync_timing_->set_last_vsync_time(zx::time(0));

  // Simulate a 60-period (~509ms) VRR self-refresh idle gap during which the display skipped
  // intermediate VSync notifications while keeping its peak TE period unchanged.
  const zx::time idle_exit_vsync = zx::time(0) + (kPeakTePeriod * 60);
  RunLoopUntil(idle_exit_vsync);
  vsync_timing_->set_last_vsync_time(idle_exit_vsync);
  EXPECT_EQ(vsync_timing_->vsync_interval(), kPeakTePeriod);

  zx::time scheduled_presentation_time{0};
  DefaultFrameScheduler vrr_scheduler(std::make_unique<WindowedFramePredictor>(
      /*min_predicted_frame_duration=*/zx::msec(0),
      /*initial_render_duration_prediction=*/zx::msec(2),
      /*initial_update_duration_prediction=*/zx::msec(1)));
  vrr_scheduler.Initialize(
      vsync_timing_,
      /*update_sessions=*/[](auto&, auto) {},
      /*on_cpu_work_done=*/[]() {},
      /*on_frame_presented=*/[](auto, auto) {},
      /*render_scheduled_frame=*/
      [&scheduled_presentation_time](auto, zx::time presentation_time, auto) {
        scheduled_presentation_time = presentation_time;
      },
      SchedulingMode::kVrr);

  vrr_scheduler.ScheduleUpdateForSession(idle_exit_vsync, {kSessionId, 1}, /*squashable=*/true,
                                         /*schedule_asap=*/false);
  RunLoopFor(kPeakTePeriod);

  // Target presentation time must land cleanly on the next 120Hz TE boundary after the idle gap.
  EXPECT_EQ(scheduled_presentation_time, idle_exit_vsync + kPeakTePeriod);
}

TEST_F(FrameSchedulerTest, NotifyExpectedPresentGatesOnVrrAndScheduleAsap) {
  std::vector<std::pair<zx::time, zx::duration>> forwarded_hints;
  // Uninitialized schedulers must drop `NotifyExpectedPresent()` without crashing.
  {
    DefaultFrameScheduler uninitialized_scheduler(
        std::make_unique<WindowedFramePredictor>(DefaultFrameScheduler::kMinPredictedFrameDuration,
                                                 DefaultFrameScheduler::kInitialRenderDuration,
                                                 DefaultFrameScheduler::kInitialUpdateDuration));
    uninitialized_scheduler.NotifyExpectedPresent(/*session_id=*/1, zx::time(100'000'000),
                                                  zx::nsec(16'666'666), /*schedule_asap=*/true);
    EXPECT_TRUE(forwarded_hints.empty());
  }

  // Fixed-rate displays do not forward VRR cadence hints regardless of `schedule_asap`.
  {
    auto fixed_timing = std::make_shared<VsyncTiming>();
    fixed_timing->set_last_vsync_time(zx::time(0));
    DefaultFrameScheduler fixed_scheduler(
        std::make_unique<WindowedFramePredictor>(DefaultFrameScheduler::kMinPredictedFrameDuration,
                                                 DefaultFrameScheduler::kInitialRenderDuration,
                                                 DefaultFrameScheduler::kInitialUpdateDuration));
    fixed_scheduler.Initialize(
        fixed_timing,
        /*update_sessions=*/[](const auto&, auto) {},
        /*on_cpu_work_done=*/[] {},
        /*on_frame_presented=*/[](const auto&, auto) {},
        /*render_scheduled_frame=*/[](auto, auto, auto) {}, SchedulingMode::kFixedRate,
        /*notify_expected_present=*/
        [&forwarded_hints](zx::time expected_present_time, zx::duration frame_interval) {
          forwarded_hints.emplace_back(expected_present_time, frame_interval);
        });
    fixed_scheduler.NotifyExpectedPresent(/*session_id=*/1, zx::time(100'000'000),
                                          zx::nsec(16'666'666), /*schedule_asap=*/true);
    EXPECT_TRUE(forwarded_hints.empty());
    fixed_scheduler.NotifyExpectedPresent(/*session_id=*/1, zx::time(100'000'000),
                                          zx::nsec(16'666'666), /*schedule_asap=*/false);
    EXPECT_TRUE(forwarded_hints.empty());
  }

  DefaultFrameScheduler hint_scheduler(
      std::make_unique<WindowedFramePredictor>(DefaultFrameScheduler::kMinPredictedFrameDuration,
                                               DefaultFrameScheduler::kInitialRenderDuration,
                                               DefaultFrameScheduler::kInitialUpdateDuration));
  hint_scheduler.Initialize(
      vsync_timing_,
      /*update_sessions=*/[](auto&, auto) {},
      /*on_cpu_work_done=*/[]() {},
      /*on_frame_presented=*/[](auto, auto) {},
      /*render_scheduled_frame=*/[](auto, auto, auto) {}, SchedulingMode::kVrr,
      /*notify_expected_present=*/
      [&forwarded_hints](zx::time expected_present_time, zx::duration frame_interval) {
        forwarded_hints.emplace_back(expected_present_time, frame_interval);
      });

  hint_scheduler.NotifyExpectedPresent(/*session_id=*/1, zx::time(100'000'000), zx::nsec(8'333'333),
                                       /*schedule_asap=*/false);
  EXPECT_TRUE(forwarded_hints.empty());

  hint_scheduler.NotifyExpectedPresent(/*session_id=*/2, zx::time(200'000'000),
                                       zx::nsec(16'666'666), /*schedule_asap=*/true);
  ASSERT_EQ(forwarded_hints.size(), 1u);
  EXPECT_EQ(forwarded_hints[0], std::make_pair(zx::time(200'000'000), zx::nsec(16'666'666)));
}

void DeliverPresent(std::optional<FramePresentedCallback>& pending_present_cb, zx::time render_done,
                    zx::time actual_present) {
  ASSERT_TRUE(pending_present_cb.has_value());
  auto cb = std::move(*pending_present_cb);
  pending_present_cb.reset();
  cb(Timestamps{.render_done_time = render_done, .actual_presentation_time = actual_present});
}

using LatchedUpdates = std::unordered_map<SessionId, PresentId>;

struct ConstantOffsetSchedulerOptions {
  UpdateSessions update_fn = [](const auto&, auto) {};
  zx::duration vsync_interval = zx::msec(4);
  int64_t min_vsync_multiple = 2;
  zx::time last_vsync_time = zx::time(0);
  zx::duration static_vsync_offset = zx::msec(2);
  SchedulingMode mode = SchedulingMode::kVrr;
};

// Configures `vsync_timing` and initializes a `DefaultFrameScheduler` with a constant render
// offset. Defaults configure a 240Hz-like 4ms TE VRR fast-TE grid with 2x (8ms)
// `min_frame_interval` and a 2ms render offset.
std::unique_ptr<DefaultFrameScheduler> CreateConstantOffsetScheduler(
    const std::shared_ptr<VsyncTiming>& vsync_timing, RenderScheduledFrame render_fn,
    ConstantOffsetSchedulerOptions options = {}) {
  vsync_timing->set_vsync_interval(options.vsync_interval);
  vsync_timing->set_min_vsync_multiple(options.min_vsync_multiple);
  vsync_timing->set_last_vsync_time(options.last_vsync_time);

  auto scheduler = std::make_unique<DefaultFrameScheduler>(
      std::make_unique<ConstantFramePredictor>(options.static_vsync_offset));
  scheduler->Initialize(
      vsync_timing, /*update_sessions=*/std::move(options.update_fn),
      /*on_cpu_work_done=*/[] {},
      /*on_frame_presented=*/[](const auto&, auto) {},
      /*render_scheduled_frame=*/std::move(render_fn), options.mode);
  return scheduler;
}

TEST_F(FrameSchedulerTest, VrrFastTeGrid_EnforcesMinFrameIntervalAndShiftsTeParityOnLatePresent) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_, [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      });

  // `GetFuturePresentationInfos` must space predicted VRR slots by `min_frame_interval` (8ms),
  // not raw `vsync_interval` (4ms).
  const auto future_infos = vrr_scheduler->GetFuturePresentationInfos(zx::msec(25));
  ASSERT_GE(future_infos.size(), 3u);
  EXPECT_EQ(future_infos[0].presentation_time, zx::time(0) + zx::msec(4));
  EXPECT_EQ(future_infos[1].presentation_time, zx::time(0) + zx::msec(12));
  EXPECT_EQ(future_infos[2].presentation_time, zx::time(0) + zx::msec(20));

  // Session 1 schedules for even tick 8ms; Session 2 schedules for the subsequent valid frame.
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8), {kSessionId1, 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(12), {kSessionId2, 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);

  // Frame 1 wakes at 6ms targeting even tick 8ms, and arms Frame 2's wakeup for 14ms (targeting
  // even tick 16ms = 8ms + 8ms, skipping illegal 12ms).
  RunLoopUntil(zx::time(0) + zx::msec(6));
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(8));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(14));

  // While Frame 1 (`8ms`) is in flight at `6ms`, `GetFuturePresentationInfos()` must start at
  // `16ms` (latch `14ms`), not the forbidden `12ms` TE tick.
  {
    const auto in_flight_infos = vrr_scheduler->GetFuturePresentationInfos(zx::msec(20));
    ASSERT_FALSE(in_flight_infos.empty());
    EXPECT_EQ(in_flight_infos[0].presentation_time, zx::time(0) + zx::msec(16));
    EXPECT_EQ(in_flight_infos[0].latch_point, zx::time(0) + zx::msec(14));
  }

  // Frame 1 misses 8ms and actually presents 1 TE tick late on odd tick 12ms.
  RunLoopUntil(zx::time(0) + zx::msec(12));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(12));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(10), zx::time(0) + zx::msec(12));

  // Frame 2's armed wakeup must cancel 14ms (target 16ms) and shift to 18ms (target odd tick
  // 20ms = 12ms + 8ms), and `GetFuturePresentationInfos()` must reflect the shifted parity.
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(18));
  {
    const auto late_infos = vrr_scheduler->GetFuturePresentationInfos(zx::msec(20));
    ASSERT_FALSE(late_infos.empty());
    EXPECT_EQ(late_infos[0].presentation_time, zx::time(0) + zx::msec(20));
    EXPECT_EQ(late_infos[0].latch_point, zx::time(0) + zx::msec(18));
  }
  RunLoopUntil(zx::time(0) + zx::msec(18));
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(20));
}

TEST_F(FrameSchedulerTest, VrrFastTeGrid_IdleAndLatePresentForceRenderScheduling) {
  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_, [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      });

  // After idle VSyncs (`last_vsync_time = 40ms`), `ForceRenderFrame()` (`schedule_asap`) must
  // target `last_vsync_time + 4ms` (`44ms`), never the past `last_vsync_time` (`40ms`).
  RunLoopUntil(zx::time(0) + zx::msec(41));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(40));
  vrr_scheduler->ForceRenderFrame();
  RunLoopUntil(zx::time(0) + zx::msec(41));
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(44));

  // While Frame 1 (`44ms`) is still in flight (`!deferred_render_.has_value()`), queue another
  // `ForceRenderFrame()` (no pending session updates) right before Frame 1's late presentation
  // callback arrives at `48ms`. It targets `52ms` with an immediate `48ms` wakeup. After Frame 1
  // presents late at `48ms`, cancelling the armed `52ms` target must re-arm the forced render at
  // `48ms` targeting `56ms` instead of keeping `52ms` or stranding `force_render_next_frame_`.
  RunLoopUntil(zx::time(0) + zx::msec(48));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(44));
  vrr_scheduler->ForceRenderFrame();
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(48));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(48));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(46), zx::time(0) + zx::msec(48));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(48));
  RunLoopUntil(zx::time(0) + zx::msec(48));
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(56));
}

TEST_F(FrameSchedulerTest, VrrFastTeGrid_OnTimeJitterPreservesWakeupAndScheduleAsapRules) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_, [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      });

  // Frame 1 targets 8ms; Frame 2 is armed for 14ms (target 16ms).
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8), {kSessionId1, 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(12), {kSessionId2, 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopUntil(zx::time(0) + zx::msec(6));
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(8));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(14));

  // Frame 1 presents on time with +50us jitter: wakeup at 14ms (target 16ms) must be preserved (not
  // cancelled to 20ms).
  RunLoopUntil(zx::time(0) + zx::msec(8) + zx::usec(50));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(8) + zx::usec(50));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(7),
                 zx::time(0) + zx::msec(8) + zx::usec(50));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(14));

  // 1) After Frame 2 presents at 16ms, a `schedule_asap` `Present(0)` at 17ms wakes immediately at
  //    17ms targeting `earliest_allowed_vsync_time` (24ms, skipping forbidden 20ms).
  RunLoopUntil(zx::time(0) + zx::msec(14));
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(16));
  RunLoopUntil(zx::time(0) + zx::msec(16));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(16));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(15), zx::time(0) + zx::msec(16));

  RunLoopUntil(zx::time(0) + zx::msec(17));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0), {kSessionId1, 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(17));
  RunLoopUntil(zx::time(0) + zx::msec(17));
  ASSERT_EQ(rendered_targets.size(), 3u);
  EXPECT_EQ(rendered_targets[2], zx::time(0) + zx::msec(24));

  // 2) After Frame 3 presents at 24ms, a future `schedule_asap` request past
  //    `earliest_allowed_vsync_time` (36ms > 32ms) at 25ms arms a hardware VSync-edge barrier at
  //    32ms with a midpoint fallback at 34ms (`36ms - 2ms`) rather than waking immediately at 25ms.
  RunLoopUntil(zx::time(0) + zx::msec(24));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(24));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(23), zx::time(0) + zx::msec(24));
  RunLoopUntil(zx::time(0) + zx::msec(25));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(36), {kSessionId1, 3},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(32));
  RunLoopUntil(zx::time(0) + zx::msec(34) - zx::nsec(1));
  EXPECT_EQ(rendered_targets.size(), 3u);
  RunLoopUntil(zx::time(0) + zx::msec(34));
  ASSERT_EQ(rendered_targets.size(), 4u);
  EXPECT_EQ(rendered_targets[3], zx::time(0) + zx::msec(36));
}

TEST_F(FrameSchedulerTest, VrrFastTeGrid_InFlightLatchedRecoveryPacesForFullBudget) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  // 4ms TE grid with 2x (8ms) `min_frame_interval` and `frame_preparation_duration = 5ms`
  // (> `vsync_interval`), modeling GPU workloads on a 240Hz TE / 120Hz VRR panel.
  vsync_timing_->set_vsync_interval(zx::msec(4));
  vsync_timing_->set_min_vsync_multiple(2);
  vsync_timing_->set_last_vsync_time(zx::time(0));

  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = std::make_unique<DefaultFrameScheduler>(
      std::make_unique<ConstantFramePredictor>(/*static_vsync_offset=*/zx::msec(5)));
  vrr_scheduler->Initialize(
      vsync_timing_,
      /*update_sessions=*/[](auto&, auto) {},
      /*on_cpu_work_done=*/[]() {},
      /*on_frame_presented=*/[](auto, auto) {},
      /*render_scheduled_frame=*/
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      },
      SchedulingMode::kVrr);

  // Frame 1 wakes at 3ms targeting 8ms; Frame 2 is armed for 11ms (target 16ms).
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8), {kSessionId1, 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(12), {kSessionId2, 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopUntil(zx::time(0) + zx::msec(3));
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(8));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(11));

  // Frame 2 wakes at 11ms while Frame 1 is still in flight, latching updates and setting
  // `deferred_render_` without starting a second render.
  RunLoopUntil(zx::time(0) + zx::msec(11));
  ASSERT_EQ(rendered_targets.size(), 1u);

  // Frame 1 presents 1 TE tick late at 12ms. `HandleFramePresented()` paces the latched normal
  // frame via `FramePredictor` to wake at 15ms (targeting 20ms), preserving the full 5ms render
  // budget without waking immediately at 12ms.
  RunLoopUntil(zx::time(0) + zx::msec(12));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(12));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(11), zx::time(0) + zx::msec(12));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(15));
  RunLoopUntil(zx::time(0) + zx::msec(15));
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(20));
}

TEST_F(FrameSchedulerTest,
       ScheduleAsap_FutureTargetCoLatchedByNormalWhileInFlight_DoesNotPresentEarly) {
  constexpr SessionId kAsapSessionId = 1;
  constexpr SessionId kNormalSessionId = 2;
  constexpr zx::duration kTeInterval = zx::usec(4167);

  // 4.167ms TE grid (240Hz) with 2x (8.334ms) `min_frame_interval` and a 13ms predicted offset.
  vsync_timing_->set_vsync_interval(kTeInterval);
  vsync_timing_->set_min_vsync_multiple(2);

  std::vector<zx::time> rendered_targets;
  std::unordered_map<SessionId, PresentId> last_updated_sessions;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = std::make_unique<DefaultFrameScheduler>(
      std::make_unique<ConstantFramePredictor>(/*static_vsync_offset=*/zx::msec(13)));
  vrr_scheduler->Initialize(
      vsync_timing_,
      /*update_sessions=*/
      [&](const auto& sessions_to_update, auto) { last_updated_sessions = sessions_to_update; },
      /*on_cpu_work_done=*/[]() {},
      /*on_frame_presented=*/[](auto, auto) {},
      /*render_scheduled_frame=*/
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      },
      SchedulingMode::kVrr);

  // Launch frame 1 at TE tick 1 (4.167ms) targeting TE tick 2 (8.334ms) and leave it in flight.
  RunLoopUntil(zx::time(0) + kTeInterval);
  vsync_timing_->set_last_vsync_time(zx::time(0) + kTeInterval);
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0), {kAsapSessionId, 1}, /*squashable=*/true,
                                          /*schedule_asap=*/true);
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + 2 * kTeInterval);

  // At 5ms (last VSync 4.167ms), schedule a future ASAP present targeting TE tick 5 (20.835ms) and
  // a normal present with `zx::time(0)`. With a 13ms offset, the normal session targets 20.835ms
  // and wakes at 7.835ms, co-latching both presents while frame 1 is still in flight.
  RunLoopUntil(zx::time(0) + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + 5 * kTeInterval, {kAsapSessionId, 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0), {kNormalSessionId, 1}, /*squashable=*/true,
                                          /*schedule_asap=*/false);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + 5 * kTeInterval - zx::msec(13));

  RunLoopUntil(zx::time(0) + 5 * kTeInterval - zx::msec(13));
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(last_updated_sessions.size(), 2u);

  // Frame 1 presents at 8.334ms. `HandleFramePresented()` must preserve the latched ASAP present's
  // 20.835ms target and arm a hardware VSync-edge barrier at TE tick 4 (16.668ms) instead of waking
  // immediately at 8.334ms and presenting early.
  RunLoopUntil(zx::time(0) + 2 * kTeInterval);
  vsync_timing_->set_last_vsync_time(zx::time(0) + 2 * kTeInterval);
  DeliverPresent(pending_present_cb, zx::time(0) + zx::usec(7500), zx::time(0) + 2 * kTeInterval);
  ASSERT_TRUE(vrr_scheduler->next_wakeup().has_value());
  EXPECT_EQ(*vrr_scheduler->next_wakeup(), zx::time(0) + 4 * kTeInterval);
  RunLoopUntilIdle();
  EXPECT_EQ(rendered_targets.size(), 1u);

  // An earlier TE tick (tick 3) must NOT release the barrier.
  RunLoopUntil(zx::time(0) + 3 * kTeInterval);
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + 3 * kTeInterval);
  RunLoopUntilIdle();
  EXPECT_EQ(rendered_targets.size(), 1u);

  // Real hardware edge at TE tick 4 wakes immediately for tick 5.
  RunLoopUntil(zx::time(0) + 4 * kTeInterval);
  EXPECT_EQ(rendered_targets.size(), 1u);
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + 4 * kTeInterval);
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], zx::time(0) + 5 * kTeInterval);
}

TEST_F(FrameSchedulerTest, DeferredRenderMultipleAsapWakeupsPreserveMinimumTimestamp) {
  for (const bool immediate_first : {true, false}) {
    SCOPED_TRACE(immediate_first ? "immediate_then_future" : "future_then_immediate");
    auto timing = std::make_shared<VsyncTiming>();
    constexpr zx::duration kVsyncInterval = zx::msec(10);
    timing->set_vsync_interval(kVsyncInterval);
    timing->set_last_vsync_time(Now());

    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    DefaultFrameScheduler local_scheduler(
        std::make_unique<ConstantFramePredictor>(/*static_vsync_offset=*/zx::msec(25)));
    local_scheduler.Initialize(
        timing,
        /*update_sessions=*/[](auto&, auto) {},
        /*on_cpu_work_done=*/[]() {},
        /*on_frame_presented=*/[](auto, auto) {},
        /*render_scheduled_frame=*/
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        },
        SchedulingMode::kFixedRate);

    const zx::time base = Now();
    // Launch frame 1 targeting `base + 10ms` and leave it in flight.
    local_scheduler.ScheduleUpdateForSession(zx::time(0), {/*session_id=*/1, 1},
                                             /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], base + kVsyncInterval);

    auto latch_immediate_asap = [&]() {
      local_scheduler.ScheduleUpdateForSession(zx::time(0), {/*session_id=*/2, 1},
                                               /*squashable=*/true, /*schedule_asap=*/true);
      RunLoopUntilIdle();
    };
    auto latch_future_asap = [&]() {
      // With a 25ms predicted offset, a predicted present for `base + 30ms` wakes at `base + 5ms`
      // and co-latches session 3's future ASAP present (`base + 30ms`) while frame 1 is in flight.
      local_scheduler.ScheduleUpdateForSession(base + 3 * kVsyncInterval, {/*session_id=*/3, 1},
                                               /*squashable=*/true, /*schedule_asap=*/true);
      local_scheduler.ScheduleUpdateForSession(base + 3 * kVsyncInterval, {/*session_id=*/4, 1},
                                               /*squashable=*/true, /*schedule_asap=*/false);
      RunLoopUntil(base + zx::msec(5));
    };

    if (immediate_first) {
      RunLoopUntil(base + zx::msec(1));
      latch_immediate_asap();
      ASSERT_EQ(rendered_targets.size(), 1u);
      latch_future_asap();
      ASSERT_EQ(rendered_targets.size(), 1u);
    } else {
      latch_future_asap();
      ASSERT_EQ(rendered_targets.size(), 1u);
      RunLoopUntil(base + zx::msec(6));
      latch_immediate_asap();
      ASSERT_EQ(rendered_targets.size(), 1u);
    }

    // Frame 1 presents at `base + 10ms`. Regardless of deferred wakeup order, the earlier
    // immediate ASAP timestamp (`zx::time(0)`) must win over the future ASAP timestamp
    // (`base + 30ms`), rendering immediately at `base + 10ms` instead of arming a barrier at
    // `base + 20ms` (fallback `base + 25ms`).
    RunLoopUntil(base + kVsyncInterval);
    timing->set_last_vsync_time(base + kVsyncInterval);
    DeliverPresent(pending_present_cb, base + zx::msec(9), base + kVsyncInterval);
    EXPECT_EQ(local_scheduler.next_wakeup(), base + kVsyncInterval);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(rendered_targets[1], base + 2 * kVsyncInterval);
  }
}

TEST_F(FrameSchedulerTest, LowerSessionIdPreemptsHigherSessionIdForPredictedAndAsap) {
  constexpr SessionId kLowerSessionId = 1;
  constexpr SessionId kHigherSessionId = 2;
  const zx::duration interval = vsync_timing_->vsync_interval();

  // Predicted: higher SessionId schedules a later frame first, then lower SessionId schedules an
  // earlier frame. `CollectPendingWakeupCandidates()` visits `kLowerSessionId` before
  // `kHigherSessionId`, so `AddPredicted()` must preserve the minimum rather than overwriting.
  ScheduleUpdate(kHigherSessionId, Now() + 4 * interval, /*squashable=*/true,
                 /*schedule_asap=*/false);
  const std::optional<zx::time> higher_predicted_wakeup = scheduler_.next_wakeup();
  ASSERT_TRUE(higher_predicted_wakeup.has_value());

  ScheduleUpdate(kLowerSessionId, Now() + 2 * interval, /*squashable=*/true,
                 /*schedule_asap=*/false);
  const std::optional<zx::time> lower_predicted_wakeup = scheduler_.next_wakeup();
  ASSERT_TRUE(lower_predicted_wakeup.has_value());
  EXPECT_LT(*lower_predicted_wakeup, *higher_predicted_wakeup);

  RunLoopUntil(*lower_predicted_wakeup);
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_TRUE(last_sessions_to_update_.contains(kLowerSessionId));
  EXPECT_FALSE(last_sessions_to_update_.contains(kHigherSessionId));

  // Drain both sessions cleanly before testing ASAP.
  FireFramePresentedCallback();
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  RunLoopUntil(*scheduler_.next_wakeup());
  EXPECT_EQ(update_sessions_call_count_, 2u);
  EXPECT_TRUE(last_sessions_to_update_.contains(kHigherSessionId));
  FireFramePresentedCallback();
  EXPECT_FALSE(scheduler_.next_wakeup().has_value());

  // ASAP: higher SessionId schedules a later future ASAP frame (`+4 * interval`), then lower
  // SessionId schedules an earlier future ASAP frame (`+2 * interval`).
  const zx::time base = Now();
  vsync_timing_->set_last_vsync_time(base);
  ScheduleUpdate(kHigherSessionId, base + 4 * interval, /*squashable=*/true,
                 /*schedule_asap=*/true);
  const std::optional<zx::time> higher_asap_wakeup = scheduler_.next_wakeup();
  ASSERT_TRUE(higher_asap_wakeup.has_value());
  EXPECT_EQ(*higher_asap_wakeup, base + 3 * interval);

  ScheduleUpdate(kLowerSessionId, base + 2 * interval, /*squashable=*/true,
                 /*schedule_asap=*/true);
  const std::optional<zx::time> lower_asap_wakeup = scheduler_.next_wakeup();
  ASSERT_TRUE(lower_asap_wakeup.has_value());
  EXPECT_EQ(*lower_asap_wakeup, base + interval);
  EXPECT_LT(*lower_asap_wakeup, *higher_asap_wakeup);
}

TEST_F(FrameSchedulerTest, VrrHandleFramePresentedMergesDeferredFutureAsapWithPendingImmediate) {
  constexpr SessionId kDeferredAsapSession = 1;
  constexpr SessionId kNormalSession = 2;
  constexpr SessionId kPendingImmediateAsapSession = 3;
  constexpr zx::duration kTeInterval = zx::usec(4167);

  vsync_timing_->set_vsync_interval(kTeInterval);
  vsync_timing_->set_min_vsync_multiple(2);

  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  DefaultFrameScheduler vrr_scheduler(
      std::make_unique<ConstantFramePredictor>(/*static_vsync_offset=*/zx::msec(13)));
  vrr_scheduler.Initialize(
      vsync_timing_,
      /*update_sessions=*/[](auto&, auto) {},
      /*on_cpu_work_done=*/[]() {},
      /*on_frame_presented=*/[](auto, auto) {},
      /*render_scheduled_frame=*/
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      },
      SchedulingMode::kVrr);

  // Launch frame 1 at TE tick 1 targeting TE tick 2 and leave it in flight.
  RunLoopUntil(zx::time(0) + kTeInterval);
  vsync_timing_->set_last_vsync_time(zx::time(0) + kTeInterval);
  vrr_scheduler.ScheduleUpdateForSession(zx::time(0), {kDeferredAsapSession, 1},
                                         /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + 2 * kTeInterval);

  // Co-latch a future ASAP present (`6 * kTeInterval`) via a normal predicted wakeup at
  // `6 * kTeInterval - 13ms` (~12.002ms) while frame 1 is still in flight (before it presents late
  // at `3 * kTeInterval` = 12.501ms), populating `deferred_render_->min_asap_requested_time`.
  RunLoopUntil(zx::time(0) + zx::msec(5));
  vrr_scheduler.ScheduleUpdateForSession(zx::time(0) + 6 * kTeInterval, {kDeferredAsapSession, 2},
                                         /*squashable=*/true, /*schedule_asap=*/true);
  vrr_scheduler.ScheduleUpdateForSession(zx::time(0) + 6 * kTeInterval, {kNormalSession, 1},
                                         /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopUntil(zx::time(0) + 6 * kTeInterval - zx::msec(13));
  ASSERT_EQ(rendered_targets.size(), 1u);

  // Queue an immediate ASAP request at `3 * kTeInterval` right before frame 1 presents late (so it
  // stays pending in `pending_present_requests_` with a stale `4 * kTeInterval` armed wakeup).
  RunLoopUntil(zx::time(0) + 3 * kTeInterval);
  vsync_timing_->set_last_vsync_time(zx::time(0) + 2 * kTeInterval);
  vrr_scheduler.ScheduleUpdateForSession(zx::time(0), {kPendingImmediateAsapSession, 1},
                                         /*squashable=*/true, /*schedule_asap=*/true);

  // Frame 1 presents 1 TE tick late at `3 * kTeInterval`, so `OnFramePresented()` cancels the
  // stale `4 * kTeInterval` wakeup. `HandleFramePresented()` must merge the pending immediate ASAP
  // request (`0`) with `deferred_render_->min_asap_requested_time` (`6 * kTeInterval`), keeping `0`
  // so frame 2 renders immediately at `3 * kTeInterval` targeting `5 * kTeInterval` rather than
  // arming a barrier at `5 * kTeInterval` (fallback `5 * kTeInterval + kTeInterval / 2`).
  vsync_timing_->set_last_vsync_time(zx::time(0) + 3 * kTeInterval);
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(11), zx::time(0) + 3 * kTeInterval);
  EXPECT_EQ(vrr_scheduler.next_wakeup(), zx::time(0) + 3 * kTeInterval);
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], zx::time(0) + 5 * kTeInterval);
}

TEST_F(FrameSchedulerTest, VrrFastTeGrid_SynchronousCallbackAndDroppedFrameClearInFlightTarget) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  bool sync_complete_next = true;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler =
      CreateConstantOffsetScheduler(vsync_timing_, [&](auto, zx::time, FramePresentedCallback cb) {
        if (sync_complete_next) {
          sync_complete_next = false;
          // Emulate a synthetic synchronous callback completing before `++frame_number_`.
          const zx::time now = Now();
          cb(Timestamps{.render_done_time = now, .actual_presentation_time = now});
        } else {
          pending_present_cb = std::move(cb);
        }
      });

  // Schedule a future frame targeting `12ms`, waking at `10ms` and completing synchronously at
  // `actual_presentation_time = 10ms < 12ms`. `in_flight_target_presentation_time_` must be
  // cleared so subsequent predictions are constrained by `10ms` (earliest `16ms`), not `12ms`
  // (`20ms`).
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(12), {kSessionId1, 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopUntil(zx::time(0) + zx::msec(10));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(8));
  {
    const auto infos = vrr_scheduler->GetFuturePresentationInfos(zx::msec(20));
    ASSERT_FALSE(infos.empty());
    EXPECT_EQ(infos[0].presentation_time, zx::time(0) + zx::msec(16));
  }

  // Schedule a second frame targeting `24ms` and drop it asynchronously (`kTimeDropped`).
  // `in_flight_target_presentation_time_` must be cleared so `GetFuturePresentationInfos()` is not
  // pinned to `24ms + 8ms = 32ms`.
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(24), {kSessionId2, 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopUntil(zx::time(0) + zx::msec(22));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(20));
  DeliverPresent(pending_present_cb, kTimeDropped, kTimeDropped);
  {
    const auto infos = vrr_scheduler->GetFuturePresentationInfos(zx::msec(20));
    ASSERT_FALSE(infos.empty());
    EXPECT_EQ(infos[0].presentation_time, zx::time(0) + zx::msec(24));
  }
}

TEST_F(FrameSchedulerTest, CollectUpdatesForThisFrameWithVerboseLogging) {
#ifdef NDEBUG
  GTEST_SKIP() << "Flatland verbose logging is compiled out in release builds.";
#else
  const auto prev_severity = fuchsia_logging::GetMinLogSeverity();
  fuchsia_logging::LogSettingsBuilder()
      .WithMinLogSeverity(fuchsia_logging::LogSeverity::Trace)
      .DisableInterestListener()
      .BuildAndInitialize();
  struct RestoreSeverity {
    fuchsia_logging::RawLogSeverity severity;
    ~RestoreSeverity() {
      fuchsia_logging::LogSettingsBuilder()
          .WithMinLogSeverity(severity)
          .DisableInterestListener()
          .BuildAndInitialize();
    }
  } restore{prev_severity};

  ASSERT_TRUE(utils::IsFlatlandVerboseLoggingEnabled());

  // Empty updates branch via ForceRenderFrame().
  scheduler_.ForceRenderFrame();
  test_loop().RunFor(zx::sec(1));
  ASSERT_TRUE(frame_presented_callback_.has_value());
  EXPECT_TRUE(last_sessions_to_update_.empty());
  FireFramePresentedCallback();

  // Non-empty updates branch via ScheduleUpdate().
  constexpr SessionId kSessionId = 1;
  ScheduleUpdate(kSessionId, Now());
  test_loop().RunFor(zx::sec(1));
  ASSERT_TRUE(frame_presented_callback_.has_value());
  EXPECT_EQ(last_sessions_to_update_.size(), 1u);
  FireFramePresentedCallback();
#endif
}

TEST_F(FrameSchedulerTest, ScheduleAsapFutureFixedRateUsesBarrierWithMidpointFallback) {
  constexpr SessionId kSessionId = 1;
  constexpr zx::duration kInterval = zx::msec(16);

  std::vector<zx::time> rendered_targets;
  std::vector<zx::time> render_times;
  auto fixed_scheduler =
      CreateConstantOffsetScheduler(vsync_timing_,
                                    [&](auto, zx::time presentation_time, FramePresentedCallback) {
                                      rendered_targets.push_back(presentation_time);
                                      render_times.push_back(Now());
                                    },
                                    {
                                        .vsync_interval = kInterval,
                                        .min_vsync_multiple = 1,
                                        .static_vsync_offset = zx::msec(4),
                                        .mode = SchedulingMode::kFixedRate,
                                    });

  // Even on 60Hz fixed-rate with a short 4ms predictor offset, future ASAP must NOT rely on
  // `FramePredictor` (which could under-predict a heavy frame); it arms a VSync-edge barrier at
  // `V_2 = 32ms` with a midpoint fallback at `V_3 - 8ms = 40ms`.
  RunLoopUntil(zx::time(0) + zx::msec(2));
  const zx::time future_target = zx::time(0) + kInterval * 3;
  fixed_scheduler->ScheduleUpdateForSession(future_target,
                                            {.session_id = kSessionId, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(fixed_scheduler->next_wakeup(), zx::time(0) + kInterval * 2);

  // Without a hardware edge at V_2, the midpoint fallback fires at `40ms`, preserving 8ms (`T/2`)
  // of render headroom.
  RunLoopUntil(future_target - (kInterval / 2) - zx::nsec(1));
  EXPECT_TRUE(rendered_targets.empty());
  RunLoopUntil(future_target - (kInterval / 2));
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(render_times[0], future_target - (kInterval / 2));
  EXPECT_EQ(rendered_targets[0], future_target);
}

TEST_F(FrameSchedulerTest, ScheduleAsapVsyncEdgeBarrierHandlesPositiveAndNegativeJitter) {
  constexpr SessionId kSessionId = 1;
  constexpr zx::duration kTeInterval = zx::msec(4);

  std::vector<zx::time> rendered_targets;
  std::vector<zx::time> render_times;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        render_times.push_back(Now());
        pending_present_cb = std::move(cb);
      },
      {
          .vsync_interval = kTeInterval,
          .min_vsync_multiple = 1,
          .static_vsync_offset = zx::msec(3),
          .mode = SchedulingMode::kVrr,
      });

  // Case 1: Positive VSync jitter (+1.5ms late V_2). A fixed +1ms margin would have woken early at
  // 9ms (before real V_2 at 9.5ms); the barrier waits until real V_2 arrives at 9.5ms and targets
  // `9.5ms + 4ms = 13.5ms`.
  RunLoopUntil(zx::time(0) + zx::msec(1));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(12),
                                          {.session_id = kSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  RunLoopUntil(zx::time(0) + zx::msec(9));
  EXPECT_TRUE(rendered_targets.empty());

  const zx::time late_v2 = zx::time(0) + zx::usec(9500);
  RunLoopUntil(late_v2);
  vsync_timing_->set_last_vsync_time(late_v2);
  vrr_scheduler->OnHardwareVsyncEdge(late_v2);
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(render_times[0], late_v2);
  EXPECT_EQ(rendered_targets[0], late_v2 + kTeInterval);

  // Present frame 1 on time at 13.5ms.
  const zx::time v3 = late_v2 + kTeInterval;
  RunLoopUntil(v3);
  vsync_timing_->set_last_vsync_time(v3);
  DeliverPresent(pending_present_cb, v3 - zx::msec(1), v3);

  // Case 2: Negative VSync jitter (-0.8ms early V_5). Barrier armed at V_5 = v3 + 8ms matches the
  // early edge at `v3 + 7.2ms`, waking immediately with extra headroom and preserving target V_6.
  const zx::time target_v6 = v3 + zx::msec(12);
  vrr_scheduler->ScheduleUpdateForSession(target_v6, {.session_id = kSessionId, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), v3 + zx::msec(8));

  const zx::time early_v5 = v3 + zx::usec(7200);
  RunLoopUntil(early_v5);
  vsync_timing_->set_last_vsync_time(early_v5);
  vrr_scheduler->OnHardwareVsyncEdge(early_v5);
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(render_times[1], early_v5);
  EXPECT_EQ(rendered_targets[1], target_v6);
}

TEST_F(FrameSchedulerTest, ScheduleAsapVsyncEdgeBarrierFallbackAndPreemption) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;
  constexpr zx::duration kTeInterval = zx::msec(4);

  std::vector<zx::time> rendered_targets;
  std::vector<zx::time> render_times;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        render_times.push_back(Now());
        pending_present_cb = std::move(cb);
      },
      {
          .vsync_interval = kTeInterval,
          .min_vsync_multiple = 1,
          .static_vsync_offset = zx::msec(3),
          .mode = SchedulingMode::kVrr,
      });

  // Subcase 1: Preemption by an immediate ASAP request clears the barrier and renders immediately.
  RunLoopUntil(zx::time(0) + zx::msec(1));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kSessionId1, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(12));

  vrr_scheduler->ScheduleUpdateForSession(zx::time(0), {.session_id = kSessionId2, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(1));
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(render_times[0], zx::time(0) + zx::msec(1));
  EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(4));

  // Complete frame 1 -> pending future request for session 1 re-arms the barrier at 12ms.
  RunLoopUntil(zx::time(0) + zx::msec(4));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(3), zx::time(0) + zx::msec(4));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(12));

  // Subcase 2: If no hardware edge arrives (e.g., dark display), midpoint fallback fires at 14ms
  // (`16ms - 2ms`), preserving 2ms (`T/2`) of render headroom.
  RunLoopUntil(zx::time(0) + zx::msec(14) - zx::nsec(1));
  EXPECT_EQ(rendered_targets.size(), 1u);
  RunLoopUntil(zx::time(0) + zx::msec(14));
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(render_times[1], zx::time(0) + zx::msec(14));
  EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(16));
}

TEST_F(FrameSchedulerTest, OnHardwareVsyncEdgeGuardsMatchBoundaryAndLaggedDelivery) {
  constexpr SessionId kSessionId = 1;
  constexpr zx::duration kTeInterval = zx::msec(4);

  // Guard 1: Uninitialized scheduler ignores `OnHardwareVsyncEdge()`.
  {
    DefaultFrameScheduler uninitialized(
        std::make_unique<ConstantFramePredictor>(/*static_vsync_offset=*/zx::msec(2)));
    uninitialized.OnHardwareVsyncEdge(zx::time(0) + zx::msec(4));
    EXPECT_FALSE(uninitialized.next_wakeup().has_value());
  }

  std::vector<zx::time> rendered_targets;
  std::vector<zx::time> render_times;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        render_times.push_back(Now());
        pending_present_cb = std::move(cb);
      },
      {
          .vsync_interval = kTeInterval,
          .min_vsync_multiple = 1,
          .static_vsync_offset = zx::msec(2),
          .mode = SchedulingMode::kVrr,
      });

  // Guard 2: Idle scheduler ignores `OnHardwareVsyncEdge()`.
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(4));
  RunLoopUntilIdle();
  EXPECT_TRUE(rendered_targets.empty());

  // Guard 3: Pending predicted (non-barrier) wakeup ignores `OnHardwareVsyncEdge()`.
  RunLoopUntil(zx::time(0) + zx::msec(1));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(12),
                                          {.session_id = kSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(10));
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(8));
  RunLoopUntilIdle();
  EXPECT_TRUE(rendered_targets.empty());
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(10));
  RunLoopUntil(zx::time(0) + zx::msec(10));
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(12));
  RunLoopUntil(zx::time(0) + zx::msec(12));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(12));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(11), zx::time(0) + zx::msec(12));

  // Match boundary: barrier at `20ms` (target `24ms`, `match_threshold = 18ms`).
  // `18ms - 1ns` does NOT release; exact `18ms` releases immediately.
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(24),
                                          {.session_id = kSessionId, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(20));

  RunLoopUntil(zx::time(0) + zx::msec(18) - zx::nsec(1));
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(18) - zx::nsec(1));
  RunLoopUntilIdle();
  EXPECT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(20));

  RunLoopUntil(zx::time(0) + zx::msec(18));
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(18));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(18));
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(render_times[1], zx::time(0) + zx::msec(18));
  EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(24));

  RunLoopUntil(zx::time(0) + zx::msec(24));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(24));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(23), zx::time(0) + zx::msec(24));

  // Lagged delivery (`Now() > edge_time`): barrier at `32ms` (target `36ms`, fallback `34ms`).
  // Hardware edge at `32ms` is delivered late at `Now() = 33ms`. Promotion sets `next_wakeup()` to
  // `33ms` and clears the barrier so a second `OnHardwareVsyncEdge()` before `RunLoopUntilIdle()`
  // is ignored.
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(36),
                                          {.session_id = kSessionId, .present_id = 3},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(32));

  RunLoopUntil(zx::time(0) + zx::msec(33));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(32));
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(32));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(33));
  // Duplicate/subsequent edge while promoted task is pending must be ignored.
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::usec(33500));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(33));
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 3u);
  EXPECT_EQ(render_times[2], zx::time(0) + zx::msec(33));
  EXPECT_EQ(rendered_targets[2], zx::time(0) + zx::msec(36));

  // Direct `ResolveHardwareVsyncEdge()` checks: empty barrier returns `std::nullopt`, `now >
  // target` clamps wakeup to `target`, and near-zero barrier subtractions clamp cleanly at
  // `zx::time(0)` without underflow.
  {
    const ScheduledFrameTimes no_barrier{
        .wakeup_time = zx::time(0) + zx::msec(34),
        .target_presentation_time = zx::time(0) + zx::msec(36),
        .vsync_edge_barrier = std::nullopt,
    };
    EXPECT_FALSE(FrameSchedulingPolicy::ResolveHardwareVsyncEdge(
                     no_barrier, /*edge_time=*/zx::time(0) + zx::msec(32),
                     /*now=*/zx::time(0) + zx::msec(32), kTeInterval)
                     .has_value());
  }
  {
    const ScheduledFrameTimes pending{
        .wakeup_time = zx::time(0) + zx::msec(34),
        .target_presentation_time = zx::time(0) + zx::msec(36),
        .vsync_edge_barrier = VsyncEdgeBarrier{.edge_time = zx::time(0) + zx::msec(32)},
    };
    const auto resolved = FrameSchedulingPolicy::ResolveHardwareVsyncEdge(
        pending, /*edge_time=*/zx::time(0) + zx::msec(32), /*now=*/zx::time(0) + zx::msec(40),
        kTeInterval);
    ASSERT_TRUE(resolved.has_value());
    EXPECT_FALSE(resolved->vsync_edge_barrier.has_value());
    EXPECT_EQ(resolved->target_presentation_time, zx::time(0) + zx::msec(36));
    EXPECT_EQ(resolved->wakeup_time, zx::time(0) + zx::msec(36));
  }
  {
    const ScheduledFrameTimes near_zero{
        .wakeup_time = zx::time(0) + zx::msec(2),
        .target_presentation_time = zx::time(0) + zx::msec(4),
        .vsync_edge_barrier = VsyncEdgeBarrier{.edge_time = zx::time(0) + zx::msec(1)},
    };
    EXPECT_FALSE(FrameSchedulingPolicy::ResolveHardwareVsyncEdge(
                     near_zero, /*edge_time=*/zx::time(-1), /*now=*/zx::time(0), kTeInterval)
                     .has_value());
    const auto resolved = FrameSchedulingPolicy::ResolveHardwareVsyncEdge(
        near_zero, /*edge_time=*/zx::time(0), /*now=*/zx::time(0) + zx::msec(1), kTeInterval);
    ASSERT_TRUE(resolved.has_value());
    EXPECT_EQ(resolved->target_presentation_time, zx::time(0) + zx::msec(4));
    EXPECT_EQ(resolved->wakeup_time, zx::time(0) + zx::msec(1));
  }
}

TEST_F(FrameSchedulerTest, ScheduleAsapVsyncEdgeBarrierPastEdgePreemptionAndRetention) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;
  constexpr zx::duration kTeInterval = zx::msec(4);

  std::vector<zx::time> rendered_targets;
  std::vector<zx::time> render_times;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        render_times.push_back(Now());
        pending_present_cb = std::move(cb);
      },
      {
          .vsync_interval = kTeInterval,
          .min_vsync_multiple = 1,
          .static_vsync_offset = zx::msec(2),
          .mode = SchedulingMode::kVrr,
      });

  // Retention across `[preceding_vsync, fallback_wakeup)`:
  // Arm barrier at `8ms` (target `12ms`, fallback `10ms`). While the hardware edge at `8ms` is
  // delayed (`last_vsync_time = 4ms`), unrelated future requests at `Now() == 8ms` and `Now() ==
  // 9ms` must keep the barrier armed rather than waking early.
  RunLoopUntil(zx::time(0) + zx::msec(4));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(12),
                                          {.session_id = kSessionId1, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  RunLoopUntil(zx::time(0) + zx::msec(8));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(24),
                                          {.session_id = kSessionId2, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));
  RunLoopUntilIdle();
  EXPECT_TRUE(rendered_targets.empty());

  RunLoopUntil(zx::time(0) + zx::msec(9));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(28),
                                          {.session_id = kSessionId2, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));
  RunLoopUntilIdle();
  EXPECT_TRUE(rendered_targets.empty());

  // Late hardware edge at `9.5ms` wakes immediately targeting `13.5ms`.
  const zx::time late_v2 = zx::time(0) + zx::usec(9500);
  RunLoopUntil(late_v2);
  vsync_timing_->set_last_vsync_time(late_v2);
  vrr_scheduler->OnHardwareVsyncEdge(late_v2);
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(render_times[0], late_v2);
  EXPECT_EQ(rendered_targets[0], late_v2 + kTeInterval);

  // Start a fresh scheduler for past-edge arrival and preemption checks so session 2's earlier
  // future presents do not interfere.
  const zx::time base_vsync = zx::time(0) + zx::msec(32);
  RunLoopUntil(base_vsync);
  rendered_targets.clear();
  render_times.clear();
  pending_present_cb.reset();
  vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        render_times.push_back(Now());
        pending_present_cb = std::move(cb);
      },
      {
          .vsync_interval = kTeInterval,
          .min_vsync_multiple = 1,
          .last_vsync_time = base_vsync,
          .static_vsync_offset = zx::msec(2),
          .mode = SchedulingMode::kVrr,
      });
  // Brand-new future ASAP request arriving at `base + 5ms` (`Now()` inside `[preceding_vsync,
  // fallback_wakeup)` for target `base + 8ms`, `preceding_vsync = base + 4ms`, `fallback = base +
  // 6ms`, `last_vsync_time = base`) must still arm a barrier rather than waking immediately.
  RunLoopUntil(base_vsync + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(base_vsync + zx::msec(8),
                                          {.session_id = kSessionId1, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), base_vsync + zx::msec(4));
  RunLoopUntilIdle();
  EXPECT_TRUE(rendered_targets.empty());

  // A future predicted request (`wakeup_time = base + 14ms > now`) arriving while the barrier is
  // overdue must leave the barrier armed.
  vrr_scheduler->ScheduleUpdateForSession(base_vsync + zx::msec(16),
                                          {.session_id = kSessionId2, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), base_vsync + zx::msec(4));
  RunLoopUntilIdle();
  EXPECT_TRUE(rendered_targets.empty());

  // Past-edge preemption Case A: `ForceRenderFrame()` arriving while `Now()` is in
  // `(barrier, fallback_wakeup)` must preempt the overdue barrier immediately.
  vrr_scheduler->ForceRenderFrame();
  EXPECT_EQ(vrr_scheduler->next_wakeup(), base_vsync + zx::msec(5));
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(render_times.back(), base_vsync + zx::msec(5));

  const zx::time base2 = base_vsync + zx::msec(8);
  RunLoopUntil(base2);
  vsync_timing_->set_last_vsync_time(base2);
  DeliverPresent(pending_present_cb, base2 - zx::msec(1), base2);
  // Drain session 2's future present (`base + 16ms`) before the next subcase.
  RunLoopUntil(base_vsync + zx::msec(14));
  ASSERT_EQ(rendered_targets.size(), 2u);
  const zx::time base2_ready = base_vsync + zx::msec(16);
  RunLoopUntil(base2_ready);
  vsync_timing_->set_last_vsync_time(base2_ready);
  DeliverPresent(pending_present_cb, base2_ready - zx::msec(1), base2_ready);

  // Past-edge preemption Case B: Immediate `Present(0, asap=true)` inside `(barrier, fallback)`
  // preempts the overdue barrier immediately.
  vrr_scheduler->ScheduleUpdateForSession(base2_ready + zx::msec(8),
                                          {.session_id = kSessionId1, .present_id = 3},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), base2_ready + zx::msec(4));
  RunLoopUntil(base2_ready + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0), {.session_id = kSessionId2, .present_id = 3},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), base2_ready + zx::msec(5));
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 3u);
  EXPECT_EQ(render_times.back(), base2_ready + zx::msec(5));

  const zx::time base3 = base2_ready + zx::msec(8);
  RunLoopUntil(base3);
  vsync_timing_->set_last_vsync_time(base3);
  DeliverPresent(pending_present_cb, base3 - zx::msec(1), base3);

  // Past-edge preemption Case C: Even if `vsync_interval` grows so the immediate candidate's target
  // exceeds the overdue barrier's target (`next.target > current.target`), `ForceRenderFrame()`
  // inside `(barrier, fallback)` still preempts immediately.
  vrr_scheduler->ScheduleUpdateForSession(base3 + zx::msec(8),
                                          {.session_id = kSessionId1, .present_id = 4},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), base3 + zx::msec(4));
  RunLoopUntil(base3 + zx::msec(5));
  vsync_timing_->set_vsync_interval(zx::msec(10));
  vrr_scheduler->ForceRenderFrame();
  EXPECT_EQ(vrr_scheduler->next_wakeup(), base3 + zx::msec(5));
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 4u);
  EXPECT_EQ(render_times.back(), base3 + zx::msec(5));
  EXPECT_EQ(rendered_targets.back(), base3 + zx::msec(10));

  // Reverse-order asymmetry (AI A4) + FixedRate past-edge retention & brand-new arrival (AI B6):
  // 1) On `SchedulingMode::kFixedRate`, a brand-new future ASAP request at `base4 + 5ms` targeting
  //    `base4 + 8ms` (and an unrelated future request while overdue) keeps the barrier armed at
  //    `base4 + 4ms` with no immediate render.
  // 2) Calling `ForceRenderFrame()` at `base5 + 5ms` followed by a future ASAP request targeting
  //    `base5 + 8ms` before `RunLoopUntilIdle()` must NOT replace the due-now wakeup with the
  //    overdue barrier.
  {
    const zx::time base4 = base3 + zx::msec(16);
    RunLoopUntil(base4);
    std::vector<zx::time> fixed_targets;
    std::vector<zx::time> fixed_times;
    auto fixed_scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          fixed_targets.push_back(presentation_time);
          fixed_times.push_back(Now());
        },
        {
            .vsync_interval = kTeInterval,
            .min_vsync_multiple = 1,
            .last_vsync_time = base4,
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kFixedRate,
        });

    RunLoopUntil(base4 + zx::msec(5));
    fixed_scheduler->ScheduleUpdateForSession(base4 + zx::msec(8),
                                              {.session_id = kSessionId1, .present_id = 1},
                                              /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(fixed_scheduler->next_wakeup(), base4 + zx::msec(4));
    fixed_scheduler->ScheduleUpdateForSession(base4 + zx::msec(20),
                                              {.session_id = kSessionId2, .present_id = 1},
                                              /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(fixed_scheduler->next_wakeup(), base4 + zx::msec(4));
    RunLoopUntilIdle();
    EXPECT_TRUE(fixed_targets.empty());
  }
  {
    const zx::time base5 = base3 + zx::msec(24);
    RunLoopUntil(base5);
    std::vector<zx::time> reverse_targets;
    std::vector<zx::time> reverse_times;
    auto reverse_scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          reverse_targets.push_back(presentation_time);
          reverse_times.push_back(Now());
        },
        {
            .vsync_interval = kTeInterval,
            .min_vsync_multiple = 1,
            .last_vsync_time = base5,
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kVrr,
        });

    RunLoopUntil(base5 + zx::msec(5));
    reverse_scheduler->ForceRenderFrame();
    EXPECT_EQ(reverse_scheduler->next_wakeup(), base5 + zx::msec(5));
    reverse_scheduler->ScheduleUpdateForSession(base5 + zx::msec(8),
                                                {.session_id = kSessionId1, .present_id = 1},
                                                /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(reverse_scheduler->next_wakeup(), base5 + zx::msec(5));
    RunLoopUntilIdle();
    ASSERT_EQ(reverse_targets.size(), 1u);
    EXPECT_EQ(reverse_times[0], base5 + zx::msec(5));
  }
}

TEST_F(FrameSchedulerTest, ScheduleAsapBarrierAndPredictedArbitrationAndFallbackTightening) {
  constexpr SessionId kAsapSessionId = 1;
  constexpr SessionId kPredictedSessionId = 2;
  constexpr zx::duration kInterval = zx::msec(16);

  // Subcase 1: Predicted latch lies in `(preceding_vsync, fallback_wakeup)`.
  // `target = base + 48ms`, ASAP barrier = `base + 32ms` (midpoint fallback `base + 40ms`),
  // predicted latch = `base + 38ms` (10ms offset). Test both arrival orders and both
  // fallback-without-edge and early-hardware-edge outcomes.
  for (const bool asap_first : {true, false}) {
    for (const bool deliver_edge : {false, true}) {
      SCOPED_TRACE(std::string(asap_first ? "asap_first_" : "predicted_first_") +
                   (deliver_edge ? "with_edge" : "fallback"));
      const zx::time base = Now();
      std::vector<zx::time> rendered_targets;
      std::vector<zx::time> render_times;
      auto scheduler = CreateConstantOffsetScheduler(
          vsync_timing_,
          [&](auto, zx::time presentation_time, FramePresentedCallback) {
            rendered_targets.push_back(presentation_time);
            render_times.push_back(Now());
          },
          {
              .vsync_interval = kInterval,
              .min_vsync_multiple = 1,
              .last_vsync_time = base,
              .static_vsync_offset = zx::msec(10),
              .mode = SchedulingMode::kFixedRate,
          });

      RunLoopUntil(base + zx::msec(2));
      const zx::time target = base + kInterval * 3;
      if (asap_first) {
        scheduler->ScheduleUpdateForSession(target, {.session_id = kAsapSessionId, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/true);
        scheduler->ScheduleUpdateForSession(
            target, {.session_id = kPredictedSessionId, .present_id = 1}, /*squashable=*/true,
            /*schedule_asap=*/false);
      } else {
        scheduler->ScheduleUpdateForSession(
            target, {.session_id = kPredictedSessionId, .present_id = 1}, /*squashable=*/true,
            /*schedule_asap=*/false);
        scheduler->ScheduleUpdateForSession(target, {.session_id = kAsapSessionId, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/true);
      }

      // Barrier wins `effective_wakeup_time()` (`base + 32ms < base + 38ms`).
      EXPECT_EQ(scheduler->next_wakeup(), base + kInterval * 2);

      if (deliver_edge) {
        RunLoopUntil(base + kInterval * 2);
        EXPECT_TRUE(rendered_targets.empty());
        scheduler->OnHardwareVsyncEdge(base + kInterval * 2);
        RunLoopUntilIdle();
        ASSERT_EQ(rendered_targets.size(), 1u);
        EXPECT_EQ(render_times[0], base + kInterval * 2);
        EXPECT_EQ(rendered_targets[0], target);
      } else {
        // Without a hardware edge, fallback is tightened to the predicted session's `base + 38ms`
        // latch rather than the default `base + 40ms` midpoint.
        RunLoopUntil(target - zx::msec(10) - zx::nsec(1));
        EXPECT_TRUE(rendered_targets.empty());
        RunLoopUntil(target - zx::msec(10));
        ASSERT_EQ(rendered_targets.size(), 1u);
        EXPECT_EQ(render_times[0], target - zx::msec(10));
        EXPECT_EQ(rendered_targets[0], target);
      }
      RunLoopUntil(target);
    }
  }

  // Subcase 2: Tie-breaking when predicted latch equals ASAP barrier for the same target
  // (`target = base + 32ms`, ASAP barrier = `base + 16ms`, predicted latch = `base + 16ms`).
  // The deterministic predicted timer wins the tie and wakes at `base + 16ms` without requiring
  // `OnHardwareVsyncEdge()`.
  for (const bool asap_first : {true, false}) {
    SCOPED_TRACE(asap_first ? "tie_asap_first" : "tie_predicted_first");
    const zx::time base = Now();
    std::vector<zx::time> rendered_targets;
    std::vector<zx::time> render_times;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          rendered_targets.push_back(presentation_time);
          render_times.push_back(Now());
        },
        {
            .vsync_interval = kInterval,
            .min_vsync_multiple = 1,
            .last_vsync_time = base,
            .static_vsync_offset = kInterval,
            .mode = SchedulingMode::kFixedRate,
        });

    RunLoopUntil(base + zx::msec(2));
    const zx::time target = base + kInterval * 2;
    if (asap_first) {
      scheduler->ScheduleUpdateForSession(target, {.session_id = kAsapSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
      scheduler->ScheduleUpdateForSession(
          target, {.session_id = kPredictedSessionId, .present_id = 1}, /*squashable=*/true,
          /*schedule_asap=*/false);
    } else {
      scheduler->ScheduleUpdateForSession(
          target, {.session_id = kPredictedSessionId, .present_id = 1}, /*squashable=*/true,
          /*schedule_asap=*/false);
      scheduler->ScheduleUpdateForSession(target, {.session_id = kAsapSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
    }

    EXPECT_EQ(scheduler->next_wakeup(), base + kInterval);
    // An early hardware edge inside the barrier match window (`base + 10ms >= base + 8ms`) must
    // NOT wake early, proving the deterministic predicted timer won the tie with no barrier armed.
    RunLoopUntil(base + zx::msec(10));
    vsync_timing_->set_last_vsync_time(base + zx::msec(10));
    scheduler->OnHardwareVsyncEdge(base + zx::msec(10));
    RunLoopUntilIdle();
    EXPECT_TRUE(rendered_targets.empty());
    EXPECT_EQ(scheduler->next_wakeup(), base + kInterval);

    RunLoopUntil(base + kInterval - zx::nsec(1));
    EXPECT_TRUE(rendered_targets.empty());
    RunLoopUntil(base + kInterval);
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(render_times[0], base + kInterval);
    EXPECT_EQ(rendered_targets[0], target);
    RunLoopUntil(target);
  }

  // Subcase 3 (AI B8): A predicted candidate with `wakeup_time` AFTER the midpoint fallback must
  // NOT widen the fallback (tested in both arrival orders, both same-target `44ms > 40ms` and
  // later-target `54ms > 40ms`).
  for (const bool asap_first : {true, false}) {
    for (const bool later_predicted_target : {false, true}) {
      SCOPED_TRACE(std::string(asap_first ? "no_widen_asap_first_" : "no_widen_predicted_first_") +
                   (later_predicted_target ? "later_target" : "same_target"));
      const zx::time base = Now();
      std::vector<zx::time> rendered_targets;
      std::vector<zx::time> render_times;
      auto scheduler = CreateConstantOffsetScheduler(
          vsync_timing_,
          [&](auto, zx::time presentation_time, FramePresentedCallback) {
            rendered_targets.push_back(presentation_time);
            render_times.push_back(Now());
          },
          {
              .vsync_interval = kInterval,
              .min_vsync_multiple = 1,
              .last_vsync_time = base,
              .static_vsync_offset = later_predicted_target ? zx::msec(10) : zx::msec(4),
              .mode = SchedulingMode::kFixedRate,
          });

      RunLoopUntil(base + zx::msec(2));
      const zx::time asap_target = base + kInterval * 3;  // base + 48ms (fallback base + 40ms)
      const zx::time predicted_target =
          later_predicted_target ? (base + kInterval * 4) : asap_target;
      if (asap_first) {
        scheduler->ScheduleUpdateForSession(
            asap_target, {.session_id = kAsapSessionId, .present_id = 1}, /*squashable=*/true,
            /*schedule_asap=*/true);
        scheduler->ScheduleUpdateForSession(predicted_target,
                                            {.session_id = kPredictedSessionId, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/false);
      } else {
        scheduler->ScheduleUpdateForSession(predicted_target,
                                            {.session_id = kPredictedSessionId, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/false);
        scheduler->ScheduleUpdateForSession(
            asap_target, {.session_id = kAsapSessionId, .present_id = 1}, /*squashable=*/true,
            /*schedule_asap=*/true);
      }

      EXPECT_EQ(scheduler->next_wakeup(), base + kInterval * 2);
      const zx::time expected_fallback = asap_target - (kInterval / 2);  // base + 40ms
      RunLoopUntil(expected_fallback - zx::nsec(1));
      EXPECT_TRUE(rendered_targets.empty());
      RunLoopUntil(expected_fallback);
      ASSERT_EQ(rendered_targets.size(), 1u);
      EXPECT_EQ(render_times[0], expected_fallback);
      EXPECT_EQ(rendered_targets[0], asap_target);
      RunLoopUntil(predicted_target);
    }
  }

  // Subcase 4 (AI A5): When a barrier preempts a pending non-ASAP `deferred_render_` wakeup
  // (already erased from `pending_present_requests_`), `RequestFrame()` must preserve the earlier
  // `current.wakeup_time` (`base + 38ms`) as the barrier's fallback rather than widening it back
  // to the `base + 40ms` midpoint.
  {
    const zx::time base = Now();
    std::vector<zx::time> rendered_targets;
    std::vector<zx::time> render_times;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          render_times.push_back(Now());
          pending_present_cb = std::move(cb);
        },
        {
            .vsync_interval = kInterval,
            .min_vsync_multiple = 1,
            .last_vsync_time = base,
            .static_vsync_offset = zx::msec(10),
            .mode = SchedulingMode::kFixedRate,
        });

    // Launch Frame 1 targeting `base + 16ms` (wakes at `base + 6ms`) and leave it in flight.
    RunLoopUntil(base + zx::msec(2));
    scheduler->ScheduleUpdateForSession(
        base + kInterval, {.session_id = kPredictedSessionId, .present_id = 1}, /*squashable=*/true,
        /*schedule_asap=*/false);
    RunLoopUntil(base + zx::msec(6));
    ASSERT_EQ(rendered_targets.size(), 1u);

    // Schedule a second predicted present for `base + 32ms` -> wakes at `base + 22ms` while Frame
    // 1 is still in flight, creating a non-ASAP `deferred_render_` (and erasing it from
    // `pending_present_requests_`).
    scheduler->ScheduleUpdateForSession(base + kInterval * 2,
                                        {.session_id = kPredictedSessionId, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/false);
    RunLoopUntil(base + zx::msec(22));
    ASSERT_EQ(rendered_targets.size(), 1u);

    // Frame 1 presents late at `base + 23ms` -> `HandleFramePresented()` schedules the deferred
    // non-ASAP render at `base + 38ms` targeting `base + 48ms`.
    RunLoopUntil(base + zx::msec(23));
    vsync_timing_->set_last_vsync_time(base + kInterval);
    DeliverPresent(pending_present_cb, base + zx::msec(22), base + zx::msec(23));
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(38));

    // At `base + 24ms`, a future ASAP present targeting `base + 48ms` arms barrier `base + 32ms`
    // (default fallback `base + 40ms`) and preempts `38ms`, but must retain `base + 38ms` as the
    // fallback timer.
    RunLoopUntil(base + zx::msec(24));
    scheduler->ScheduleUpdateForSession(base + kInterval * 3,
                                        {.session_id = kAsapSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + kInterval * 2);

    RunLoopUntil(base + zx::msec(38) - zx::nsec(1));
    EXPECT_EQ(rendered_targets.size(), 1u);
    RunLoopUntil(base + zx::msec(38));
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(render_times[1], base + zx::msec(38));
    EXPECT_EQ(rendered_targets[1], base + kInterval * 3);
  }
}

TEST_F(FrameSchedulerTest, ScheduleAsapImmediateReturnConditionsAndMultiPeriodGap) {
  constexpr SessionId kSessionId = 1;

  // Case 1 (AI B7): `requested <= now` with `requested > unadvanced_earliest_target`
  // (`last_vsync_time = 0`, `vsync_interval = 4ms`, `now = 5ms`, `requested = 5ms`) wakes
  // immediately at `now` with no barrier.
  {
    std::vector<zx::time> rendered_targets;
    std::vector<zx::time> render_times;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          rendered_targets.push_back(presentation_time);
          render_times.push_back(Now());
        },
        {
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 1,
            .last_vsync_time = zx::time(0),
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kFixedRate,
        });

    RunLoopUntil(zx::time(0) + zx::msec(5));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(5),
                                        {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), zx::time(0) + zx::msec(5));
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(render_times[0], zx::time(0) + zx::msec(5));
    EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(8));
  }

  // Case 2 (AI B7): `requested <= unadvanced_earliest_target` with `requested > now` on VRR
  // `min_vsync_multiple = 2` (`last_vsync = 24ms`, `last_present = 24ms`, `now = 25ms`,
  // `requested = 32ms`) wakes immediately at `25ms` with no barrier.
  {
    const zx::time base = zx::time(0) + zx::msec(24);
    RunLoopUntil(base);
    std::vector<zx::time> rendered_targets;
    std::vector<zx::time> render_times;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          render_times.push_back(Now());
          pending_present_cb = std::move(cb);
        },
        {
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 2,
            .last_vsync_time = base - zx::msec(4),
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kVrr,
        });

    // Establish `last_actual_presentation_time_ = 24ms`.
    scheduler->ScheduleUpdateForSession(zx::time(0), {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);
    vsync_timing_->set_last_vsync_time(base);
    DeliverPresent(pending_present_cb, base - zx::msec(1), base);

    RunLoopUntil(base + zx::msec(1));
    scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                        {.session_id = kSessionId, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(1));
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(render_times[1], base + zx::msec(1));
    EXPECT_EQ(rendered_targets[1], base + zx::msec(8));
  }

  // Case 3 (AI B7): `now == fallback_wakeup - 1ns` arms a barrier (`base + 4ms`), whereas
  // `now == fallback_wakeup` (`base + 6ms`) wakes immediately with no barrier and ignores
  // `OnHardwareVsyncEdge()`.
  {
    const zx::time base = zx::time(0) + zx::msec(40);
    RunLoopUntil(base);
    std::vector<zx::time> rendered_targets;
    std::vector<zx::time> render_times;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          rendered_targets.push_back(presentation_time);
          render_times.push_back(Now());
        },
        {
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 1,
            .last_vsync_time = base,
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kFixedRate,
        });

    RunLoopUntil(base + zx::msec(6) - zx::nsec(1));
    scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                        {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(4));
    RunLoopUntilIdle();
    EXPECT_TRUE(rendered_targets.empty());
  }
  {
    const zx::time base = zx::time(0) + zx::msec(56);
    RunLoopUntil(base);
    std::vector<zx::time> rendered_targets;
    std::vector<zx::time> render_times;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          rendered_targets.push_back(presentation_time);
          render_times.push_back(Now());
        },
        {
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 1,
            .last_vsync_time = base,
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kFixedRate,
        });

    RunLoopUntil(base + zx::msec(6));
    scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                        {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(6));
    // No barrier is armed, so a late `OnHardwareVsyncEdge()` does not extend the target.
    scheduler->OnHardwareVsyncEdge(base + zx::msec(6));
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(render_times[0], base + zx::msec(6));
    EXPECT_EQ(rendered_targets[0], base + zx::msec(8));
  }

  // Case 4 (AI A6): Multi-period VSync gap (`last_vsync_time = base`, `vsync_interval = 16ms`,
  // `now = base + 498ms`): `requested = base + 512ms` (`<= earliest_target`) wakes immediately at
  // `base + 498ms` with no barrier, while `requested = base + 528ms` (`> earliest_target`) still
  // arms a barrier at `base + 512ms`.
  {
    const zx::time base = zx::time(0) + zx::msec(80);
    RunLoopUntil(base);
    std::vector<zx::time> rendered_targets;
    std::vector<zx::time> render_times;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          render_times.push_back(Now());
          pending_present_cb = std::move(cb);
        },
        {
            .vsync_interval = zx::msec(16),
            .min_vsync_multiple = 1,
            .last_vsync_time = base,
            .static_vsync_offset = zx::msec(4),
            .mode = SchedulingMode::kFixedRate,
        });

    RunLoopUntil(base + zx::msec(498));
    scheduler->ScheduleUpdateForSession(base + zx::msec(512),
                                        {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(498));
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(render_times[0], base + zx::msec(498));
    EXPECT_EQ(rendered_targets[0], base + zx::msec(512));

    // Complete frame 1 so `base + 528ms` can arm a barrier at `base + 512ms`.
    DeliverPresent(pending_present_cb, base + zx::msec(498), base + zx::msec(498));
    scheduler->ScheduleUpdateForSession(base + zx::msec(528),
                                        {.session_id = kSessionId, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(512));
    RunLoopUntilIdle();
    EXPECT_EQ(rendered_targets.size(), 1u);
  }
}

TEST_F(FrameSchedulerTest, VrrFastTeGridAsapWhileInFlightPacesWakeupUntilPresentation) {
  constexpr SessionId kSessionId = 1;

  uint64_t update_sessions_calls = 0;
  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      },
      {.update_fn = [&](const auto&, auto) { ++update_sessions_calls; }});

  // Render Frame 1 targeting 8ms and leave it in flight.
  RunLoopUntil(zx::time(0) + zx::msec(4));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                          {.session_id = kSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntil(zx::time(0) + zx::msec(4));
  ASSERT_EQ(update_sessions_calls, 1u);
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(8));

  // At 5ms (while Frame 1 targeting 8ms is still in flight), Frame 2 arrives targeting 16ms
  // (`earliest_allowed_vsync_time == 16ms`). It must arm a VSync-edge barrier at `in_flight` (8ms)
  // rather than waking immediately at 5ms and prematurely latching/dropping.
  RunLoopUntil(zx::time(0) + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kSessionId, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));
  RunLoopUntil(zx::time(0) + zx::msec(7));
  EXPECT_EQ(update_sessions_calls, 1u);
  EXPECT_EQ(rendered_targets.size(), 1u);

  // When Frame 1 presents on time at 8ms, `HandleFramePresented()` clears the in-flight target and
  // promotes Frame 2's wakeup to `now` (8ms), latching and rendering once with full render
  // headroom.
  RunLoopUntil(zx::time(0) + zx::msec(8));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(8));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(6), zx::time(0) + zx::msec(8));
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(8));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));
  RunLoopUntil(zx::time(0) + zx::msec(8));
  EXPECT_EQ(update_sessions_calls, 2u);
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(16));

  // Frame 3 arrives at 13ms targeting 24ms while Frame 2 (16ms) is in flight -> barrier at 16ms.
  // If Frame 2 misses 16ms, `OnHardwareVsyncEdge(16ms)` wakes Frame 3 at 16ms to latch into
  // `deferred_render_`, and when Frame 2 presents late at 20ms, Frame 3 resumes immediately at
  // 20ms targeting 28ms (`20ms + 8ms`).
  RunLoopUntil(zx::time(0) + zx::msec(13));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(24),
                                          {.session_id = kSessionId, .present_id = 3},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(16));
  RunLoopUntil(zx::time(0) + zx::msec(16));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(16));
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(16));
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_calls, 3u);
  EXPECT_EQ(rendered_targets.size(), 2u);

  RunLoopUntil(zx::time(0) + zx::msec(20));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(20));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(18), zx::time(0) + zx::msec(20));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(20));
  RunLoopUntil(zx::time(0) + zx::msec(20));
  ASSERT_EQ(rendered_targets.size(), 3u);
  EXPECT_EQ(rendered_targets[2], zx::time(0) + zx::msec(28));

  // Boundary: `now > in_flight` (Frame 3 targets 28ms, now is 30ms < 36ms) wakes immediately at
  // `now` (30ms), latches into `deferred_render_`, and renders Frame 4 targeting 36ms once Frame 3
  // presents.
  RunLoopUntil(zx::time(0) + zx::msec(30));
  const uint64_t calls_before_frame4 = update_sessions_calls;
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(36),
                                          {.session_id = kSessionId, .present_id = 4},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(30));
  RunLoopUntil(zx::time(0) + zx::msec(30));
  EXPECT_EQ(update_sessions_calls, calls_before_frame4 + 1);
  EXPECT_EQ(rendered_targets.size(), 3u);
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(29), zx::time(0) + zx::msec(30));
  RunLoopUntil(zx::time(0) + zx::msec(30));
  ASSERT_EQ(rendered_targets.size(), 4u);
  EXPECT_EQ(rendered_targets[3], zx::time(0) + zx::msec(36));
}

TEST_F(FrameSchedulerTest, VrrFastTeGridAsapWhileInFlightPositiveJitterAvoidsPrematureWakeup) {
  constexpr SessionId kSessionId = 1;

  uint64_t update_sessions_calls = 0;
  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      },
      {.update_fn = [&](const auto&, auto) { ++update_sessions_calls; }});

  // Render Frame 1 targeting 8ms and leave it in flight.
  RunLoopUntil(zx::time(0) + zx::msec(4));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                          {.session_id = kSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntil(zx::time(0) + zx::msec(4));
  ASSERT_EQ(update_sessions_calls, 1u);
  ASSERT_EQ(rendered_targets.size(), 1u);

  // Frame 2 arrives at 5ms targeting 16ms -> barrier armed at 8ms.
  RunLoopUntil(zx::time(0) + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kSessionId, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  // Even when Frame 1's VSync / present callback experiences +1.5ms positive jitter (arriving at
  // 9.5ms, still before the 10ms midpoint fallback), the VSync-edge barrier stays armed without
  // waking prematurely (nor does a second ASAP `Present(0)` arriving at 8.5ms preempt it).
  RunLoopUntil(zx::time(0) + zx::usec(8500));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0), {.session_id = kSessionId, .present_id = 3},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_calls, 1u);
  EXPECT_EQ(rendered_targets.size(), 1u);

  const zx::time late_actual = zx::time(0) + zx::usec(9500);
  RunLoopUntil(late_actual);
  EXPECT_EQ(update_sessions_calls, 1u);
  EXPECT_EQ(rendered_targets.size(), 1u);

  // `Display::OnVsync(9.5ms)` updates `last_vsync_time`, runs `HandleFramePresented()`, and then
  // invokes `OnHardwareVsyncEdge()`. Frame 2 promotes cleanly to `now` (9.5ms) targeting 17.5ms.
  vsync_timing_->set_last_vsync_time(late_actual);
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(7), late_actual);
  vrr_scheduler->OnHardwareVsyncEdge(late_actual);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), late_actual);
  RunLoopUntilIdle();
  EXPECT_EQ(update_sessions_calls, 2u);
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], late_actual + zx::msec(8));
}

TEST_F(FrameSchedulerTest, VrrFastTeGridAsapWhileInFlightReArmsWhenDroppedOrEarly) {
  constexpr SessionId kSessionId = 1;

  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_, [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      });

  // 1) In-flight frame dropped (`kTimeDropped`):
  // Frame 1 targets 8ms (`in_flight = 8ms`). Frame 2 arrives at 5ms targeting 16ms -> barrier at
  // 8ms.
  RunLoopUntil(zx::time(0) + zx::msec(4));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                          {.session_id = kSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntil(zx::time(0) + zx::msec(4));
  ASSERT_EQ(rendered_targets.size(), 1u);

  RunLoopUntil(zx::time(0) + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kSessionId, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  // Frame 1 is dropped at 6ms before the 8ms barrier fires. `earliest_allowed_vsync_time` drops
  // below 16ms, so Frame 2 cancels the stale 8ms barrier and re-arms onto the future-target
  // barrier at 12ms (`16ms - 4ms`, midpoint fallback 14ms) rather than keeping stale 8ms.
  RunLoopUntil(zx::time(0) + zx::msec(6));
  DeliverPresent(pending_present_cb, kTimeDropped, kTimeDropped);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(12));

  RunLoopUntil(zx::time(0) + zx::msec(12));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(12));
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(12));
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(16));

  // 2) Skipped-frame early completion (`actual < in_flight`, `last_vsync_time` unchanged):
  // Frame 2 targets 16ms (`in_flight = 16ms`). Frame 3 arrives at 14ms targeting 24ms -> barrier at
  // 16ms. Frame 2 completes early at 14ms without advancing `last_vsync_time` ->
  // `earliest_allowed_present_time` drops to 20ms (`<= 24ms - 4ms`), so Frame 3 must cancel the
  // stale 16ms barrier and re-arm onto the future-target barrier at 20ms (midpoint fallback 22ms).
  RunLoopUntil(zx::time(0) + zx::msec(14));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(24),
                                          {.session_id = kSessionId, .present_id = 3},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(16));

  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(13), zx::time(0) + zx::msec(14));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(20));

  RunLoopUntil(zx::time(0) + zx::msec(20));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(20));
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(20));
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 3u);
  EXPECT_EQ(rendered_targets[2], zx::time(0) + zx::msec(24));

  // 3) On-grid early VSync (`last_vsync_time` updated before `DeliverPresent()`, monotonic clock):
  // Complete Frame 3 at 24ms, then launch Frame 4 at 25ms targeting 32ms (`in_flight = 32ms`) and
  // queue Frame 5 at 26ms targeting 40ms -> barrier at 32ms. Frame 4 presents one VSync early at
  // 28ms (`Now() == 28ms`, `render_done = 27ms` > `render_start = 25ms`) with `last_vsync_time =
  // 28ms` -> `28ms + 2ms <= 32ms`, so Frame 5 cancels the stale 32ms barrier and re-arms onto the
  // future-target barrier at 36ms (midpoint fallback 38ms) targeting 40ms.
  RunLoopUntil(zx::time(0) + zx::msec(24));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(24));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(23), zx::time(0) + zx::msec(24));

  RunLoopUntil(zx::time(0) + zx::msec(25));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(32),
                                          {.session_id = kSessionId, .present_id = 4},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 4u);
  EXPECT_EQ(rendered_targets[3], zx::time(0) + zx::msec(32));

  RunLoopUntil(zx::time(0) + zx::msec(26));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(40),
                                          {.session_id = kSessionId, .present_id = 5},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(32));

  RunLoopUntil(zx::time(0) + zx::msec(28));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(28));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(27), zx::time(0) + zx::msec(28));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(36));

  RunLoopUntil(zx::time(0) + zx::msec(36));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(36));
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(36));
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 5u);
  EXPECT_EQ(rendered_targets[4], zx::time(0) + zx::msec(40));
}

TEST_F(FrameSchedulerTest, VrrFastTeGridAsapWhileInFlightShortMinFrameIntervalArmsBarrier) {
  constexpr SessionId kSessionId = 1;

  // Even when `min_frame_interval = 800us < 1ms`, arming a VSync-edge barrier directly at
  // `*in_flight_target` (`400us`) needs no fixed wall-clock margin and never exceeds
  // `earliest_allowed_vsync_time` (`1200us`). Without a hardware edge or present callback, the
  // midpoint fallback fires cleanly at `600us` (`400us + 200us`) as a deferred latch.
  uint64_t update_sessions_calls = 0;
  std::vector<zx::time> fast_targets;
  auto fast_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback) {
        fast_targets.push_back(presentation_time);
      },
      {
          .update_fn = [&](const auto&, auto) { ++update_sessions_calls; },
          .vsync_interval = zx::usec(400),
          .static_vsync_offset = zx::usec(200),
      });

  RunLoopUntil(zx::time(0));
  fast_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::usec(400),
                                           {.session_id = kSessionId, .present_id = 1},
                                           /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntil(zx::time(0));
  ASSERT_EQ(update_sessions_calls, 1u);
  ASSERT_EQ(fast_targets.size(), 1u);
  EXPECT_EQ(fast_targets[0], zx::time(0) + zx::usec(400));

  RunLoopUntil(zx::time(0) + zx::usec(100));
  fast_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::usec(1200),
                                           {.session_id = kSessionId, .present_id = 2},
                                           /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(fast_scheduler->next_wakeup(), zx::time(0) + zx::usec(400));

  RunLoopUntil(zx::time(0) + zx::usec(599));
  EXPECT_EQ(update_sessions_calls, 1u);
  EXPECT_EQ(fast_targets.size(), 1u);
  RunLoopUntil(zx::time(0) + zx::usec(600));
  EXPECT_EQ(update_sessions_calls, 2u);
  EXPECT_EQ(fast_targets.size(), 1u);
}

TEST_F(FrameSchedulerTest, VrrFastTeGridAsapWhileInFlightTargetLatchesAllowedUpdatesOnly) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;
  constexpr SessionId kSessionId3 = 3;

  std::vector<LatchedUpdates> latched_batches;
  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      },
      {
          .update_fn = [&](const auto& updates, auto) { latched_batches.push_back(updates); },
      });

  // Render Frame 1 targeting 8ms and leave it in flight.
  RunLoopUntil(zx::time(0) + zx::msec(4));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                          {.session_id = kSessionId1, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntil(zx::time(0) + zx::msec(4));
  ASSERT_EQ(rendered_targets.size(), 1u);
  ASSERT_EQ(latched_batches.size(), 1u);

  // While Frame 1 (`8ms`) is in flight:
  // - Session 1 (ASAP) requests `0` (<= `earliest_allowed_vsync_time = 16ms`) -> arms barrier at
  //   `8ms` targeting `16ms`.
  // - Session 2 requests `16ms` (should latch with the `16ms` target).
  // - Session 3 requests `24ms` (must stay unlatched at `8ms`).
  RunLoopUntil(zx::time(0) + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0), {.session_id = kSessionId1, .present_id = 2},
                                          /*squashable=*/true,
                                          /*schedule_asap=*/true);
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kSessionId2, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(24),
                                          {.session_id = kSessionId3, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  // Hardware edge arrives at `8ms` before Frame 1 completes. Returning
  // `target_presentation_time == 16ms` satisfies
  // `FX_DCHECK(latched_time <= target_presentation_time)`, latches Session 1 and Session 2, and
  // leaves Session 3 (`24ms`) unlatched.
  RunLoopUntil(zx::time(0) + zx::msec(8));
  vrr_scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(8));
  RunLoopUntilIdle();
  ASSERT_EQ(latched_batches.size(), 2u);
  EXPECT_EQ(latched_batches[1].size(), 2u);
  EXPECT_EQ(latched_batches[1].count(kSessionId1), 1u);
  EXPECT_EQ(latched_batches[1].count(kSessionId2), 1u);
  EXPECT_EQ(latched_batches[1].count(kSessionId3), 0u);
  EXPECT_EQ(rendered_targets.size(), 1u);
}

TEST_F(FrameSchedulerTest, VrrFastTeGridNegativeJitterPromotesAsapWithoutEmptyWakeup) {
  constexpr SessionId kSessionId = 1;

  uint64_t update_sessions_calls = 0;
  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      },
      {.update_fn = [&](const auto&, auto) { ++update_sessions_calls; }});

  // Frame 1 targets 8ms and stays in flight.
  RunLoopUntil(zx::time(0) + zx::msec(4));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                          {.session_id = kSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntil(zx::time(0) + zx::msec(4));
  ASSERT_EQ(rendered_targets.size(), 1u);
  ASSERT_EQ(update_sessions_calls, 1u);

  // Frame 2 arrives at 5ms requesting 16ms (`schedule_asap=true`) -> barrier at 8ms.
  RunLoopUntil(zx::time(0) + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kSessionId, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  // Frame 1 presents with -50us jitter at 7.95ms (`last_vsync_time` updated before
  // `DeliverPresent()`). Re-snapping `16ms` against `7.95ms` snaps to `15.95ms` ==
  // `earliest_allowed_vsync_time`, promoting wakeup to `7.95ms` without slipping to `19.95ms` or
  // causing an empty wakeup.
  const zx::time actual = zx::time(0) + zx::msec(8) - zx::usec(50);
  RunLoopUntil(actual);
  vsync_timing_->set_last_vsync_time(actual);
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(6), actual);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), actual);

  RunLoopUntil(actual);
  EXPECT_EQ(update_sessions_calls, 2u);
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], actual + zx::msec(8));
}

TEST_F(FrameSchedulerTest, VrrFastTeGridShrinkingVsyncIntervalPromotesAsapWithoutEmptyWakeup) {
  constexpr SessionId kSessionId = 1;

  uint64_t update_sessions_calls = 0;
  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      },
      {.update_fn = [&](const auto&, auto) { ++update_sessions_calls; }});

  // Frame 1 targets 8ms and stays in flight.
  RunLoopUntil(zx::time(0) + zx::msec(4));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                          {.session_id = kSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntil(zx::time(0) + zx::msec(4));
  ASSERT_EQ(rendered_targets.size(), 1u);

  // Frame 2 arrives at 5ms requesting 16ms (`schedule_asap=true`) -> barrier at 8ms.
  RunLoopUntil(zx::time(0) + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kSessionId, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  // At 8.000ms, `vsync_interval` shrinks from `4.000ms` to `3.999ms`. Re-snapping `16.000ms`
  // snaps to `15.998ms` == `earliest_allowed_vsync_time`, promoting wakeup to `8.000ms`.
  RunLoopUntil(zx::time(0) + zx::msec(8));
  vsync_timing_->set_vsync_interval(zx::usec(3999));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(8));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(6), zx::time(0) + zx::msec(8));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  RunLoopUntil(zx::time(0) + zx::msec(8));
  EXPECT_EQ(update_sessions_calls, 2u);
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(8) + zx::usec(7998));
}

TEST_F(FrameSchedulerTest, VrrFastTeGridNegativeJitterLatchesCoQueuedAsapSessionsTogether) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  std::vector<LatchedUpdates> latched_batches;
  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      },
      {
          .update_fn = [&](const auto& updates, auto) { latched_batches.push_back(updates); },
      });

  // Frame 1 targets 8ms and stays in flight.
  RunLoopUntil(zx::time(0) + zx::msec(4));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                          {.session_id = kSessionId1, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntil(zx::time(0) + zx::msec(4));
  ASSERT_EQ(rendered_targets.size(), 1u);

  // While Frame 1 is in flight, Session 1 queues ASAP `Present(16ms)` and Session 2 queues ASAP
  // `Present(0)`. Both pace on the 8ms barrier.
  RunLoopUntil(zx::time(0) + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kSessionId1, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0), {.session_id = kSessionId2, .present_id = 1},
                                          /*squashable=*/true,
                                          /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  // Frame 1 presents at 7.95ms (-50us jitter). Both sessions must latch together in Frame 2
  // targeting `15.95ms` instead of splitting Session 1 off into a later frame.
  const zx::time actual = zx::time(0) + zx::msec(8) - zx::usec(50);
  RunLoopUntil(actual);
  vsync_timing_->set_last_vsync_time(actual);
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(6), actual);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), actual);

  RunLoopUntil(actual);
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], actual + zx::msec(8));
  ASSERT_EQ(latched_batches.size(), 2u);
  EXPECT_EQ(latched_batches[1].size(), 2u);
  EXPECT_EQ(latched_batches[1].count(kSessionId1), 1u);
  EXPECT_EQ(latched_batches[1].count(kSessionId2), 1u);
}

TEST_F(FrameSchedulerTest, VrrFastTeGridNegativeJitterPreservesNormalWakeup) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_, [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      });

  // Frame 1 targets 8ms; Frame 2 (`schedule_asap=false`, requesting 16ms) is armed for 14ms.
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                          {.session_id = kSessionId1, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kSessionId2, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopUntil(zx::time(0) + zx::msec(6));
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(8));
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(14));

  // Frame 1 presents with -50us jitter at 7.95ms (`last_vsync_time` updated before
  // `DeliverPresent()`). Non-paced wakeup must not be cancelled onto a skipped VSync; re-snapping
  // `16ms` to `15.95ms` updates wakeup to `13.95ms` targeting `15.95ms` rather than slipping to
  // `19.95ms`.
  const zx::time actual = zx::time(0) + zx::msec(8) - zx::usec(50);
  RunLoopUntil(actual);
  vsync_timing_->set_last_vsync_time(actual);
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(7), actual);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), actual + zx::msec(6));

  RunLoopUntil(actual + zx::msec(6));
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], actual + zx::msec(8));
}

TEST_F(FrameSchedulerTest, FixedRateNegativeJitterDoesNotSkipVsync) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto fixed_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        pending_present_cb = std::move(cb);
      },
      {.min_vsync_multiple = 1, .mode = SchedulingMode::kFixedRate});

  // Frame 1 targets 4ms; Frame 2 requests 8ms and arms wakeup at 6ms.
  fixed_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(4),
                                            {.session_id = kSessionId1, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/false);
  fixed_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                            {.session_id = kSessionId2, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/false);
  RunLoopUntil(zx::time(0) + zx::msec(2));
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(4));
  EXPECT_EQ(fixed_scheduler->next_wakeup(), zx::time(0) + zx::msec(6));

  // Frame 1 presents with -50us jitter at `3.95ms`. Re-snapping `8ms` to `7.95ms` keeps Frame 2
  // on the next VSync (`wakeup = 5.95ms`, `target = 7.95ms`) instead of slipping to `11.95ms`.
  const zx::time actual = zx::time(0) + zx::msec(4) - zx::usec(50);
  RunLoopUntil(actual);
  vsync_timing_->set_last_vsync_time(actual);
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(3), actual);
  EXPECT_EQ(fixed_scheduler->next_wakeup(), actual + zx::msec(2));

  RunLoopUntil(actual + zx::msec(2));
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(rendered_targets[1], actual + zx::msec(4));

  // ASAP counterpart (AI B6): fixed-rate `schedule_asap = true` also re-snaps `8ms` to `7.95ms`
  // after a `-50us` jittered `3.95ms` VSync rather than slipping to `11.95ms`.
  {
    const zx::time base = zx::time(0) + zx::msec(20);
    RunLoopUntil(base);
    std::vector<zx::time> asap_targets;
    std::optional<FramePresentedCallback> asap_present_cb;
    auto asap_fixed_scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          asap_targets.push_back(presentation_time);
          asap_present_cb = std::move(cb);
        },
        {
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 1,
            .last_vsync_time = base,
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kFixedRate,
        });

    asap_fixed_scheduler->ScheduleUpdateForSession(base + zx::msec(4),
                                                   {.session_id = kSessionId1, .present_id = 1},
                                                   /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(asap_targets.size(), 1u);
    EXPECT_EQ(asap_targets[0], base + zx::msec(4));

    RunLoopUntil(base + zx::msec(1));
    asap_fixed_scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                                   {.session_id = kSessionId2, .present_id = 1},
                                                   /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(asap_fixed_scheduler->next_wakeup(), base + zx::msec(4));

    const zx::time jittered_actual = base + zx::msec(4) - zx::usec(50);
    RunLoopUntil(jittered_actual);
    vsync_timing_->set_last_vsync_time(jittered_actual);
    DeliverPresent(asap_present_cb, base + zx::msec(3), jittered_actual);
    EXPECT_EQ(asap_fixed_scheduler->next_wakeup(), jittered_actual);
    RunLoopUntilIdle();
    ASSERT_EQ(asap_targets.size(), 2u);
    EXPECT_EQ(asap_targets[1], jittered_actual + zx::msec(4));
  }
}

TEST_F(FrameSchedulerTest, VrrFastTeGridAsapWhileInFlightOddVsyncIntervalBoundary) {
  constexpr SessionId kSessionId = 1;
  constexpr zx::duration kOddVsyncInterval = zx::nsec(4'166'667);  // ~240Hz
  constexpr zx::duration kHalfVsync = kOddVsyncInterval / 2;       // 2,083,333ns

  // Case 1: `actual = 2*V - (V/2) = 6,250,001ns` (with `last_vsync_time` shifted to `actual`).
  // `actual + (V - V/2) = 2*V + 1ns > 2*V`, so `OnFramePresented()` preserves the `v2` barrier
  // instead of cancelling, and `OnHardwareVsyncEdge(actual)` matches (`actual >= v2 - V/2`) and
  // wakes targeting `v4`.
  {
    SCOPED_TRACE("case 1 shifted grid");
    auto timing = std::make_shared<VsyncTiming>();
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        timing,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        },
        {.vsync_interval = kOddVsyncInterval});

    const zx::time v1 = zx::time(0) + kOddVsyncInterval;
    const zx::time v2 = zx::time(0) + kOddVsyncInterval * 2;
    const zx::time v4 = zx::time(0) + kOddVsyncInterval * 4;

    RunLoopUntil(v1);
    timing->set_last_vsync_time(v1);
    scheduler->ScheduleUpdateForSession(v2, {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true,
                                        /*schedule_asap=*/true);
    RunLoopUntil(v1);
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], v2);

    const zx::time actual = v2 - kHalfVsync;  // 6,250,001ns
    RunLoopUntil(actual);
    scheduler->ScheduleUpdateForSession(v4, {.session_id = kSessionId, .present_id = 2},
                                        /*squashable=*/true,
                                        /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), v2);

    timing->set_last_vsync_time(actual);
    DeliverPresent(pending_present_cb, actual - zx::msec(1), actual);
    EXPECT_EQ(scheduler->next_wakeup(), v2);
    scheduler->OnHardwareVsyncEdge(actual);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(rendered_targets[1], v4);
  }

  // Case 2: starts at `base = 100ms` because it shares the fixture's fake clock, which Case 1
  // already advanced past `v1` and which cannot move backward.
  // `actual = base + 2*V - (V/2) - 1ns = base + 6,250,000ns` (exact 1ns boundary).
  // `actual + (V - V/2) == v2 <= v2`, so the stale in-flight-paced barrier at `v2` MUST cancel and
  // re-arm onto the future-target barrier at `v3`.
  {
    SCOPED_TRACE("case 2");
    auto timing = std::make_shared<VsyncTiming>();
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        timing,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        },
        {.vsync_interval = kOddVsyncInterval});

    const zx::time base = zx::time(0) + zx::msec(100);
    const zx::time v1 = base + kOddVsyncInterval;
    const zx::time v2 = base + kOddVsyncInterval * 2;
    const zx::time v3 = base + kOddVsyncInterval * 3;
    const zx::time v4 = base + kOddVsyncInterval * 4;

    RunLoopUntil(v1);
    timing->set_last_vsync_time(v1);
    scheduler->ScheduleUpdateForSession(v2, {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true,
                                        /*schedule_asap=*/true);
    RunLoopUntil(v1);
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], v2);

    const zx::time actual = v2 - kHalfVsync - zx::nsec(1);  // base + 6,250,000ns
    RunLoopUntil(actual);
    scheduler->ScheduleUpdateForSession(v4, {.session_id = kSessionId, .present_id = 2},
                                        /*squashable=*/true,
                                        /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), v2);

    DeliverPresent(pending_present_cb, actual - zx::msec(1), actual);
    EXPECT_EQ(scheduler->next_wakeup(), v3);
    RunLoopUntil(v3);
    scheduler->OnHardwareVsyncEdge(v3);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(rendered_targets[1], v4);
  }
}

TEST_F(FrameSchedulerTest, VrrFastTeGridCancellationGatePreservesWakeupsAcrossNegativeGridShift) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  // Case 1: paced ASAP barrier at `(8ms, 16ms)` while Frame 1 is in flight to `8ms`, followed by
  // a `-1ms` grid shift (greater than the `720us` snap threshold, less than `2ms` half-VSync) at
  // `7ms`. Because `earliest_allowed_present_time = 13ms > 16ms - 4ms = 12ms`, the cancellation
  // gate must preserve `(8ms, 16ms)` instead of cancelling and re-projecting onto `19ms`.
  // `OnHardwareVsyncEdge(7ms)` then matches the preserved barrier (`7ms >= 8ms - 2ms`) and wakes
  // immediately at `7ms` targeting `16ms`.
  {
    SCOPED_TRACE("paced ASAP wakeup across -1ms grid shift");
    auto timing = std::make_shared<VsyncTiming>();
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        timing, [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        });

    RunLoopUntil(zx::time(0) + zx::msec(4));
    timing->set_last_vsync_time(zx::time(0) + zx::msec(4));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntil(zx::time(0) + zx::msec(4));
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(8));

    RunLoopUntil(zx::time(0) + zx::msec(5));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                        {.session_id = kSessionId1, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

    RunLoopUntil(zx::time(0) + zx::msec(7));
    timing->set_last_vsync_time(zx::time(0) + zx::msec(7));
    DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(6), zx::time(0) + zx::msec(7));
    EXPECT_EQ(scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

    scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(7));
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(16));
  }

  // Case 2: pending normal wakeup at `(base + 14ms, base + 16ms)` across a dropped frame after a
  // `-1ms` grid shift. Starts at `base = 100ms` because the fixture's fake clock cannot move
  // backward after Case 1. Because the wakeup is not in-flight-paced, the gate must preserve
  // `(base + 14ms, base + 16ms)` instead of cancelling and re-projecting onto `base + 19ms`.
  {
    SCOPED_TRACE("normal wakeup across dropped frame with -1ms grid shift");
    auto timing = std::make_shared<VsyncTiming>();
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        timing, [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        });

    const zx::time base = zx::time(0) + zx::msec(100);
    RunLoopUntil(base + zx::msec(4));
    timing->set_last_vsync_time(base + zx::msec(4));
    scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/false);
    scheduler->ScheduleUpdateForSession(base + zx::msec(16),
                                        {.session_id = kSessionId2, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/false);
    RunLoopUntil(base + zx::msec(6));
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], base + zx::msec(8));
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(14));

    RunLoopUntil(base + zx::msec(7));
    timing->set_last_vsync_time(base + zx::msec(7));
    DeliverPresent(pending_present_cb, kTimeDropped, kTimeDropped);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(14));

    RunLoopUntil(base + zx::msec(14));
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(rendered_targets[1], base + zx::msec(16));
  }
}

TEST_F(FrameSchedulerTest, CollectUpdatesForThisFrameSnapsAgainstTargetAcrossPositiveVsyncJitter) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  // Case 1: two ASAP sessions request `20ms` and `20.3ms` (targeting `20ms`, arming a barrier at
  // `16ms` with midpoint fallback `18ms`), and `last_vsync_time` moves from `16.0ms` to `16.1ms`
  // before wakeup. Both must latch in one frame targeting `20ms`, with no extra empty wakeup.
  {
    SCOPED_TRACE("ASAP 20ms and 20.3ms across 16.0ms -> 16.1ms VSync");
    auto timing = std::make_shared<VsyncTiming>();
    std::vector<LatchedUpdates> latched_batches;
    std::vector<zx::time> rendered_targets;
    auto scheduler = CreateConstantOffsetScheduler(
        timing,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          rendered_targets.push_back(presentation_time);
        },
        {
            .update_fn = [&](const auto& updates, auto) { latched_batches.push_back(updates); },
        });

    RunLoopUntil(zx::time(0) + zx::msec(13));
    timing->set_last_vsync_time(zx::time(0) + zx::msec(12));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(20),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(20) + zx::usec(300),
                                        {.session_id = kSessionId2, .present_id = 1},
                                        /*squashable=*/true,
                                        /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), zx::time(0) + zx::msec(16));

    RunLoopUntil(zx::time(0) + zx::msec(16) + zx::usec(100));
    timing->set_last_vsync_time(zx::time(0) + zx::msec(16) + zx::usec(100));

    RunLoopUntil(zx::time(0) + zx::msec(18));
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(20));
    ASSERT_EQ(latched_batches.size(), 1u);
    EXPECT_EQ(latched_batches[0].size(), 2u);
    EXPECT_EQ(latched_batches[0].count(kSessionId1), 1u);
    EXPECT_EQ(latched_batches[0].count(kSessionId2), 1u);
    EXPECT_EQ(scheduler->next_wakeup(), std::nullopt);
  }

  // Case 2: same as Case 1 with `schedule_asap = false`. Starts at `base = 100ms` because the
  // fixture's fake clock cannot move backward after Case 1.
  {
    SCOPED_TRACE("normal 20ms and 20.3ms across 16.0ms -> 16.1ms VSync");
    auto timing = std::make_shared<VsyncTiming>();
    std::vector<LatchedUpdates> latched_batches;
    std::vector<zx::time> rendered_targets;
    auto scheduler = CreateConstantOffsetScheduler(
        timing,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          rendered_targets.push_back(presentation_time);
        },
        {
            .update_fn = [&](const auto& updates, auto) { latched_batches.push_back(updates); },
        });

    const zx::time base = zx::time(0) + zx::msec(100);
    RunLoopUntil(base + zx::msec(13));
    timing->set_last_vsync_time(base + zx::msec(12));
    scheduler->ScheduleUpdateForSession(base + zx::msec(20),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/false);
    scheduler->ScheduleUpdateForSession(base + zx::msec(20) + zx::usec(300),
                                        {.session_id = kSessionId2, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/false);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(18));

    RunLoopUntil(base + zx::msec(16) + zx::usec(100));
    timing->set_last_vsync_time(base + zx::msec(16) + zx::usec(100));

    RunLoopUntil(base + zx::msec(18));
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], base + zx::msec(20));
    ASSERT_EQ(latched_batches.size(), 1u);
    EXPECT_EQ(latched_batches[0].size(), 2u);
    EXPECT_EQ(latched_batches[0].count(kSessionId1), 1u);
    EXPECT_EQ(latched_batches[0].count(kSessionId2), 1u);
    EXPECT_EQ(scheduler->next_wakeup(), std::nullopt);
  }

  // Case 3: requests for `16.0ms` and `16.1ms` target `16ms`, and `last_vsync_time` reaches
  // `16.2ms` before the wakeup runs. Both must still be collected. Starts at `base = 200ms`
  // because the fixture's fake clock cannot move backward.
  {
    SCOPED_TRACE("16.0ms and 16.1ms target 16ms while last_vsync_time reaches 16.2ms");
    auto timing = std::make_shared<VsyncTiming>();
    std::vector<LatchedUpdates> latched_batches;
    std::vector<zx::time> rendered_targets;
    auto scheduler = CreateConstantOffsetScheduler(
        timing,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          rendered_targets.push_back(presentation_time);
        },
        {
            .update_fn = [&](const auto& updates, auto) { latched_batches.push_back(updates); },
        });

    const zx::time base = zx::time(0) + zx::msec(200);
    RunLoopUntil(base + zx::msec(9));
    timing->set_last_vsync_time(base + zx::msec(8));
    scheduler->ScheduleUpdateForSession(base + zx::msec(16),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/false);
    scheduler->ScheduleUpdateForSession(base + zx::msec(16) + zx::usec(100),
                                        {.session_id = kSessionId2, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/false);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(14));

    timing->set_last_vsync_time(base + zx::msec(16) + zx::usec(200));

    RunLoopUntil(base + zx::msec(14));
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], base + zx::msec(16));
    ASSERT_EQ(latched_batches.size(), 1u);
    EXPECT_EQ(latched_batches[0].size(), 2u);
    EXPECT_EQ(latched_batches[0].count(kSessionId1), 1u);
    EXPECT_EQ(latched_batches[0].count(kSessionId2), 1u);
    EXPECT_EQ(scheduler->next_wakeup(), std::nullopt);
  }
}

TEST_F(FrameSchedulerTest,
       VrrFastTeGridInFlightPacedBarrierPreservedAgainstPastEdgePreemptionAndTightening) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  // Subcase 1: While an in-flight-paced barrier (`barrier = 8ms`, `fallback = 10ms`) is active
  // past its edge at `Now() = 9ms` (Frame 1 still in flight), `ForceRenderFrame()` and immediate
  // `Present(0, asap=true)` must NOT preempt or tighten it into a premature wakeup before Frame 1
  // completes.
  {
    uint64_t update_sessions_calls = 0;
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto vrr_scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        },
        {.update_fn = [&](const auto&, auto) { ++update_sessions_calls; }});

    RunLoopUntil(zx::time(0) + zx::msec(4));
    vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
    vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                            {.session_id = kSessionId1, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntil(zx::time(0) + zx::msec(4));
    ASSERT_EQ(update_sessions_calls, 1u);
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(8));

    // At 5ms, arm an in-flight-paced barrier at 8ms (target 16ms, fallback 10ms).
    RunLoopUntil(zx::time(0) + zx::msec(5));
    vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                            {.session_id = kSessionId1, .present_id = 2},
                                            /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

    // At 9ms (inside `(8ms, 10ms)` with Frame 1 still in flight), immediate ASAP and
    // `ForceRenderFrame()` must keep the in-flight-paced barrier intact.
    RunLoopUntil(zx::time(0) + zx::msec(9));
    vrr_scheduler->ScheduleUpdateForSession(zx::time(0),
                                            {.session_id = kSessionId2, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/true);
    vrr_scheduler->ForceRenderFrame();
    EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));
    RunLoopUntilIdle();
    EXPECT_EQ(update_sessions_calls, 1u);
    EXPECT_EQ(rendered_targets.size(), 1u);

    // Late presentation at 9.5ms cancels the expired in-flight barrier and promotes cleanly.
    const zx::time late_v2 = zx::time(0) + zx::usec(9500);
    RunLoopUntil(late_v2);
    vsync_timing_->set_last_vsync_time(late_v2);
    DeliverPresent(pending_present_cb, late_v2 - zx::msec(1), late_v2);
    vrr_scheduler->OnHardwareVsyncEdge(late_v2);
    RunLoopUntilIdle();
    EXPECT_EQ(update_sessions_calls, 2u);
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(rendered_targets[1], late_v2 + zx::msec(8));
  }

  // Subcase 2: A competing predicted session with `wakeup_time` in `(barrier, fallback)` must NOT
  // tighten an in-flight-paced barrier's fallback timer into a premature wakeup while Frame 1 is
  // still in flight.
  {
    const zx::time base = zx::time(0) + zx::msec(24);
    RunLoopUntil(base);
    uint64_t update_sessions_calls = 0;
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    // 7ms offset -> predicted session targeting `base + 16ms` wants wakeup at `base + 9ms` (between
    // in-flight barrier `base + 8ms` and fallback `base + 10ms`).
    auto vrr_scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        },
        {
            .update_fn = [&](const auto&, auto) { ++update_sessions_calls; },
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 2,
            .last_vsync_time = base + zx::msec(4),
            .static_vsync_offset = zx::msec(7),
            .mode = SchedulingMode::kVrr,
        });

    RunLoopUntil(base + zx::msec(4));
    vrr_scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                            {.session_id = kSessionId1, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntil(base + zx::msec(4));
    ASSERT_EQ(update_sessions_calls, 1u);
    ASSERT_EQ(rendered_targets.size(), 1u);

    RunLoopUntil(base + zx::msec(5));
    vrr_scheduler->ScheduleUpdateForSession(base + zx::msec(16),
                                            {.session_id = kSessionId1, .present_id = 2},
                                            /*squashable=*/true, /*schedule_asap=*/true);
    vrr_scheduler->ScheduleUpdateForSession(base + zx::msec(16),
                                            {.session_id = kSessionId2, .present_id = 1},
                                            /*squashable=*/true, /*schedule_asap=*/false);
    EXPECT_EQ(vrr_scheduler->next_wakeup(), base + zx::msec(8));

    // Must not wake at `base + 9ms` (fallback remains `base + 10ms`).
    RunLoopUntil(base + zx::msec(9));
    EXPECT_EQ(update_sessions_calls, 1u);
    EXPECT_EQ(rendered_targets.size(), 1u);

    RunLoopUntil(base + zx::msec(10) - zx::nsec(1));
    EXPECT_EQ(update_sessions_calls, 1u);
    RunLoopUntil(base + zx::msec(10));
    EXPECT_EQ(update_sessions_calls, 2u);
    EXPECT_EQ(rendered_targets.size(), 1u);
  }
}

TEST_F(FrameSchedulerTest, VrrFastTeGridPredictedTiesInFlightPacedBarrierAndClearsPacingFlag) {
  constexpr SessionId kAsapSessionId = 1;
  constexpr SessionId kPredictedSessionId = 2;

  // Predicted session with 8ms offset targeting `16ms` ties the in-flight-paced `(8ms, 16ms)` ASAP
  // barrier. Because deterministic timers win ties and clear `vsync_edge_barrier` (including
  // `is_in_flight_paced`), dropping Frame 1 at `7ms` keeps `next_wakeup() == 8ms` targeting `16ms`,
  // and advancing to `8ms` without `OnHardwareVsyncEdge()` renders at `8ms` instead of `10ms`.
  std::vector<zx::time> rendered_targets;
  std::vector<zx::time> render_times;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateConstantOffsetScheduler(
      vsync_timing_,
      [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
        rendered_targets.push_back(presentation_time);
        render_times.push_back(Now());
        pending_present_cb = std::move(cb);
      },
      {
          .vsync_interval = zx::msec(4),
          .min_vsync_multiple = 2,
          .static_vsync_offset = zx::msec(8),
          .mode = SchedulingMode::kVrr,
      });

  RunLoopUntil(zx::time(0) + zx::msec(4));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                          {.session_id = kAsapSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  RunLoopUntilIdle();
  ASSERT_EQ(rendered_targets.size(), 1u);
  EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(8));

  RunLoopUntil(zx::time(0) + zx::msec(5));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kAsapSessionId, .present_id = 2},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                          {.session_id = kPredictedSessionId, .present_id = 1},
                                          /*squashable=*/true, /*schedule_asap=*/false);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  // Dropping Frame 1 at `7ms` with `last_vsync_time = 7ms` must NOT cancel the predicted wakeup.
  RunLoopUntil(zx::time(0) + zx::msec(7));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(7));
  DeliverPresent(pending_present_cb, kTimeDropped, kTimeDropped);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

  // Without `OnHardwareVsyncEdge()`, renders at `8ms` (not `10ms` fallback) targeting `16ms`.
  RunLoopUntil(zx::time(0) + zx::msec(8) - zx::nsec(1));
  EXPECT_EQ(rendered_targets.size(), 1u);
  RunLoopUntil(zx::time(0) + zx::msec(8));
  ASSERT_EQ(rendered_targets.size(), 2u);
  EXPECT_EQ(render_times[1], zx::time(0) + zx::msec(8));
  EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(16));
}

TEST_F(FrameSchedulerTest, VrrFastTeGridAsapWhileInFlightOneXAndFallbackBoundaries) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  // Case 1 (AI B8): 1x-VRR (`min_vsync_multiple = 1`) at `now = 5ms` with Frame 1 targeting `8ms`
  // (`== earliest_target`): ASAP `Present(0)` wakes immediately at `5ms` (no barrier).
  {
    uint64_t update_calls = 0;
    std::vector<zx::time> rendered_targets;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          rendered_targets.push_back(presentation_time);
        },
        {
            .update_fn = [&](const auto&, auto) { ++update_calls; },
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 1,
            .last_vsync_time = zx::time(0) + zx::msec(4),
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kVrr,
        });

    RunLoopUntil(zx::time(0) + zx::msec(4));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(8));

    RunLoopUntil(zx::time(0) + zx::msec(5));
    scheduler->ScheduleUpdateForSession(zx::time(0), {.session_id = kSessionId2, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), zx::time(0) + zx::msec(5));
    RunLoopUntilIdle();
    EXPECT_EQ(update_calls, 2u);
  }

  // Case 2 (AI B8): 1x-VRR at `base + 5ms` with Frame 1 targeting `base + 12ms`
  // (`> earliest_target = base + 8ms`): ASAP `Present(0)` wakes immediately at `base + 5ms`.
  {
    const zx::time base = zx::time(0) + zx::msec(20);
    RunLoopUntil(base);
    uint64_t update_calls = 0;
    std::vector<zx::time> rendered_targets;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          rendered_targets.push_back(presentation_time);
        },
        {
            .update_fn = [&](const auto&, auto) { ++update_calls; },
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 1,
            .last_vsync_time = base + zx::msec(4),
            .static_vsync_offset = zx::msec(8),
            .mode = SchedulingMode::kVrr,
        });

    RunLoopUntil(base + zx::msec(4));
    scheduler->ScheduleUpdateForSession(base + zx::msec(12),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/false);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], base + zx::msec(12));

    RunLoopUntil(base + zx::msec(5));
    scheduler->ScheduleUpdateForSession(zx::time(0), {.session_id = kSessionId2, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(5));
    RunLoopUntilIdle();
    EXPECT_EQ(update_calls, 2u);
  }

  // Case 3 (AI B8): `now == *in_flight_target` (`base + 8ms < fallback = base + 10ms`) still arms
  // an in-flight-paced barrier at `base + 8ms`, while `now == fallback` (`base + 10ms`) wakes
  // immediately without `OnHardwareVsyncEdge()`.
  {
    const zx::time base = zx::time(0) + zx::msec(40);
    RunLoopUntil(base);
    uint64_t update_calls = 0;
    std::vector<zx::time> rendered_targets;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback) {
          rendered_targets.push_back(presentation_time);
        },
        {
            .update_fn = [&](const auto&, auto) { ++update_calls; },
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 2,
            .last_vsync_time = base + zx::msec(4),
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kVrr,
        });

    RunLoopUntil(base + zx::msec(4));
    scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);

    RunLoopUntil(base + zx::msec(8));
    scheduler->ScheduleUpdateForSession(base + zx::msec(16),
                                        {.session_id = kSessionId1, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(8));
    RunLoopUntilIdle();
    EXPECT_EQ(update_calls, 1u);

    RunLoopUntil(base + zx::msec(10) - zx::nsec(1));
    EXPECT_EQ(update_calls, 1u);
    RunLoopUntil(base + zx::msec(10));
    EXPECT_EQ(update_calls, 2u);
  }

  // Case 4 (AI B5 `std::min` clamp + AI A3 1x-VRR drop): Frame 1 targets `base + 8ms` on 1x-VRR;
  // `vsync_interval` grows from `4ms` to `6ms` so `earliest_target = base + 10ms` and
  // `in_flight + V/2 = base + 11ms > earliest_target`. Fallback MUST clamp to `base + 10ms`
  // (not `11ms`). Also verifies 1x-VRR cancels the armed paced barrier on `kTimeDropped`.
  {
    const zx::time base = zx::time(0) + zx::msec(60);
    RunLoopUntil(base);
    uint64_t update_calls = 0;
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        },
        {
            .update_fn = [&](const auto&, auto) { ++update_calls; },
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 1,
            .last_vsync_time = base + zx::msec(4),
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kVrr,
        });

    RunLoopUntil(base + zx::msec(4));
    scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);

    // Grow `vsync_interval` to `6ms` -> `earliest_target = base + 10ms`, `in_flight + V/2 = 11ms`.
    RunLoopUntil(base + zx::msec(5));
    vsync_timing_->set_vsync_interval(zx::msec(6));
    scheduler->ScheduleUpdateForSession(base + zx::msec(10),
                                        {.session_id = kSessionId1, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(8));

    // Without present or edge, fallback fires at clamped `base + 10ms` (not `base + 11ms`).
    RunLoopUntil(base + zx::msec(10) - zx::nsec(1));
    EXPECT_EQ(update_calls, 1u);
    RunLoopUntil(base + zx::msec(10));
    EXPECT_EQ(update_calls, 2u);
    EXPECT_EQ(rendered_targets.size(), 1u);
  }
}

TEST_F(FrameSchedulerTest,
       VrrFastTeGridAsapWhileInFlightNegativeJitterLateCallbackAndSkippedFrame) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  // Case 1 (AI A2): `actual = 7.95ms < barrier = 8.0ms < now = 8.15ms` with
  // `OnHardwareVsyncEdge(7.95ms)`: `OnFramePresented()` clears `in_flight_target`, so
  // `RequestFrame()` preempts the overdue barrier immediately at `8.15ms` targeting `15.95ms`,
  // latching Session 1 (`16.00ms`) and leaving Session 2 (`16.70ms`, outside snap threshold past
  // `15.95ms`) unlatched.
  {
    std::vector<LatchedUpdates> latched_batches;
    std::vector<zx::time> rendered_targets;
    std::vector<zx::time> render_times;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          render_times.push_back(Now());
          pending_present_cb = std::move(cb);
        },
        {
            .update_fn = [&](const auto& updates, auto) { latched_batches.push_back(updates); },
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 2,
            .last_vsync_time = zx::time(0) + zx::msec(4),
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kVrr,
        });

    RunLoopUntil(zx::time(0) + zx::msec(4));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);

    RunLoopUntil(zx::time(0) + zx::msec(5));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                        {.session_id = kSessionId1, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::usec(16700),
                                        {.session_id = kSessionId2, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

    const zx::time actual = zx::time(0) + zx::usec(7950);
    const zx::time callback_now = zx::time(0) + zx::usec(8150);
    RunLoopUntil(callback_now);
    vsync_timing_->set_last_vsync_time(actual);
    DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(7), actual);
    EXPECT_EQ(scheduler->next_wakeup(), callback_now);
    scheduler->OnHardwareVsyncEdge(actual);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(render_times[1], callback_now);
    EXPECT_EQ(rendered_targets[1], actual + zx::msec(8));  // 15.95ms
    ASSERT_EQ(latched_batches.size(), 2u);
    EXPECT_EQ(latched_batches[1].count(kSessionId1), 1u);
    EXPECT_EQ(latched_batches[1].count(kSessionId2), 0u);
  }

  // Case 2 (AI A2): `actual = base + 7.90ms < barrier = base + 8.0ms < now = base + 8.05ms`
  // WITHOUT `OnHardwareVsyncEdge()` (e.g., skipped frame): wakes immediately at `base + 8.05ms`
  // instead of stalling until the `base + 10.00ms` fallback.
  {
    const zx::time base = zx::time(0) + zx::msec(30);
    RunLoopUntil(base);
    std::vector<zx::time> rendered_targets;
    std::vector<zx::time> render_times;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          render_times.push_back(Now());
          pending_present_cb = std::move(cb);
        },
        {
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 2,
            .last_vsync_time = base + zx::msec(4),
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kVrr,
        });

    RunLoopUntil(base + zx::msec(4));
    scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                        {.session_id = kSessionId1, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);

    RunLoopUntil(base + zx::msec(5));
    scheduler->ScheduleUpdateForSession(base + zx::msec(16),
                                        {.session_id = kSessionId1, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(8));

    const zx::time actual = base + zx::usec(7900);
    const zx::time callback_now = base + zx::usec(8050);
    RunLoopUntil(callback_now);
    vsync_timing_->set_last_vsync_time(actual);
    DeliverPresent(pending_present_cb, actual, actual);
    EXPECT_EQ(scheduler->next_wakeup(), callback_now);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(render_times[1], callback_now);
    EXPECT_EQ(rendered_targets[1], actual + zx::msec(8));
  }
}

TEST_F(FrameSchedulerTest, VrrFastTeGridOnTimePresentWithCallbackLatencyCancelsBarrier) {
  constexpr SessionId kSessionId = 1;

  // Subcase 1 (AI B9): `actual == barrier` (`8ms`) delivered with callback latency at `Now() =
  // 8.5ms` and `vsync_interval = 4.001ms`, `last_vsync_time = 8ms`. `OnFramePresented()` MUST
  // cancel the barrier (`actual >= barrier`) so `next_wakeup() == 8.5ms` BEFORE
  // `OnHardwareVsyncEdge(8ms)` and `rendered_targets[1] == 8ms + 2 * 4.001ms`.
  {
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_, [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        });

    RunLoopUntil(zx::time(0) + zx::msec(4));
    vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(8),
                                        {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);

    RunLoopUntil(zx::time(0) + zx::msec(5));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(16),
                                        {.session_id = kSessionId, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), zx::time(0) + zx::msec(8));

    constexpr zx::duration kShiftedInterval = zx::usec(4001);
    RunLoopUntil(zx::time(0) + zx::usec(8500));
    vsync_timing_->set_vsync_interval(kShiftedInterval);
    vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(8));
    DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(7), zx::time(0) + zx::msec(8));
    EXPECT_EQ(scheduler->next_wakeup(), zx::time(0) + zx::usec(8500));
    scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(8));
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(8) + kShiftedInterval * 2);
  }

  // Subcase 2 (AI B9): Removing the pending session before `DeliverPresent()` pins the
  // `actual >= barrier` cancellation independently of `RequestFrame()` (no empty wakeup left
  // armed).
  {
    const zx::time base = zx::time(0) + zx::msec(30);
    RunLoopUntil(base);
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        },
        {.last_vsync_time = base + zx::msec(4)});

    RunLoopUntil(base + zx::msec(4));
    scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                        {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);

    RunLoopUntil(base + zx::msec(5));
    scheduler->ScheduleUpdateForSession(base + zx::msec(16),
                                        {.session_id = kSessionId, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(8));

    scheduler->RemoveSession(kSessionId);
    RunLoopUntil(base + zx::usec(8500));
    vsync_timing_->set_last_vsync_time(base + zx::msec(8));
    DeliverPresent(pending_present_cb, base + zx::msec(7), base + zx::msec(8));
    EXPECT_EQ(scheduler->next_wakeup(), std::nullopt);
  }
}

TEST_F(FrameSchedulerTest, VrrFastTeGridBarrierAnchoredCancellationHandlesJitterGrowthAnd1xDrop) {
  constexpr SessionId kSessionId = 1;

  // Subcase 1 (AI A3): Frame 1 targets `12ms`, intermediate `+1.0ms` VSync (`9.0ms`), Frame 2
  // targets `21.0ms` (barrier `12.0ms`), Frame 1 presents at `11.0ms`. Because `11.0ms` is inside
  // the barrier match window (`11.0ms + 2.0ms > 12.0ms`), the barrier stays armed and
  // `OnHardwareVsyncEdge(11.0ms)` wakes targeting `21.0ms`.
  {
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_, [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        });

    RunLoopUntil(zx::time(0) + zx::msec(4));
    vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(4));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(12),
                                        {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntil(zx::time(0) + zx::msec(8));
    vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(8));
    scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(8));
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], zx::time(0) + zx::msec(12));

    // Intermediate `+1.0ms` VSync at `9.0ms`; Frame 2 requests `21.0ms` -> barrier at `12.0ms`.
    RunLoopUntil(zx::time(0) + zx::msec(9));
    vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(9));
    scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(21),
                                        {.session_id = kSessionId, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), zx::time(0) + zx::msec(12));

    // Frame 1 presents at `11.0ms` -> barrier preserved, `OnHardwareVsyncEdge(11.0ms)` wakes
    // targeting `21.0ms`.
    RunLoopUntil(zx::time(0) + zx::msec(11));
    vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(11));
    DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(10), zx::time(0) + zx::msec(11));
    EXPECT_EQ(scheduler->next_wakeup(), zx::time(0) + zx::msec(12));
    scheduler->OnHardwareVsyncEdge(zx::time(0) + zx::msec(11));
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(rendered_targets[1], zx::time(0) + zx::msec(21));
  }

  // Subcase 2a (AI A3): Interval growth (`4.00ms` -> `4.05ms`) presenting early at `base + 5.90ms`
  // (`5.90ms + 2.025ms = 7.925ms <= 8.00ms`, below `match_threshold = 5.975ms`) cancels and
  // re-arms instead of stranding the `base + 8.00ms` barrier.
  {
    const zx::time base = zx::time(0) + zx::msec(40);
    RunLoopUntil(base);
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        },
        {.last_vsync_time = base + zx::msec(4)});

    RunLoopUntil(base + zx::msec(4));
    scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                        {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);

    RunLoopUntil(base + zx::msec(5));
    scheduler->ScheduleUpdateForSession(base + zx::msec(16),
                                        {.session_id = kSessionId, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(8));

    RunLoopUntil(base + zx::usec(5900));
    vsync_timing_->set_vsync_interval(zx::usec(4050));
    vsync_timing_->set_last_vsync_time(base + zx::usec(5900));
    DeliverPresent(pending_present_cb, base + zx::usec(5500), base + zx::usec(5900));
    EXPECT_NE(scheduler->next_wakeup(), base + zx::msec(8));
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::usec(5900) + zx::usec(4050) * 2);
  }

  // Subcase 2b (AI A3): Intermediate `-0.5ms` VSync (`base + 7.5ms`) with Frame 1 targeting
  // `base + 12.0ms` presenting early at `base + 9.75ms` (`9.75ms + 2.0ms <= 12.0ms`) cancels and
  // re-arms instead of stranding the `base + 12.0ms` barrier.
  {
    const zx::time base = zx::time(0) + zx::msec(80);
    RunLoopUntil(base);
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        },
        {.last_vsync_time = base + zx::msec(4)});

    RunLoopUntil(base + zx::msec(4));
    scheduler->ScheduleUpdateForSession(base + zx::msec(12),
                                        {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntil(base + zx::msec(8));
    vsync_timing_->set_last_vsync_time(base + zx::msec(8));
    scheduler->OnHardwareVsyncEdge(base + zx::msec(8));
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);
    EXPECT_EQ(rendered_targets[0], base + zx::msec(12));

    // Intermediate `-0.5ms` VSync (`base + 7.5ms` modeled via `last_vsync_time`); Frame 2 targets
    // `base + 19.5ms` -> arms barrier at `base + 12.0ms`.
    vsync_timing_->set_last_vsync_time(base + zx::usec(7500));
    scheduler->ScheduleUpdateForSession(base + zx::usec(19500),
                                        {.session_id = kSessionId, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(12));

    // Frame 1 presents early at `base + 9.75ms` (`9.75ms + 2.0ms <= 12.0ms`) -> barrier cancels
    // and re-arms onto the future barrier at `base + 17.75ms` (for target `base + 21.75ms`).
    RunLoopUntil(base + zx::usec(9750));
    vsync_timing_->set_last_vsync_time(base + zx::usec(9750));
    DeliverPresent(pending_present_cb, base + zx::usec(9500), base + zx::usec(9750));
    EXPECT_NE(scheduler->next_wakeup(), base + zx::msec(12));
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::usec(17750));
  }

  // Subcase 3 (AI A3): 1x-VRR (`min_vsync_multiple = 1`) armed paced barrier cancels on
  // `kTimeDropped` instead of remaining armed until fallback.
  {
    const zx::time base = zx::time(0) + zx::msec(120);
    RunLoopUntil(base);
    std::vector<zx::time> rendered_targets;
    std::optional<FramePresentedCallback> pending_present_cb;
    auto scheduler = CreateConstantOffsetScheduler(
        vsync_timing_,
        [&](auto, zx::time presentation_time, FramePresentedCallback cb) {
          rendered_targets.push_back(presentation_time);
          pending_present_cb = std::move(cb);
        },
        {
            .vsync_interval = zx::msec(4),
            .min_vsync_multiple = 1,
            .last_vsync_time = base + zx::msec(4),
            .static_vsync_offset = zx::msec(2),
            .mode = SchedulingMode::kVrr,
        });

    RunLoopUntil(base + zx::msec(4));
    scheduler->ScheduleUpdateForSession(base + zx::msec(8),
                                        {.session_id = kSessionId, .present_id = 1},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 1u);

    // Grow interval to `6ms` so `earliest_target = base + 10ms > base + 8ms` arms a 1x-VRR paced
    // barrier at `base + 8ms`, then drop Frame 1 at `base + 6ms`.
    RunLoopUntil(base + zx::msec(5));
    vsync_timing_->set_vsync_interval(zx::msec(6));
    scheduler->ScheduleUpdateForSession(base + zx::msec(10),
                                        {.session_id = kSessionId, .present_id = 2},
                                        /*squashable=*/true, /*schedule_asap=*/true);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(8));

    RunLoopUntil(base + zx::msec(6));
    DeliverPresent(pending_present_cb, kTimeDropped, kTimeDropped);
    EXPECT_EQ(scheduler->next_wakeup(), base + zx::msec(6));
    RunLoopUntilIdle();
    ASSERT_EQ(rendered_targets.size(), 2u);
    EXPECT_EQ(rendered_targets[1], base + zx::msec(10));
  }
}

TEST_F(FrameSchedulerTest, SetVsyncTimingSwitchesActiveInterval) {
  auto timing_120hz = std::make_shared<VsyncTiming>();
  timing_120hz->set_vsync_interval(zx::usec(8333));
  timing_120hz->set_last_vsync_time(zx::time(0));

  auto timing_60hz = std::make_shared<VsyncTiming>();
  timing_60hz->set_vsync_interval(zx::usec(16667));
  timing_60hz->set_last_vsync_time(zx::time(0));

  scheduler_.SetVsyncTiming(timing_120hz);
  auto infos_120 = scheduler_.GetFuturePresentationInfos(zx::msec(50));
  ASSERT_GE(infos_120.size(), 2u);
  EXPECT_EQ(infos_120[1].presentation_time - infos_120[0].presentation_time, zx::usec(8333));

  scheduler_.SetVsyncTiming(timing_60hz);
  auto infos_60 = scheduler_.GetFuturePresentationInfos(zx::msec(50));
  ASSERT_GE(infos_60.size(), 2u);
  EXPECT_EQ(infos_60[1].presentation_time - infos_60[0].presentation_time, zx::usec(16667));
}

TEST_F(FrameSchedulerTest, SetVsyncTimingReschedulesPendingSessionUpdateEarlierAndLater) {
  constexpr SessionId kSessionId = 1;
  // Use 32 ms vs 16 ms intervals so both intervals exceed `WindowedFramePredictor`'s initial
  // default frame duration (9 ms) and produce distinct next-VSync targets from t = 0.
  auto timing_slow = std::make_shared<VsyncTiming>();
  timing_slow->set_vsync_interval(zx::msec(32));
  timing_slow->set_last_vsync_time(zx::time(0));

  auto timing_fast = std::make_shared<VsyncTiming>();
  timing_fast->set_vsync_interval(zx::msec(16));
  timing_fast->set_last_vsync_time(zx::time(0));

  // Start at 32 ms and schedule a predicted session update for the next VSync.
  scheduler_.SetVsyncTiming(timing_slow);
  ScheduleUpdate(kSessionId, Now() + zx::msec(1));
  const std::optional<zx::time> wakeup_slow = scheduler_.next_wakeup();
  ASSERT_TRUE(wakeup_slow.has_value());

  // Same-pointer SetVsyncTiming() while a wakeup is pending is a no-op.
  scheduler_.SetVsyncTiming(timing_slow);
  EXPECT_EQ(scheduler_.next_wakeup(), wakeup_slow);

  // Switching 32 ms -> 16 ms moves `next_wakeup()` earlier and renders on the faster cadence.
  scheduler_.SetVsyncTiming(timing_fast);
  const std::optional<zx::time> wakeup_fast = scheduler_.next_wakeup();
  ASSERT_TRUE(wakeup_fast.has_value());
  EXPECT_LT(*wakeup_fast, *wakeup_slow);

  RunLoopUntil(*wakeup_fast);
  EXPECT_EQ(update_sessions_call_count_, 1u);
  ASSERT_TRUE(frame_presented_callback_.has_value());
  FireFramePresentedCallback();

  // Advance to a fresh cycle at 16 ms, schedule a future predicted update, then switch 16 ms ->
  // 32 ms. The earlier wakeup must be cancelled and moved later to the slower cadence.
  const zx::time base = Now() + zx::msec(32);
  RunLoopUntil(base);
  timing_fast->set_last_vsync_time(base);
  timing_slow->set_last_vsync_time(base);

  ScheduleUpdate(kSessionId, base + zx::msec(1));
  const std::optional<zx::time> second_wakeup_fast = scheduler_.next_wakeup();
  ASSERT_TRUE(second_wakeup_fast.has_value());

  scheduler_.SetVsyncTiming(timing_slow);
  const std::optional<zx::time> second_wakeup_slow = scheduler_.next_wakeup();
  ASSERT_TRUE(second_wakeup_slow.has_value());
  EXPECT_GT(*second_wakeup_slow, *second_wakeup_fast);

  RunLoopUntil(*second_wakeup_fast);
  EXPECT_EQ(update_sessions_call_count_, 1u);
  EXPECT_FALSE(frame_presented_callback_.has_value());

  RunLoopUntil(*second_wakeup_slow);
  EXPECT_EQ(update_sessions_call_count_, 2u);
  ASSERT_TRUE(frame_presented_callback_.has_value());
  FireFramePresentedCallback();
}

TEST_F(FrameSchedulerTest, SetVsyncTimingPreservesForceRenderContinuousAndDeferredWakeups) {
  auto timing_60hz = std::make_shared<VsyncTiming>();
  timing_60hz->set_vsync_interval(zx::msec(16));
  timing_60hz->set_last_vsync_time(zx::time(0));

  auto timing_120hz = std::make_shared<VsyncTiming>();
  timing_120hz->set_vsync_interval(zx::msec(8));
  timing_120hz->set_last_vsync_time(zx::time(0));

  // 1. Pending `ForceRenderFrame()` wakeup survives `SetVsyncTiming()`.
  scheduler_.SetVsyncTiming(timing_60hz);
  scheduler_.ForceRenderFrame();
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  scheduler_.SetVsyncTiming(timing_120hz);
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  RunLoopUntil(*scheduler_.next_wakeup());
  ASSERT_TRUE(frame_presented_callback_.has_value());
  FireFramePresentedCallback();

  // 2. Pending `SetRenderContinuously(true)` wakeup survives `SetVsyncTiming()`.
  scheduler_.SetRenderContinuously(true);
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  scheduler_.SetVsyncTiming(timing_60hz);
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  RunLoopUntil(*scheduler_.next_wakeup());
  ASSERT_TRUE(frame_presented_callback_.has_value());
  scheduler_.SetRenderContinuously(false);
  FireFramePresentedCallback();
  EXPECT_FALSE(scheduler_.next_wakeup().has_value());

  // 3. Deferred non-ASAP latched update (with no remaining `pending_present_requests_`) survives
  // `SetVsyncTiming()`.
  const zx::time base = Now() + zx::msec(32);
  RunLoopUntil(base);
  timing_60hz->set_last_vsync_time(base);
  timing_120hz->set_last_vsync_time(base);

  constexpr SessionId kSessionId = 1;
  const uint64_t updates_before_deferred = update_sessions_call_count_;
  ScheduleUpdate(kSessionId, base + zx::msec(1), /*squashable=*/true, /*schedule_asap=*/false);
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  RunLoopUntil(*scheduler_.next_wakeup());
  ASSERT_TRUE(frame_presented_callback_.has_value());

  // Latch a second non-ASAP update while frame 1 is still in flight so `deferred_render_` is set
  // and `pending_present_requests_` is drained.
  ScheduleUpdate(kSessionId, base + zx::msec(20), /*squashable=*/true, /*schedule_asap=*/false);
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  RunLoopUntil(*scheduler_.next_wakeup());
  EXPECT_EQ(update_sessions_call_count_, updates_before_deferred + 2u);

  // Frame 1 finishes presenting -> arms a predicted wakeup purely from `deferred_render_`.
  FireFramePresentedCallback();
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());

  // Switching timing must preserve the deferred wakeup and render frame 2 on the new cadence.
  timing_120hz->set_last_vsync_time(Now());
  scheduler_.SetVsyncTiming(timing_120hz);
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  RunLoopUntil(*scheduler_.next_wakeup());
  ASSERT_TRUE(frame_presented_callback_.has_value());
  FireFramePresentedCallback();

  // 4. Deferred future-ASAP latched update survives `SetVsyncTiming()`.
  const zx::time asap_base = Now() + zx::msec(32);
  RunLoopUntil(asap_base);
  timing_60hz->set_last_vsync_time(asap_base);
  timing_120hz->set_last_vsync_time(asap_base);
  scheduler_.SetVsyncTiming(timing_60hz);

  const uint64_t updates_before_asap = update_sessions_call_count_;
  ScheduleUpdate(kSessionId, asap_base + zx::msec(1), /*squashable=*/true, /*schedule_asap=*/true);
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  RunLoopUntil(*scheduler_.next_wakeup());
  ASSERT_TRUE(frame_presented_callback_.has_value());

  // Latch a future ASAP update while frame 1 is still in flight (midpoint fallback at +40ms
  // latches the update while +48ms is still in the future).
  ScheduleUpdate(kSessionId, asap_base + zx::msec(48), /*squashable=*/true, /*schedule_asap=*/true);
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  RunLoopUntil(asap_base + zx::msec(40));
  EXPECT_EQ(update_sessions_call_count_, updates_before_asap + 2u);

  // Present frame 1 -> arms a future-ASAP wakeup purely from `deferred_render_`.
  FireFramePresentedCallback();
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());

  scheduler_.SetVsyncTiming(timing_120hz);
  ASSERT_TRUE(scheduler_.next_wakeup().has_value());
  RunLoopUntil(asap_base + zx::msec(48));
  ASSERT_TRUE(frame_presented_callback_.has_value());
  FireFramePresentedCallback();
}

TEST_F(FrameSchedulerTest, SetVsyncTimingSwitchesSchedulingModeBetweenVrrAndFixedRate) {
  constexpr SessionId kSessionId = 1;
  auto vrr_timing = std::make_shared<VsyncTiming>();
  vrr_timing->set_vsync_interval(zx::usec(4167));  // 240 Hz TE grid
  vrr_timing->set_min_vsync_multiple(2);           // 120 Hz min_frame_interval (8334 us)
  vrr_timing->set_last_vsync_time(zx::time(0));

  auto fixed_timing = std::make_shared<VsyncTiming>();
  fixed_timing->set_vsync_interval(zx::usec(16667));  // 60 Hz fixed rate
  fixed_timing->set_last_vsync_time(zx::time(0));

  uint32_t expected_present_count = 0;
  std::optional<FramePresentedCallback> pending_present_cb;
  DefaultFrameScheduler local_scheduler(
      std::make_unique<ConstantFramePredictor>(/*static_vsync_offset=*/zx::msec(2)));
  local_scheduler.Initialize(
      vrr_timing,
      /*update_sessions=*/[](auto&, auto) {},
      /*on_cpu_work_done=*/[]() {},
      /*on_frame_presented=*/[](auto, auto) {},
      /*render_scheduled_frame=*/
      [&](auto, auto, FramePresentedCallback cb) { pending_present_cb = std::move(cb); },
      SchedulingMode::kVrr,
      /*notify_expected_present=*/
      [&](zx::time, zx::duration) { ++expected_present_count; });

  // Initially in kVrr: GetFuturePresentationInfos respects min_frame_interval (8334 us), and
  // NotifyExpectedPresent forwards ASAP hints.
  auto vrr_infos = local_scheduler.GetFuturePresentationInfos(zx::msec(40));
  ASSERT_GE(vrr_infos.size(), 2u);
  EXPECT_EQ(vrr_infos[1].presentation_time - vrr_infos[0].presentation_time, zx::usec(8334));

  local_scheduler.NotifyExpectedPresent(kSessionId, Now() + zx::msec(10), zx::usec(8334),
                                        /*schedule_asap=*/true);
  EXPECT_EQ(expected_present_count, 1u);

  // Switch kVrr -> kFixedRate with a scheduled update pending: updates
  // GetFuturePresentationInfos(), reschedules ComputeNextWakeup() to fixed-rate cadence, and gates
  // off NotifyExpectedPresent().
  local_scheduler.ScheduleUpdateForSession(Now() + zx::msec(1), {kSessionId, 1},
                                           /*squashable=*/true, /*schedule_asap=*/false);
  const std::optional<zx::time> vrr_wakeup = local_scheduler.next_wakeup();
  ASSERT_TRUE(vrr_wakeup.has_value());

  local_scheduler.SetVsyncTiming(fixed_timing, SchedulingMode::kFixedRate);
  const std::optional<zx::time> fixed_wakeup = local_scheduler.next_wakeup();
  ASSERT_TRUE(fixed_wakeup.has_value());
  EXPECT_GT(*fixed_wakeup, *vrr_wakeup);

  auto fixed_infos = local_scheduler.GetFuturePresentationInfos(zx::msec(50));
  ASSERT_GE(fixed_infos.size(), 2u);
  EXPECT_EQ(fixed_infos[1].presentation_time - fixed_infos[0].presentation_time, zx::usec(16667));

  local_scheduler.NotifyExpectedPresent(kSessionId, Now() + zx::msec(20), zx::usec(16667),
                                        /*schedule_asap=*/true);
  EXPECT_EQ(expected_present_count, 1u);

  // Render the fixed-rate frame, then switch kFixedRate -> kVrr while the frame is in flight to
  // verify VrrSchedulingPolicy receives the in-flight frame state cleanly.
  RunLoopUntil(*fixed_wakeup);
  ASSERT_TRUE(pending_present_cb.has_value());
  vrr_timing->set_last_vsync_time(Now());
  local_scheduler.SetVsyncTiming(vrr_timing, SchedulingMode::kVrr);

  (*pending_present_cb)(Timestamps{
      .render_done_time = Now(),
      .actual_presentation_time = Now(),
  });
  pending_present_cb.reset();

  auto vrr_infos_after = local_scheduler.GetFuturePresentationInfos(zx::msec(40));
  ASSERT_GE(vrr_infos_after.size(), 2u);
  EXPECT_EQ(vrr_infos_after[1].presentation_time - vrr_infos_after[0].presentation_time,
            zx::usec(8334));

  local_scheduler.NotifyExpectedPresent(kSessionId, Now() + zx::msec(10), zx::usec(8334),
                                        /*schedule_asap=*/true);
  EXPECT_EQ(expected_present_count, 2u);
}

TEST_F(FrameSchedulerTest, ReportsLazyInspectProperties) {
  inspect::Inspector inspector;
  std::optional<DefaultFrameScheduler> local_scheduler;
  local_scheduler.emplace(
      std::make_unique<WindowedFramePredictor>(DefaultFrameScheduler::kMinPredictedFrameDuration,
                                               DefaultFrameScheduler::kInitialRenderDuration,
                                               DefaultFrameScheduler::kInitialUpdateDuration),
      inspector.GetRoot().CreateChild("FrameScheduler"));

  std::optional<zx::time> last_target_presentation_time;
  std::optional<FramePresentedCallback> pending_present_cb;
  local_scheduler->Initialize(
      vsync_timing_,
      /*update_sessions*/ [](auto&, auto) {},
      /*on_cpu_work_done*/ [] {},
      /*on_frame_presented*/ [](const auto&, auto) {},
      /*render_scheduled_frame*/
      [&](uint64_t frame_number, zx::time presentation_time, FramePresentedCallback callback) {
        ASSERT_FALSE(pending_present_cb.has_value());
        last_target_presentation_time = presentation_time;
        pending_present_cb = std::move(callback);
      },
      SchedulingMode::kFixedRate);

  auto read_inspector = [&] -> std::optional<inspect::Hierarchy> {
    auto result = fpromise::run_single_threaded(inspect::ReadFromInspector(inspector));
    if (!result.is_ok()) {
      ADD_FAILURE() << "ReadFromInspector failed";
      return std::nullopt;
    }
    return result.take_value();
  };
  auto read_vmo = [&] -> std::optional<inspect::Hierarchy> {
    auto result = inspect::ReadFromVmo(inspector.DuplicateVmo());
    if (!result.is_ok()) {
      ADD_FAILURE() << "ReadFromVmo failed";
      return std::nullopt;
    }
    return result.take_value();
  };
  auto get_uint = [](const inspect::Hierarchy* node,
                     const std::string& name) -> std::optional<uint64_t> {
    if (!node) {
      return std::nullopt;
    }
    const auto* prop = node->node().get_property<inspect::UintPropertyValue>(name);
    if (!prop) {
      return std::nullopt;
    }
    return prop->value();
  };

  // Initially: `most_recent_frame_number` is in the VMO, while the three lazy properties are
  // absent from the VMO and reported as 0 directly on `FrameScheduler` in `ReadFromInspector()`
  // with no `FrameSchedulerStats` child node.
  {
    const std::optional<inspect::Hierarchy> vmo = read_vmo();
    ASSERT_TRUE(vmo.has_value());
    const inspect::Hierarchy* vmo_node = vmo->GetByPath({"FrameScheduler"});
    ASSERT_NE(vmo_node, nullptr);
    EXPECT_EQ(get_uint(vmo_node, "most_recent_frame_number"), 1u);
    EXPECT_EQ(get_uint(vmo_node, "wakeups_without_rendering"), std::nullopt);
    EXPECT_EQ(get_uint(vmo_node, "last_successful_update_start_time"), std::nullopt);
    EXPECT_EQ(get_uint(vmo_node, "last_successful_target_presentation_time"), std::nullopt);
    EXPECT_EQ(vmo_node->GetByPath({"FrameSchedulerStats"}), nullptr);

    const std::optional<inspect::Hierarchy> full = read_inspector();
    ASSERT_TRUE(full.has_value());
    const inspect::Hierarchy* full_node = full->GetByPath({"FrameScheduler"});
    ASSERT_NE(full_node, nullptr);
    EXPECT_EQ(get_uint(full_node, "most_recent_frame_number"), 1u);
    EXPECT_EQ(get_uint(full_node, "wakeups_without_rendering"), 0u);
    EXPECT_EQ(get_uint(full_node, "last_successful_update_start_time"), 0u);
    EXPECT_EQ(get_uint(full_node, "last_successful_target_presentation_time"), 0u);
    EXPECT_EQ(full_node->GetByPath({"FrameSchedulerStats"}), nullptr);
  }

  constexpr SessionId kSessionId = 1;

  // After rendering a frame: `last_successful_update_start_time` updates while
  // `last_successful_target_presentation_time` and `wakeups_without_rendering` stay 0.
  local_scheduler->ScheduleUpdateForSession(
      zx::time(0), {.session_id = kSessionId, .present_id = GetNextPresentId()},
      /*squashable=*/true, /*schedule_asap=*/false);
  const std::optional<zx::time> frame1_wakeup = local_scheduler->next_wakeup();
  ASSERT_TRUE(frame1_wakeup.has_value());
  ASSERT_GT(frame1_wakeup->get(), 0);
  RunLoopUntil(*frame1_wakeup);
  ASSERT_TRUE(pending_present_cb.has_value());
  ASSERT_TRUE(last_target_presentation_time.has_value());
  const zx::time frame1_update_start = Now();
  const zx::time frame1_target = *last_target_presentation_time;
  ASSERT_GT(frame1_target.get(), 0);

  {
    const std::optional<inspect::Hierarchy> vmo = read_vmo();
    ASSERT_TRUE(vmo.has_value());
    const inspect::Hierarchy* vmo_node = vmo->GetByPath({"FrameScheduler"});
    ASSERT_NE(vmo_node, nullptr);
    EXPECT_EQ(get_uint(vmo_node, "wakeups_without_rendering"), std::nullopt);
    EXPECT_EQ(get_uint(vmo_node, "last_successful_update_start_time"), std::nullopt);
    EXPECT_EQ(get_uint(vmo_node, "last_successful_target_presentation_time"), std::nullopt);

    const std::optional<inspect::Hierarchy> full = read_inspector();
    ASSERT_TRUE(full.has_value());
    const inspect::Hierarchy* full_node = full->GetByPath({"FrameScheduler"});
    ASSERT_NE(full_node, nullptr);
    EXPECT_EQ(get_uint(full_node, "last_successful_update_start_time"),
              static_cast<uint64_t>(frame1_update_start.get()));
    EXPECT_EQ(get_uint(full_node, "last_successful_target_presentation_time"), 0u);
    EXPECT_EQ(get_uint(full_node, "wakeups_without_rendering"), 0u);
  }

  // After `FramePresentedCallback` with `render_done_time != kTimeDropped`:
  // `last_successful_target_presentation_time` updates to that frame's `target_presentation_time`.
  (*pending_present_cb)(Timestamps{
      .render_done_time = Now(),
      .actual_presentation_time = Now(),
  });
  pending_present_cb.reset();

  {
    const std::optional<inspect::Hierarchy> full = read_inspector();
    ASSERT_TRUE(full.has_value());
    const inspect::Hierarchy* full_node = full->GetByPath({"FrameScheduler"});
    ASSERT_NE(full_node, nullptr);
    EXPECT_EQ(get_uint(full_node, "last_successful_update_start_time"),
              static_cast<uint64_t>(frame1_update_start.get()));
    EXPECT_EQ(get_uint(full_node, "last_successful_target_presentation_time"),
              static_cast<uint64_t>(frame1_target.get()));
    EXPECT_EQ(get_uint(full_node, "wakeups_without_rendering"), 0u);
  }

  // After a wakeup with no updates: `wakeups_without_rendering` increments while
  // `last_successful_update_start_time` stays unchanged.
  local_scheduler->ScheduleUpdateForSession(
      Now() + vsync_timing_->vsync_interval(),
      {.session_id = kSessionId, .present_id = GetNextPresentId()}, /*squashable=*/true,
      /*schedule_asap=*/false);
  const std::optional<zx::time> empty_wakeup = local_scheduler->next_wakeup();
  ASSERT_TRUE(empty_wakeup.has_value());
  ASSERT_GT(*empty_wakeup, frame1_update_start);
  local_scheduler->RemoveSession(kSessionId);
  RunLoopUntil(*empty_wakeup);
  EXPECT_FALSE(pending_present_cb.has_value());

  {
    const std::optional<inspect::Hierarchy> full = read_inspector();
    ASSERT_TRUE(full.has_value());
    const inspect::Hierarchy* full_node = full->GetByPath({"FrameScheduler"});
    ASSERT_NE(full_node, nullptr);
    EXPECT_EQ(get_uint(full_node, "wakeups_without_rendering"), 1u);
    EXPECT_EQ(get_uint(full_node, "last_successful_update_start_time"),
              static_cast<uint64_t>(frame1_update_start.get()));
    EXPECT_EQ(get_uint(full_node, "last_successful_target_presentation_time"),
              static_cast<uint64_t>(frame1_target.get()));
  }

  // After `FramePresentedCallback` with `render_done_time == kTimeDropped`:
  // `last_successful_update_start_time` updates while `last_successful_target_presentation_time`
  // stays at the prior frame's value.
  local_scheduler->ScheduleUpdateForSession(
      Now() + vsync_timing_->vsync_interval(),
      {.session_id = kSessionId, .present_id = GetNextPresentId()}, /*squashable=*/true,
      /*schedule_asap=*/false);
  const std::optional<zx::time> frame2_wakeup = local_scheduler->next_wakeup();
  ASSERT_TRUE(frame2_wakeup.has_value());
  ASSERT_GT(*frame2_wakeup, frame1_update_start);
  RunLoopUntil(*frame2_wakeup);
  ASSERT_TRUE(pending_present_cb.has_value());
  ASSERT_TRUE(last_target_presentation_time.has_value());
  ASSERT_NE(*last_target_presentation_time, frame1_target);
  const zx::time frame2_update_start = Now();
  (*pending_present_cb)(Timestamps{
      .render_done_time = kTimeDropped,
      .actual_presentation_time = kTimeDropped,
  });
  pending_present_cb.reset();

  {
    const std::optional<inspect::Hierarchy> vmo = read_vmo();
    ASSERT_TRUE(vmo.has_value());
    const inspect::Hierarchy* vmo_node = vmo->GetByPath({"FrameScheduler"});
    ASSERT_NE(vmo_node, nullptr);
    EXPECT_EQ(get_uint(vmo_node, "most_recent_frame_number"), 2u);
    EXPECT_EQ(get_uint(vmo_node, "wakeups_without_rendering"), std::nullopt);
    EXPECT_EQ(get_uint(vmo_node, "last_successful_update_start_time"), std::nullopt);
    EXPECT_EQ(get_uint(vmo_node, "last_successful_target_presentation_time"), std::nullopt);

    const std::optional<inspect::Hierarchy> full = read_inspector();
    ASSERT_TRUE(full.has_value());
    const inspect::Hierarchy* full_node = full->GetByPath({"FrameScheduler"});
    ASSERT_NE(full_node, nullptr);
    EXPECT_EQ(get_uint(full_node, "most_recent_frame_number"), 2u);
    EXPECT_EQ(get_uint(full_node, "last_successful_update_start_time"),
              static_cast<uint64_t>(frame2_update_start.get()));
    EXPECT_EQ(get_uint(full_node, "last_successful_target_presentation_time"),
              static_cast<uint64_t>(frame1_target.get()));
    EXPECT_EQ(get_uint(full_node, "wakeups_without_rendering"), 1u);
    EXPECT_EQ(full_node->GetByPath({"FrameSchedulerStats"}), nullptr);
  }

  // After destroying `DefaultFrameScheduler`: `ReadFromInspector()` succeeds without reading
  // `FrameScheduler`.
  local_scheduler.reset();
  {
    const std::optional<inspect::Hierarchy> full = read_inspector();
    ASSERT_TRUE(full.has_value());
    EXPECT_EQ(full->GetByPath({"FrameScheduler"}), nullptr);
  }
}

class ScopedGfxTracing {
 public:
  ScopedGfxTracing() {
    fixture_set_up_with_categories(kNoAttachToThread, TRACE_BUFFERING_MODE_ONESHOT,
                                   /*buffer_size=*/size_t{256} * 1024, {"gfx"});
    fixture_initialize_and_start_tracing();
  }

  ~ScopedGfxTracing() {
    Stop();
    fixture_tear_down();
  }

  void Stop() {
    if (!stopped_) {
      fixture_stop_and_terminate_tracing();
      stopped_ = true;
    }
  }

 private:
  bool stopped_ = false;
};

bool HasFramePresentedFlowStep(const fbl::Vector<trace::Record>& records, SessionId session_id,
                               PresentId present_id) {
  const trace_flow_id_t expected_id = SESSION_TRACE_ID(session_id, present_id);
  return std::ranges::any_of(records, [expected_id](const trace::Record& record) {
    if (record.type() != trace::RecordType::kEvent) {
      return false;
    }
    const trace::Record::Event& event = record.GetEvent();
    return event.type() == trace::EventType::kFlowStep && event.category == "gfx" &&
           event.name == "scenic_session_present/frame_presented" &&
           event.data.GetFlowStep().id == expected_id;
  });
}

TEST_F(FrameSchedulerTest, SkippedOnlyFrameDoesNotInvokeOnFramePresented) {
  constexpr SessionId kSkippedSession = 1;
  scheduler_.SetSessionSkipsOnFramePresented(kSkippedSession);

  ASSERT_NO_FATAL_FAILURE(ScheduleRenderAndPresent({kSkippedSession}));
  EXPECT_EQ(last_sessions_to_update_.count(kSkippedSession), 1u);
  EXPECT_EQ(on_frame_presented_call_count_, 0u);
  EXPECT_EQ(scheduler_.GetPresentCountForTest(kSkippedSession), 0u);
}

TEST_F(FrameSchedulerTest, MixedFrameReportsOnlyNotifiedSession) {
  constexpr SessionId kSkippedSession = 1;
  constexpr SessionId kNotifiedSession = 2;
  scheduler_.SetSessionSkipsOnFramePresented(kSkippedSession);

  ASSERT_NO_FATAL_FAILURE(ScheduleRenderAndPresent({kSkippedSession, kNotifiedSession}));
  EXPECT_EQ(on_frame_presented_call_count_, 1u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  EXPECT_EQ(last_latched_times_.count(kSkippedSession), 0u);
  ASSERT_EQ(last_latched_times_.count(kNotifiedSession), 1u);
  EXPECT_EQ(last_latched_times_.at(kNotifiedSession).size(), 1u);
  EXPECT_EQ(scheduler_.GetPresentCountForTest(kSkippedSession), 0u);
  EXPECT_EQ(scheduler_.GetPresentCountForTest(kNotifiedSession), 0u);
}

TEST_F(FrameSchedulerTest, RemoveSessionClearsSkipFlag) {
  constexpr SessionId kSkippedSession = 1;
  scheduler_.SetSessionSkipsOnFramePresented(kSkippedSession);

  // `FlatlandPresenterImpl::RemoveSession()` schedules a teardown cleanup present under the removed
  // session ID right after `FrameScheduler::RemoveSession()`. Clearing the flag ensures that
  // cleanup present is no longer treated as skipped and keeps
  // `sessions_skipping_on_frame_presented_` bounded.
  scheduler_.RemoveSession(kSkippedSession);
  ASSERT_NO_FATAL_FAILURE(ScheduleRenderAndPresent({kSkippedSession}));
  EXPECT_EQ(on_frame_presented_call_count_, 1u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  ASSERT_EQ(last_latched_times_.count(kSkippedSession), 1u);
  EXPECT_EQ(last_latched_times_.at(kSkippedSession).size(), 1u);
}

TEST_F(FrameSchedulerTest, SkippedOnlyFrameWithGfxTracingEmitsFlowStepWithoutOnFramePresented) {
  ScopedGfxTracing tracing;
  ASSERT_TRUE(TRACE_CATEGORY_ENABLED("gfx"));

  constexpr SessionId kSkippedSession = 1;
  scheduler_.SetSessionSkipsOnFramePresented(kSkippedSession);

  ASSERT_NO_FATAL_FAILURE(ScheduleRenderAndPresent({kSkippedSession}));
  ASSERT_EQ(last_sessions_to_update_.count(kSkippedSession), 1u);
  const PresentId skipped_present_id = last_sessions_to_update_.at(kSkippedSession);
  EXPECT_EQ(on_frame_presented_call_count_, 0u);
  EXPECT_EQ(scheduler_.GetPresentCountForTest(kSkippedSession), 0u);

  tracing.Stop();
  fbl::Vector<trace::Record> records;
  ASSERT_TRUE(fixture_read_records(&records));
  EXPECT_TRUE(HasFramePresentedFlowStep(records, kSkippedSession, skipped_present_id));
}

TEST_F(FrameSchedulerTest, MixedFrameWithGfxTracingReportsOnlyNotifiedSessionAndEmitsFlowSteps) {
  ScopedGfxTracing tracing;
  ASSERT_TRUE(TRACE_CATEGORY_ENABLED("gfx"));

  constexpr SessionId kSkippedSession = 1;
  constexpr SessionId kNotifiedSession = 2;
  scheduler_.SetSessionSkipsOnFramePresented(kSkippedSession);

  ASSERT_NO_FATAL_FAILURE(ScheduleRenderAndPresent({kSkippedSession, kNotifiedSession}));
  ASSERT_EQ(last_sessions_to_update_.count(kSkippedSession), 1u);
  ASSERT_EQ(last_sessions_to_update_.count(kNotifiedSession), 1u);
  const PresentId skipped_present_id = last_sessions_to_update_.at(kSkippedSession);
  const PresentId notified_present_id = last_sessions_to_update_.at(kNotifiedSession);

  EXPECT_EQ(on_frame_presented_call_count_, 1u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  EXPECT_EQ(last_latched_times_.count(kSkippedSession), 0u);
  ASSERT_EQ(last_latched_times_.count(kNotifiedSession), 1u);
  EXPECT_EQ(last_latched_times_.at(kNotifiedSession).size(), 1u);
  EXPECT_EQ(scheduler_.GetPresentCountForTest(kSkippedSession), 0u);
  EXPECT_EQ(scheduler_.GetPresentCountForTest(kNotifiedSession), 0u);

  tracing.Stop();
  fbl::Vector<trace::Record> records;
  ASSERT_TRUE(fixture_read_records(&records));
  EXPECT_TRUE(HasFramePresentedFlowStep(records, kSkippedSession, skipped_present_id));
  EXPECT_TRUE(HasFramePresentedFlowStep(records, kNotifiedSession, notified_present_id));
}

TEST_F(FrameSchedulerTest,
       SignalPresentedUpToDrainsDroppedAndPresentedFramesAndClearsScratchBuffer) {
  constexpr SessionId kSession1 = 1;
  constexpr SessionId kSession2 = 2;

  // Frame 1: both sessions update, frame is dropped so `latched_updates_` retains it.
  ASSERT_NO_FATAL_FAILURE(ScheduleRenderAndPresent(
      {kSession1, kSession2},
      Timestamps{.render_done_time = kTimeDropped, .actual_presentation_time = kTimeDropped}));
  EXPECT_EQ(on_frame_presented_call_count_, 0u);

  // Frame 2: both sessions update again, frame is presented so one `SignalPresentedUpTo()` call
  // drains both frames and updates the scratch buffer in place.
  ASSERT_NO_FATAL_FAILURE(ScheduleRenderAndPresent({kSession1, kSession2}));
  EXPECT_EQ(on_frame_presented_call_count_, 1u);
  EXPECT_EQ(last_latched_times_.size(), 2u);
  ASSERT_EQ(last_latched_times_.count(kSession1), 1u);
  EXPECT_EQ(last_latched_times_.at(kSession1).size(), 2u);
  ASSERT_EQ(last_latched_times_.count(kSession2), 1u);
  EXPECT_EQ(last_latched_times_.at(kSession2).size(), 2u);

  // Frame 3: only session 1 updates; the cleared scratch buffer must not report session 2 or
  // overwrite session 1 with a stale entry.
  ASSERT_NO_FATAL_FAILURE(ScheduleRenderAndPresent({kSession1}));
  EXPECT_EQ(on_frame_presented_call_count_, 2u);
  EXPECT_EQ(last_latched_times_.size(), 1u);
  ASSERT_EQ(last_latched_times_.count(kSession1), 1u);
  EXPECT_EQ(last_latched_times_.at(kSession1).size(), 1u);
}

}  // namespace
}  // namespace scheduling::test
