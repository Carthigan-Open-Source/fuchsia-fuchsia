// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/frame_scheduling_policy.h"

#include <lib/zx/time.h>

#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/ui/scenic/lib/scheduling/constant_frame_predictor.h"
#include "src/ui/scenic/lib/scheduling/fixed_rate_scheduling_policy.h"
#include "src/ui/scenic/lib/scheduling/vrr_scheduling_policy.h"
#include "src/ui/scenic/lib/scheduling/vsync_timing.h"

namespace scheduling::test {
namespace {

class RecordingFramePredictor final : public FramePredictor {
 public:
  explicit RecordingFramePredictor(zx::duration static_vsync_offset)
      : inner_(static_vsync_offset) {}

  PredictedTimes GetPrediction(PredictionRequest request) const override {
    return inner_.GetPrediction(request);
  }

  void ReportRenderDuration(zx::duration time_to_render) override {
    render_durations_.push_back(time_to_render);
    inner_.ReportRenderDuration(time_to_render);
  }

  void ReportUpdateDuration(zx::duration time_to_update) override {
    update_durations_.push_back(time_to_update);
    inner_.ReportUpdateDuration(time_to_update);
  }

  const std::vector<zx::duration>& render_durations() const { return render_durations_; }
  const std::vector<zx::duration>& update_durations() const { return update_durations_; }

 private:
  ConstantFramePredictor inner_;
  std::vector<zx::duration> render_durations_;
  std::vector<zx::duration> update_durations_;
};

// Test policy whose ASAP and predicted results are directly controlled to test
// `FrameSchedulingPolicy::ComputeNextWakeup()` arbitration and tie-breaking.
class StubSchedulingPolicy final : public FrameSchedulingPolicy {
 public:
  StubSchedulingPolicy(ScheduledFrameTimes asap_times, ScheduledFrameTimes predicted_times)
      : asap_times_(asap_times), predicted_times_(predicted_times) {}

  void SetVsyncTiming(std::shared_ptr<const VsyncTiming> vsync_timing) override {}
  std::unique_ptr<FramePredictor> TakeFramePredictor() override { return nullptr; }

  std::vector<FuturePresentationInfo> GetFuturePresentationInfos(
      zx::time now, zx::duration requested_prediction_span) const override {
    return {};
  }

  void OnFrameRenderStarted(zx::time target_presentation_time) override {}
  bool OnFramePresented(const PresentedFrameInfo& info) override { return false; }
  bool ShouldForwardExpectedPresent(bool schedule_asap) const override { return false; }
  void ReportUpdateDuration(zx::duration time_to_update) override {}
  void ReportRenderDuration(zx::duration time_to_render) override {}

 protected:
  ScheduledFrameTimes ComputeAsapTargetAndWakeup(
      zx::time now, zx::time requested_presentation_time) const override {
    return asap_times_;
  }

  ScheduledFrameTimes ComputePredictedTargetAndWakeup(
      zx::time now, zx::time requested_presentation_time) const override {
    return predicted_times_;
  }

 private:
  ScheduledFrameTimes asap_times_;
  ScheduledFrameTimes predicted_times_;
};

TEST(WakeupCandidatesTest, AddAsapAndAddPredictedKeepMinimumInBothOrders) {
  const zx::time early(100);
  const zx::time late(500);

  {
    WakeupCandidates candidates;
    EXPECT_TRUE(candidates.empty());
    candidates.AddAsap(early);
    candidates.AddAsap(late);
    EXPECT_EQ(candidates.asap_requested_time, early);
    EXPECT_FALSE(candidates.predicted_requested_time.has_value());
    EXPECT_FALSE(candidates.empty());
  }
  {
    WakeupCandidates candidates;
    candidates.AddAsap(late);
    candidates.AddAsap(early);
    EXPECT_EQ(candidates.asap_requested_time, early);
  }
  {
    WakeupCandidates candidates;
    candidates.AddPredicted(early);
    candidates.AddPredicted(late);
    EXPECT_EQ(candidates.predicted_requested_time, early);
    EXPECT_FALSE(candidates.asap_requested_time.has_value());
    EXPECT_FALSE(candidates.empty());
  }
  {
    WakeupCandidates candidates;
    candidates.AddPredicted(late);
    candidates.AddPredicted(early);
    EXPECT_EQ(candidates.predicted_requested_time, early);
  }
}

TEST(FrameSchedulingPolicyTest, ComputeNextWakeupBreaksEqualWakeupTiesByTarget) {
  const zx::time wakeup(100);
  const zx::time earlier_target(200);
  const zx::time later_target(300);

  WakeupCandidates both;
  both.AddAsap(zx::time(10));
  both.AddPredicted(zx::time(20));

  // Predicted wins equal-wakeup tie when its target is earlier.
  {
    StubSchedulingPolicy policy(
        /*asap_times=*/{.wakeup_time = wakeup, .target_presentation_time = later_target},
        /*predicted_times=*/{.wakeup_time = wakeup, .target_presentation_time = earlier_target});
    const ScheduledFrameTimes result = policy.ComputeNextWakeup(zx::time(0), both);
    EXPECT_EQ(result.wakeup_time, wakeup);
    EXPECT_EQ(result.target_presentation_time, earlier_target);
  }

  // ASAP wins equal-wakeup tie when its target is earlier.
  {
    StubSchedulingPolicy policy(
        /*asap_times=*/{.wakeup_time = wakeup, .target_presentation_time = earlier_target},
        /*predicted_times=*/{.wakeup_time = wakeup, .target_presentation_time = later_target});
    const ScheduledFrameTimes result = policy.ComputeNextWakeup(zx::time(0), both);
    EXPECT_EQ(result.wakeup_time, wakeup);
    EXPECT_EQ(result.target_presentation_time, earlier_target);
  }
}

TEST(FrameSchedulingPolicyTest, ComputeNextWakeupPrefersEarlierWakeupOverEarlierTarget) {
  const zx::time earlier_wakeup(100);
  const zx::time later_wakeup(150);
  const zx::time earlier_target(200);
  const zx::time later_target(300);

  WakeupCandidates both;
  both.AddAsap(zx::time(10));
  both.AddPredicted(zx::time(20));

  // ASAP has earlier wakeup and later target: ASAP must win.
  {
    StubSchedulingPolicy policy(
        /*asap_times=*/{.wakeup_time = earlier_wakeup, .target_presentation_time = later_target},
        /*predicted_times=*/{
            .wakeup_time = later_wakeup,
            .target_presentation_time = earlier_target,
        });
    const ScheduledFrameTimes result = policy.ComputeNextWakeup(zx::time(0), both);
    EXPECT_EQ(result.wakeup_time, earlier_wakeup);
    EXPECT_EQ(result.target_presentation_time, later_target);
  }

  // Predicted has earlier wakeup and later target: predicted must win.
  {
    StubSchedulingPolicy policy(
        /*asap_times=*/{.wakeup_time = later_wakeup, .target_presentation_time = earlier_target},
        /*predicted_times=*/{
            .wakeup_time = earlier_wakeup,
            .target_presentation_time = later_target,
        });
    const ScheduledFrameTimes result = policy.ComputeNextWakeup(zx::time(0), both);
    EXPECT_EQ(result.wakeup_time, earlier_wakeup);
    EXPECT_EQ(result.target_presentation_time, later_target);
  }
}

TEST(FrameSchedulingPolicyTest, ComputeNextWakeupBarrierTieAndOverduePreemption) {
  WakeupCandidates both;
  both.AddAsap(zx::time(0) + zx::msec(8));
  both.AddPredicted(zx::time(0));

  // Direct tie check: deterministic predicted timer beats VSync-edge barrier sharing the same
  // `(effective_wakeup_time(), target_presentation_time)` and clears `vsync_edge_barrier`.
  {
    StubSchedulingPolicy policy(
        /*asap_times=*/
        {
            .wakeup_time = zx::time(0) + zx::msec(24),
            .target_presentation_time = zx::time(0) + zx::msec(32),
            .vsync_edge_barrier = VsyncEdgeBarrier{.edge_time = zx::time(0) + zx::msec(16)},
        },
        /*predicted_times=*/{
            .wakeup_time = zx::time(0) + zx::msec(16),
            .target_presentation_time = zx::time(0) + zx::msec(32),
        });
    const ScheduledFrameTimes result = policy.ComputeNextWakeup(zx::time(0) + zx::msec(2), both);
    EXPECT_FALSE(result.vsync_edge_barrier.has_value());
    EXPECT_EQ(result.wakeup_time, zx::time(0) + zx::msec(16));
    EXPECT_EQ(result.target_presentation_time, zx::time(0) + zx::msec(32));
  }

  // Immediate predicted candidate with a later target (`wakeup = 5ms <= now`, `target = 12ms`)
  // preempts an overdue barrier (`barrier = 4ms <= now`, `target = 8ms`, `fallback = 6ms`) inside
  // `ComputeNextWakeup()` and clears `vsync_edge_barrier`.
  {
    auto vsync_timing = std::make_shared<VsyncTiming>();
    vsync_timing->set_vsync_interval(zx::msec(4));
    vsync_timing->set_last_vsync_time(zx::time(0));
    FixedRateSchedulingPolicy policy(vsync_timing,
                                     std::make_unique<ConstantFramePredictor>(zx::msec(7)));
    const ScheduledFrameTimes result = policy.ComputeNextWakeup(zx::time(0) + zx::msec(5), both);
    EXPECT_FALSE(result.vsync_edge_barrier.has_value());
    EXPECT_EQ(result.wakeup_time, zx::time(0) + zx::msec(5));
    EXPECT_EQ(result.target_presentation_time, zx::time(0) + zx::msec(12));
  }
}

TEST(FixedRateSchedulingPolicyTest, ReportsDistinctUpdateAndRenderDurations) {
  auto vsync_timing = std::make_shared<VsyncTiming>();
  auto predictor = std::make_unique<RecordingFramePredictor>(zx::msec(2));
  const RecordingFramePredictor* predictor_ptr = predictor.get();

  FixedRateSchedulingPolicy policy(vsync_timing, std::move(predictor));
  policy.ReportUpdateDuration(zx::usec(750));
  policy.ReportRenderDuration(zx::usec(3250));

  ASSERT_EQ(predictor_ptr->update_durations().size(), 1u);
  EXPECT_EQ(predictor_ptr->update_durations()[0], zx::usec(750));
  ASSERT_EQ(predictor_ptr->render_durations().size(), 1u);
  EXPECT_EQ(predictor_ptr->render_durations()[0], zx::usec(3250));
}

TEST(VrrSchedulingPolicyTest, ReportsDistinctUpdateAndRenderDurations) {
  auto vsync_timing = std::make_shared<VsyncTiming>();
  auto predictor = std::make_unique<RecordingFramePredictor>(zx::msec(2));
  const RecordingFramePredictor* predictor_ptr = predictor.get();

  VrrSchedulingPolicy policy(vsync_timing, std::move(predictor));
  policy.ReportUpdateDuration(zx::usec(750));
  policy.ReportRenderDuration(zx::usec(3250));

  ASSERT_EQ(predictor_ptr->update_durations().size(), 1u);
  EXPECT_EQ(predictor_ptr->update_durations()[0], zx::usec(750));
  ASSERT_EQ(predictor_ptr->render_durations().size(), 1u);
  EXPECT_EQ(predictor_ptr->render_durations()[0], zx::usec(3250));
}

TEST(VrrSchedulingPolicyTest, OnFramePresentedInvalidationMatrix) {
  auto vsync_timing = std::make_shared<VsyncTiming>();
  vsync_timing->set_vsync_interval(zx::msec(4));
  vsync_timing->set_min_vsync_multiple(2);  // min_frame_interval = 8ms
  vsync_timing->set_last_vsync_time(zx::time(0));

  VrrSchedulingPolicy policy(vsync_timing, std::make_unique<ConstantFramePredictor>(zx::msec(2)));

  // 1) Dropped frame with a pending wakeup: never invalidates and clears in-flight target.
  policy.OnFrameRenderStarted(zx::time(0) + zx::msec(8));
  EXPECT_FALSE(policy.OnFramePresented({
      .actual_presentation_time = std::nullopt,
      .pending_wakeup = ScheduledFrameTimes{.target_presentation_time = zx::time(0) + zx::msec(12)},
  }));

  // 2) Late present with no pending wakeup: returns false (nothing to cancel), while recording
  //    actual presentation time (`12ms`).
  policy.OnFrameRenderStarted(zx::time(0) + zx::msec(8));
  EXPECT_FALSE(policy.OnFramePresented({
      .actual_presentation_time = zx::time(0) + zx::msec(12),
      .pending_wakeup = std::nullopt,
  }));

  // 2b) Dropped frame after a non-zero presentation (`last_actual = 12ms`, earliest allowed
  //     `18ms`): must still return false even when pending target (`16ms`) < `18ms`.
  policy.OnFrameRenderStarted(zx::time(0) + zx::msec(16));
  EXPECT_FALSE(policy.OnFramePresented({
      .actual_presentation_time = std::nullopt,
      .pending_wakeup = ScheduledFrameTimes{.target_presentation_time = zx::time(0) + zx::msec(16)},
  }));

  // 3) On-time present with a valid pending wakeup (`28ms >= 20ms + 8ms - 2ms = 26ms`): preserved.
  policy.OnFrameRenderStarted(zx::time(0) + zx::msec(20));
  EXPECT_FALSE(policy.OnFramePresented({
      .actual_presentation_time = zx::time(0) + zx::msec(20),
      .pending_wakeup = ScheduledFrameTimes{.target_presentation_time = zx::time(0) + zx::msec(28)},
  }));

  // 3b) Boundary case where `pending_target == earliest_allowed_present_time`
  //     (`28ms == 22ms + 8ms - 2ms = 28ms`): strictly `<`, so preserved.
  policy.OnFrameRenderStarted(zx::time(0) + zx::msec(20));
  EXPECT_FALSE(policy.OnFramePresented({
      .actual_presentation_time = zx::time(0) + zx::msec(22),
      .pending_wakeup = ScheduledFrameTimes{.target_presentation_time = zx::time(0) + zx::msec(28)},
  }));

  // 4) Late present with a stale pending wakeup (`28ms < 24ms + 8ms - 2ms = 30ms`): invalidated.
  policy.OnFrameRenderStarted(zx::time(0) + zx::msec(20));
  EXPECT_TRUE(policy.OnFramePresented({
      .actual_presentation_time = zx::time(0) + zx::msec(24),
      .pending_wakeup = ScheduledFrameTimes{.target_presentation_time = zx::time(0) + zx::msec(28)},
  }));
}

TEST(FixedRateSchedulingPolicyTest, IgnoresMinVsyncMultipleAcrossOperations) {
  auto vsync_timing = std::make_shared<VsyncTiming>();
  vsync_timing->set_vsync_interval(zx::msec(4));
  vsync_timing->set_min_vsync_multiple(2);  // Would enforce 8ms spacing on VRR.
  vsync_timing->set_last_vsync_time(zx::time(0));

  FixedRateSchedulingPolicy policy(vsync_timing,
                                   std::make_unique<ConstantFramePredictor>(zx::msec(2)));

  // `GetFuturePresentationInfos()` spaces slots by raw `vsync_interval` (4ms), not 8ms.
  const auto infos = policy.GetFuturePresentationInfos(zx::time(0), zx::msec(15));
  ASSERT_GE(infos.size(), 3u);
  EXPECT_EQ(infos[0].presentation_time, zx::time(0) + zx::msec(4));
  EXPECT_EQ(infos[1].presentation_time, zx::time(0) + zx::msec(8));
  EXPECT_EQ(infos[2].presentation_time, zx::time(0) + zx::msec(12));

  // `OnFrameRenderStarted()` / `OnFramePresented()` do not enforce `min_frame_interval` or
  // invalidate pending wakeups even after a late presentation.
  policy.OnFrameRenderStarted(zx::time(0) + zx::msec(4));
  const ScheduledFrameTimes during_flight =
      policy.ComputeNextWakeup(zx::time(0) + zx::msec(5), WakeupCandidates::Asap(zx::time(0)));
  EXPECT_EQ(during_flight.target_presentation_time, zx::time(0) + zx::msec(8));
  EXPECT_EQ(during_flight.wakeup_time, zx::time(0) + zx::msec(5));

  EXPECT_FALSE(policy.OnFramePresented({
      .actual_presentation_time = zx::time(0) + zx::msec(8),
      .pending_wakeup = ScheduledFrameTimes{.target_presentation_time = zx::time(0) + zx::msec(12)},
  }));

  // Subsequent ASAP and predicted wakeups still land on the next 4ms tick (`12ms`), not `16ms`.
  vsync_timing->set_last_vsync_time(zx::time(0) + zx::msec(8));
  const ScheduledFrameTimes after_asap =
      policy.ComputeNextWakeup(zx::time(0) + zx::msec(9), WakeupCandidates::Asap(zx::time(0)));
  EXPECT_EQ(after_asap.target_presentation_time, zx::time(0) + zx::msec(12));
  const ScheduledFrameTimes after_predicted =
      policy.ComputeNextWakeup(zx::time(0) + zx::msec(9), WakeupCandidates::Predicted(zx::time(0)));
  EXPECT_EQ(after_predicted.target_presentation_time, zx::time(0) + zx::msec(12));
}

TEST(FrameSchedulingPolicyTest, InfinitePredictionSpanAtNonZeroNowReturnsEightEntries) {
  auto vsync_timing = std::make_shared<VsyncTiming>();
  vsync_timing->set_vsync_interval(zx::msec(4));
  vsync_timing->set_min_vsync_multiple(2);
  vsync_timing->set_last_vsync_time(zx::time(0) + zx::msec(100));

  const zx::time now = zx::time(0) + zx::msec(101);

  FixedRateSchedulingPolicy fixed_policy(vsync_timing,
                                         std::make_unique<ConstantFramePredictor>(zx::msec(2)));
  const auto fixed_infos = fixed_policy.GetFuturePresentationInfos(now, zx::duration::infinite());
  EXPECT_EQ(fixed_infos.size(), 8u);

  VrrSchedulingPolicy vrr_policy(vsync_timing,
                                 std::make_unique<ConstantFramePredictor>(zx::msec(2)));
  const auto vrr_infos = vrr_policy.GetFuturePresentationInfos(now, zx::duration::infinite());
  EXPECT_EQ(vrr_infos.size(), 8u);
}

}  // namespace
}  // namespace scheduling::test
