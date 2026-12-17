// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/default_frame_scheduler.h"

#include <lib/async/cpp/time.h>
#include <lib/async/default.h>
#include <lib/syslog/cpp/log_level.h>
#include <lib/syslog/cpp/log_settings.h>
#include <lib/syslog/cpp/macros.h>

#include <map>
#include <unordered_map>
#include <vector>

#include <gmock/gmock.h>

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
  EXPECT_EQ(prediction_calls, 0u);
  RunLoopUntil(vsync_1);
  EXPECT_FALSE(presented_callback);

  // Should wake 1ms after V_1 (`V_1 + 1ms`), leaving full headroom for V_2.
  const zx::time expected_wakeup = vsync_1 + zx::msec(1);
  EXPECT_EQ(local_scheduler.next_wakeup(), expected_wakeup);
  RunLoopUntil(expected_wakeup);
  ASSERT_TRUE(presented_callback);
  EXPECT_EQ(captured_presentation_time, vsync_2);
  EXPECT_EQ(captured_render_time, expected_wakeup);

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

// Configures `vsync_timing` for a 240Hz-like 4ms TE grid with 2x (8ms) `min_frame_interval` and
// initializes a `DefaultFrameScheduler` with a 2ms constant render offset.
std::unique_ptr<DefaultFrameScheduler> CreateVrrFastTeScheduler(
    const std::shared_ptr<VsyncTiming>& vsync_timing, RenderScheduledFrame render_fn) {
  vsync_timing->set_vsync_interval(zx::msec(4));
  vsync_timing->set_min_vsync_multiple(2);
  vsync_timing->set_last_vsync_time(zx::time(0));

  auto scheduler = std::make_unique<DefaultFrameScheduler>(
      std::make_unique<ConstantFramePredictor>(/*static_vsync_offset=*/zx::msec(2)));
  scheduler->Initialize(
      vsync_timing,
      /*update_sessions=*/[](auto&, auto) {},
      /*on_cpu_work_done=*/[]() {},
      /*on_frame_presented=*/[](auto, auto) {}, /*render_scheduled_frame=*/std::move(render_fn),
      SchedulingMode::kVrr);
  return scheduler;
}

TEST_F(FrameSchedulerTest, VrrFastTeGrid_EnforcesMinFrameIntervalAndShiftsTeParityOnLatePresent) {
  constexpr SessionId kSessionId1 = 1;
  constexpr SessionId kSessionId2 = 2;

  std::vector<zx::time> rendered_targets;
  std::optional<FramePresentedCallback> pending_present_cb;
  auto vrr_scheduler = CreateVrrFastTeScheduler(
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
  auto vrr_scheduler = CreateVrrFastTeScheduler(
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
  auto vrr_scheduler = CreateVrrFastTeScheduler(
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
  //    `earliest_allowed_vsync_time` (36ms > 32ms) at 25ms still paces wakeup to 1ms after the
  //    preceding TE tick (33ms) rather than waking immediately at 25ms.
  RunLoopUntil(zx::time(0) + zx::msec(24));
  vsync_timing_->set_last_vsync_time(zx::time(0) + zx::msec(24));
  DeliverPresent(pending_present_cb, zx::time(0) + zx::msec(23), zx::time(0) + zx::msec(24));
  RunLoopUntil(zx::time(0) + zx::msec(25));
  vrr_scheduler->ScheduleUpdateForSession(zx::time(0) + zx::msec(36), {kSessionId1, 3},
                                          /*squashable=*/true, /*schedule_asap=*/true);
  EXPECT_EQ(vrr_scheduler->next_wakeup(), zx::time(0) + zx::msec(33));
  RunLoopUntil(zx::time(0) + zx::msec(33));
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
  // 20.835ms target and pace post-VSync (4 * kTeInterval + 1ms = 17.668ms) instead of waking
  // immediately at 8.334ms and presenting early.
  RunLoopUntil(zx::time(0) + 2 * kTeInterval);
  vsync_timing_->set_last_vsync_time(zx::time(0) + 2 * kTeInterval);
  DeliverPresent(pending_present_cb, zx::time(0) + zx::usec(7500), zx::time(0) + 2 * kTeInterval);
  ASSERT_TRUE(vrr_scheduler->next_wakeup().has_value());
  EXPECT_GT(*vrr_scheduler->next_wakeup(), zx::time(0) + 2 * kTeInterval);
  EXPECT_EQ(*vrr_scheduler->next_wakeup(), zx::time(0) + 4 * kTeInterval + zx::msec(1));
  RunLoopUntilIdle();
  EXPECT_EQ(rendered_targets.size(), 1u);

  RunLoopUntil(zx::time(0) + 4 * kTeInterval + zx::msec(1));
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
    // (`base + 30ms`), rendering immediately at `base + 10ms` instead of sleeping until
    // `base + 21ms`.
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
  EXPECT_EQ(*higher_asap_wakeup, base + 3 * interval + zx::msec(1));

  ScheduleUpdate(kLowerSessionId, base + 2 * interval, /*squashable=*/true,
                 /*schedule_asap=*/true);
  const std::optional<zx::time> lower_asap_wakeup = scheduler_.next_wakeup();
  ASSERT_TRUE(lower_asap_wakeup.has_value());
  EXPECT_EQ(*lower_asap_wakeup, base + interval + zx::msec(1));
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
  // sleeping until `5 * kTeInterval + 1ms`.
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
      CreateVrrFastTeScheduler(vsync_timing_, [&](auto, zx::time, FramePresentedCallback cb) {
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

}  // namespace
}  // namespace scheduling::test
