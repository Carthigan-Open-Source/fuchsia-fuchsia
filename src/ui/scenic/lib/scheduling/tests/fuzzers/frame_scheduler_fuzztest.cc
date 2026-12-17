// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-testing/test_loop.h>
#include <lib/async/default.h>

#include <limits>
#include <utility>

#include <fuzzer/FuzzedDataProvider.h>
#include <gtest/gtest.h>

#include "src/ui/scenic/lib/scheduling/constant_frame_predictor.h"
#include "src/ui/scenic/lib/scheduling/default_frame_scheduler.h"

namespace scheduling::test {

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* Data, size_t Size) {
  // Fuzz FrameScheduler against fuzz timing input. The expectation is that all
  // tasks can be posted to the loop and run, and the FrameScheduler will not crash.
  FuzzedDataProvider fuzzed_data(Data, Size);

  async::TestLoop test_loop;
  async_set_default_dispatcher(test_loop.dispatcher());
  // Sanity check the default dispatcher has been set.
  EXPECT_EQ(async_get_default_dispatcher(), test_loop.dispatcher());

  // Fuzz vsync and prediction times.
  zx::time last_vsync_time = zx::time(fuzzed_data.ConsumeIntegral<zx_time_t>());
  zx::duration vsync_interval = zx::msec(fuzzed_data.ConsumeIntegral<zx_time_t>());

  // Negative values here indicates programming or driver bug and are not interesting to fuzz.
  if (last_vsync_time.get() < 0 || vsync_interval.get() <= 0)
    return 0;

  zx::duration constant_prediction_offset = zx::msec(fuzzed_data.ConsumeIntegral<zx_time_t>());
  zx::time schedule_present_time = zx::time(fuzzed_data.ConsumeIntegral<zx_time_t>());

  const bool is_vrr = fuzzed_data.ConsumeBool();
  // Set up DefaultFrameScheduler.
  auto vsync_timing = std::make_shared<VsyncTiming>();
  vsync_timing->set_vsync_interval(vsync_interval);
  vsync_timing->set_last_vsync_time(last_vsync_time);
  if (is_vrr) {
    vsync_timing->set_min_vsync_multiple(fuzzed_data.ConsumeIntegralInRange<int64_t>(1, 16));
  }

  DefaultFrameScheduler frame_scheduler(
      std::make_unique<ConstantFramePredictor>(constant_prediction_offset));

  FramePresentedCallback pending_present_cb;
  frame_scheduler.Initialize(
      vsync_timing,
      /*update_sessions=*/[](auto&, auto) {},
      /*on_cpu_work_done=*/[] {},
      /*on_frame_presented=*/[](const auto&, auto) {},
      /*render_scheduled_frame=*/
      [&pending_present_cb](auto frame_number, auto presentation_time,
                            FramePresentedCallback callback) {
        pending_present_cb = std::move(callback);
      },
      is_vrr ? SchedulingMode::kVrr : SchedulingMode::kFixedRate);

  const bool squashable = fuzzed_data.ConsumeBool();
  const bool schedule_asap = fuzzed_data.ConsumeBool();
  const zx::time second_present_time = zx::time(fuzzed_data.ConsumeIntegral<zx_time_t>());
  const bool second_squashable = fuzzed_data.ConsumeBool();
  const bool second_schedule_asap = fuzzed_data.ConsumeBool();
  const bool drop_frame = fuzzed_data.ConsumeBool();
  const zx::duration present_delay = zx::msec(fuzzed_data.ConsumeIntegralInRange<int64_t>(0, 100));
  const zx::duration prediction_span =
      zx::duration(fuzzed_data.ConsumeIntegralInRange<zx_duration_t>(
          0, std::numeric_limits<zx_duration_t>::max()));

  const SessionId client_id = 5;
  frame_scheduler.ScheduleUpdateForSession(schedule_present_time, {client_id, 1}, squashable,
                                           schedule_asap);

  if (const auto next = frame_scheduler.next_wakeup();
      next.has_value() && *next >= test_loop.Now() && *next < zx::time::infinite()) {
    test_loop.RunUntil(*next);
  } else {
    test_loop.RunUntilIdle();
  }

  // Schedule a second update and query future presentation infos while the first frame may be in
  // flight, exercising VRR `min_vsync_multiple` constraints.
  frame_scheduler.ScheduleUpdateForSession(second_present_time,
                                           {.session_id = client_id, .present_id = 2},
                                           second_squashable, second_schedule_asap);
  (void)frame_scheduler.GetFuturePresentationInfos(prediction_span);

  if (pending_present_cb) {
    if (test_loop.Now() <= zx::time::infinite() - present_delay) {
      test_loop.RunFor(present_delay);
    }
    const zx::time present_time = drop_frame ? kTimeDropped : test_loop.Now();
    auto cb = std::move(pending_present_cb);
    pending_present_cb = nullptr;
    cb(Timestamps{.render_done_time = present_time, .actual_presentation_time = present_time});
    (void)frame_scheduler.GetFuturePresentationInfos(prediction_span);
    test_loop.RunUntilIdle();
  }

  return 0;
}

}  // namespace scheduling::test
