// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/frame_stats.h"

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/executor.h>
#include <lib/fit/defer.h>
#include <lib/fpromise/bridge.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/inspect/testing/cpp/inspect.h>
#include <lib/zx/time.h>

#include <map>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/real_loop_fixture.h"
#include "src/lib/testing/loop_fixture/test_loop_fixture.h"

namespace scheduling {
namespace test {

using inspect::Hierarchy;
using inspect::Node;
using testing::AllOf;
using testing::IsEmpty;
using testing::SizeIs;
using testing::UnorderedElementsAre;

constexpr char kFrameStatsNodeName[] = "FrameStatsTest";

// Note: this is following |garnet/public/lib/inspect/tests/reader_unittest.cc|
// to trigger execution of a LazyStringProperty.
class FrameStatsTest : public gtest::RealLoopFixture {
 public:
  FrameStatsTest() : inspector_(), executor_(dispatcher()) {}

  void SchedulePromise(fpromise::pending_task promise) {
    executor_.schedule_task(std::move(promise));
  }

  // Helper function for test boiler plate.
  fpromise::result<Hierarchy> ReadInspect() {
    fpromise::result<Hierarchy> ret;
    SchedulePromise(
        inspect::ReadFromInspector(inspector_).then([&](fpromise::result<inspect::Hierarchy>& val) {
          ret = std::move(val);
        }));
    RunLoopUntil([&] { return ret.is_ok() || ret.is_error(); });
    return ret;
  }

 protected:
  inspect::Inspector inspector_;

 private:
  async::Executor executor_;
};

namespace {

// Struct which contains pointers to nodes/properties read from the inspect::Hierarchy
// reported by FrameStats.
struct FrameStatsHierarchyPointers {
  bool AllPointersPopulated() {
    return entire_history && recent_frames && recent_delayed_frames &&
           entire_history_props.total_frame_count && entire_history_props.delayed_frame_count &&
           entire_history_props.dropped_frame_count && frame_history_minutes_ago &&
           frame_history_total;
  }

  const inspect::Hierarchy* entire_history = nullptr;
  const inspect::Hierarchy* recent_frames = nullptr;
  const inspect::Hierarchy* recent_delayed_frames = nullptr;

  struct {
    const inspect::UintPropertyValue* total_frame_count = nullptr;
    const inspect::UintPropertyValue* delayed_frame_count = nullptr;
    const inspect::UintPropertyValue* dropped_frame_count = nullptr;
  } entire_history_props;

  const inspect::Hierarchy* frame_history_minutes_ago = nullptr;
  const inspect::Hierarchy* frame_history_total = nullptr;
};

struct FrameHistoryEntryProperties {
  std::optional<const inspect::DoublePropertyValue*> average_frames_per_second = std::nullopt;
  const inspect::IntPropertyValue* delayed_rendered_frames = nullptr;
  const inspect::IntPropertyValue* delayed_frame_render_time_ns = nullptr;
  const inspect::IntPropertyValue* dropped_frames = nullptr;
  const inspect::IntPropertyValue* rendered_frames = nullptr;
  const inspect::IntPropertyValue* render_time_ns = nullptr;
  const inspect::IntPropertyValue* total_frames = nullptr;
  const inspect::UintPropertyValue* minute_key = nullptr;

  bool AllPointersPopulated() {
    return average_frames_per_second.has_value() && delayed_rendered_frames &&
           delayed_frame_render_time_ns && dropped_frames && rendered_frames && render_time_ns &&
           total_frames && minute_key;
  }

  static FrameHistoryEntryProperties FromHierarchy(const inspect::Hierarchy* hierarchy) {
    ZX_ASSERT(hierarchy);
    FrameHistoryEntryProperties ret;
    {
      const auto& properties = hierarchy->node().properties();
      if (std::find_if(properties.begin(), properties.end(),
                       [&](const inspect::PropertyValue& val) {
                         return val.name() == "average_frames_per_second";
                       }) != properties.end()) {
        ret.average_frames_per_second =
            hierarchy->node().get_property<inspect::DoublePropertyValue>(
                "average_frames_per_second");
      }
    }
    ret.delayed_rendered_frames =
        hierarchy->node().get_property<inspect::IntPropertyValue>("delayed_rendered_frames");
    ret.delayed_frame_render_time_ns =
        hierarchy->node().get_property<inspect::IntPropertyValue>("delayed_frame_render_time_ns");
    ret.dropped_frames =
        hierarchy->node().get_property<inspect::IntPropertyValue>("dropped_frames");
    ret.rendered_frames =
        hierarchy->node().get_property<inspect::IntPropertyValue>("rendered_frames");
    ret.render_time_ns =
        hierarchy->node().get_property<inspect::IntPropertyValue>("render_time_ns");
    ret.total_frames = hierarchy->node().get_property<inspect::IntPropertyValue>("total_frames");
    ret.minute_key = hierarchy->node().get_property<inspect::UintPropertyValue>("minute_key");
    return ret;
  }
};

// Returns a newly-populated FrameStatsHierarchyPointers struct.
FrameStatsHierarchyPointers GetFrameStatsHierarchyPointers(inspect::Hierarchy* root) {
  const std::string kEntireHistoryName = "0 - Entire History";
  const std::string kRecentFramesName = "1 - Recent Frame Stats (times in ms)";
  const std::string kRecentDelayedFramesName = "2 - Recent Delayed Frame Stats (times in ms)";
  const std::string kTotalFrameCount = "Total Frame Count";
  const std::string kDelayedFrameCount = "Delayed Frame Count (missed VSYNC)";
  const std::string kDroppedFrameCount = "Dropped Frame Count";
  const std::string kFrameHistory = "frame_history";
  const std::string kFrameHistoryMinutesAgo = "minutes_ago";
  const std::string kFrameHistoryTotal = "total";

  FrameStatsHierarchyPointers ret;
  ret.entire_history = root->GetByPath({kFrameStatsNodeName, kEntireHistoryName});
  ret.recent_frames = root->GetByPath({kFrameStatsNodeName, kRecentFramesName});
  ret.recent_delayed_frames = root->GetByPath({kFrameStatsNodeName, kRecentDelayedFramesName});

  if (ret.entire_history) {
    ret.entire_history_props.total_frame_count =
        ret.entire_history->node().get_property<inspect::UintPropertyValue>(kTotalFrameCount);

    ret.entire_history_props.delayed_frame_count =
        ret.entire_history->node().get_property<inspect::UintPropertyValue>(kDelayedFrameCount);

    ret.entire_history_props.dropped_frame_count =
        ret.entire_history->node().get_property<inspect::UintPropertyValue>(kDroppedFrameCount);
  }

  ret.frame_history_minutes_ago =
      root->GetByPath({kFrameStatsNodeName, kFrameHistory, kFrameHistoryMinutesAgo});
  ret.frame_history_total =
      root->GetByPath({kFrameStatsNodeName, kFrameHistory, kFrameHistoryTotal});

  return ret;
}

struct MetricCounts {
  uint32_t log_rare_event_count = 0;
  uint32_t log_latch_to_actual_presentation_count = 0;
  uint32_t log_render_time_count = 0;
  uint64_t on_time_bucket_count = 0;
  uint64_t dropped_bucket_count = 0;
  uint64_t delayed_bucket_count = 0;
  uint64_t render_time_bucket_count = 0;
  std::map<cobalt_registry::ScenicLatchToActualPresentationMigratedMetricDimensionFrameStatus,
           std::map<uint32_t, uint64_t>>
      last_latch_to_actual_presentation_buckets;
  std::map<uint32_t, uint64_t> last_render_time_buckets;
};
class MockMetrics final : public metrics::Metrics {
 public:
  explicit MockMetrics(MetricCounts* counts) : counts_(counts) {}

  void LogRareEvent(cobalt_registry::ScenicRareEventMigratedMetricDimensionEvent event) override {
    counts_->log_rare_event_count += 1;
  }

  void LogLatchToActualPresentation(
      cobalt_registry::ScenicLatchToActualPresentationMigratedMetricDimensionFrameStatus
          frame_status,
      std::vector<fuchsia_metrics::HistogramBucket> histogram) override {
    counts_->log_latch_to_actual_presentation_count += 1;
    auto& last_buckets = counts_->last_latch_to_actual_presentation_buckets[frame_status];
    last_buckets.clear();
    EXPECT_FALSE(histogram.empty());
    uint64_t total_count = 0;
    for (const auto& bucket : histogram) {
      total_count += bucket.count();
      last_buckets[bucket.index()] += bucket.count();
    }
    using FrameStatus =
        cobalt_registry::ScenicLatchToActualPresentationMigratedMetricDimensionFrameStatus;
    if (frame_status == FrameStatus::OnTime) {
      counts_->on_time_bucket_count += total_count;
    } else if (frame_status == FrameStatus::Dropped) {
      counts_->dropped_bucket_count += total_count;
    } else if (frame_status == FrameStatus::Delayed) {
      counts_->delayed_bucket_count += total_count;
    }
  }

  void LogRenderTime(std::vector<fuchsia_metrics::HistogramBucket> histogram) override {
    counts_->log_render_time_count += 1;
    counts_->last_render_time_buckets.clear();
    EXPECT_FALSE(histogram.empty());
    for (const auto& bucket : histogram) {
      counts_->render_time_bucket_count += bucket.count();
      counts_->last_render_time_buckets[bucket.index()] += bucket.count();
    }
  }

 private:
  MetricCounts* counts_;
};

}  // anonymous namespace

TEST_F(FrameStatsTest, SmokeTest_TriggerLazyStringProperties) {
  FrameStats stats(inspector_.GetRoot().CreateChild(kFrameStatsNodeName), nullptr);

  auto root = ReadInspect().take_value();

  auto pointers = GetFrameStatsHierarchyPointers(&root);
  ASSERT_TRUE(pointers.AllPointersPopulated());
  EXPECT_EQ(pointers.entire_history->node().properties().size(), 5U);
  EXPECT_EQ(pointers.recent_frames->node().properties().size(), 4U);
  EXPECT_EQ(pointers.recent_delayed_frames->node().properties().size(), 4U);
}

TEST_F(FrameStatsTest, SmokeTest_DummyTimestamps) {
  FrameStats stats(inspector_.GetRoot().CreateChild(kFrameStatsNodeName), nullptr);

  const zx::duration vsync_interval = zx::msec(16);
  FrameStats::Timestamps frame_times = {
      .latch_point_time = zx::time(0) + zx::msec(4),
      .render_start_time = zx::time(0) + zx::msec(6),
      .render_done_time = zx::time(0) + zx::msec(12),
      .target_presentation_time = zx::time(0) + vsync_interval,
      .actual_presentation_time = zx::time(0) + vsync_interval,
  };
  for (int i = 0; i < 200; i++) {
    stats.RecordFrame(frame_times, vsync_interval);

    frame_times.latch_point_time += vsync_interval;
    frame_times.render_start_time += vsync_interval;
    frame_times.render_done_time += vsync_interval;
    frame_times.target_presentation_time += vsync_interval;
    frame_times.actual_presentation_time += vsync_interval;
  }

  FrameStats::Timestamps dropped_times = {.latch_point_time = zx::time(0) + zx::msec(4),
                                          .render_start_time = zx::time(0) + zx::msec(6),
                                          .render_done_time = zx::time(0) + zx::msec(12),
                                          .target_presentation_time = zx::time(0) + vsync_interval,
                                          .actual_presentation_time = kTimeDropped};
  for (int i = 0; i < 30; i++) {
    stats.RecordFrame(dropped_times, vsync_interval);

    dropped_times.latch_point_time += vsync_interval;
    dropped_times.render_start_time += vsync_interval;
    dropped_times.render_done_time += vsync_interval;
    dropped_times.target_presentation_time += vsync_interval;
  }

  FrameStats::Timestamps delayed_times = {.latch_point_time = zx::time(0) + zx::msec(1),
                                          .render_start_time = zx::time(0) + zx::msec(6),
                                          .render_done_time = zx::time(0) + zx::msec(22),
                                          .target_presentation_time = zx::time(0) + vsync_interval,
                                          .actual_presentation_time = zx::time(0) + zx::msec(32)};
  for (int i = 0; i < 20; i++) {
    stats.RecordFrame(delayed_times, vsync_interval);

    delayed_times.latch_point_time = delayed_times.actual_presentation_time + zx::msec(1);
    delayed_times.render_start_time = delayed_times.actual_presentation_time + zx::msec(6);
    delayed_times.render_done_time = delayed_times.actual_presentation_time + zx::msec(22);
    delayed_times.target_presentation_time =
        delayed_times.actual_presentation_time + vsync_interval;
    delayed_times.actual_presentation_time += zx::msec(32);
  }

  auto root = ReadInspect().take_value();
  auto pointers = GetFrameStatsHierarchyPointers(&root);
  ASSERT_TRUE(pointers.AllPointersPopulated());
  EXPECT_EQ(250U, pointers.entire_history_props.total_frame_count->value());
  EXPECT_EQ(30U, pointers.entire_history_props.dropped_frame_count->value());
  EXPECT_EQ(20U, pointers.entire_history_props.delayed_frame_count->value());

  FrameHistoryEntryProperties props = FrameHistoryEntryProperties::FromHierarchy(
      pointers.frame_history_minutes_ago->GetByPath({"0"}));
  ASSERT_TRUE(props.AllPointersPopulated());
  EXPECT_EQ(250, props.total_frames->value());
  EXPECT_EQ(220, props.rendered_frames->value());
  EXPECT_EQ(30, props.dropped_frames->value());
  EXPECT_EQ(20, props.delayed_rendered_frames->value());
  // 200 frames took 12ms and 20 frames took 31ms (delayed)
  EXPECT_EQ(200 * zx::msec(12).to_nsecs() + 20 * zx::msec(31).to_nsecs(),
            props.render_time_ns->value());
  // The 20 31ms frames were the delayed ones.
  EXPECT_EQ(20 * zx::msec(31).to_nsecs(), props.delayed_frame_render_time_ns->value());
  EXPECT_TRUE(props.average_frames_per_second.has_value());
  EXPECT_EQ(220. / ((zx::msec(4) + vsync_interval * 199) / zx::sec(1)),
            (*props.average_frames_per_second)->value());

  props = FrameHistoryEntryProperties::FromHierarchy(pointers.frame_history_total);
  ASSERT_TRUE(props.AllPointersPopulated());
  EXPECT_EQ(250, props.total_frames->value());
  EXPECT_EQ(220, props.rendered_frames->value());
  EXPECT_EQ(30, props.dropped_frames->value());
  EXPECT_EQ(20, props.delayed_rendered_frames->value());
  // 200 frames took 12ms and 20 frames took 31ms (delayed)
  EXPECT_EQ(200 * zx::msec(12).to_nsecs() + 20 * zx::msec(31).to_nsecs(),
            props.render_time_ns->value());
  // The 20 31ms frames were the delayed ones.
  EXPECT_EQ(20 * zx::msec(31).to_nsecs(), props.delayed_frame_render_time_ns->value());
  EXPECT_TRUE(props.average_frames_per_second.has_value());
  EXPECT_EQ(220. / ((zx::msec(4) + vsync_interval * 199) / zx::sec(1)),
            (*props.average_frames_per_second)->value());
}

TEST_F(FrameStatsTest, HistoryPopulatedOverTime) {
  FrameStats stats(inspector_.GetRoot().CreateChild(kFrameStatsNodeName), nullptr);

  const zx::duration vsync_interval = zx::msec(16);
  FrameStats::Timestamps timestamps = {
      .latch_point_time = zx::time(0) + zx::msec(0),
      .render_start_time = zx::time(0) + zx::msec(2),
      .render_done_time = zx::time(0) + zx::msec(3),
      .target_presentation_time = zx::time(0) + vsync_interval,
      .actual_presentation_time = zx::time(0) + vsync_interval,
  };

  auto add_time = [&](zx::duration duration) {
    timestamps.latch_point_time += duration;
    timestamps.render_start_time += duration;
    timestamps.render_done_time += duration;
    timestamps.target_presentation_time += duration;
    timestamps.actual_presentation_time += duration;
  };

  stats.RecordFrame(timestamps, vsync_interval);

  {
    auto root = ReadInspect().take_value();
    auto pointers = GetFrameStatsHierarchyPointers(&root);
    ASSERT_TRUE(pointers.AllPointersPopulated());

    FrameHistoryEntryProperties props = FrameHistoryEntryProperties::FromHierarchy(
        pointers.frame_history_minutes_ago->GetByPath({"0"}));
    EXPECT_FALSE(props.AllPointersPopulated());
    EXPECT_EQ(1, props.total_frames->value());
    EXPECT_EQ(1, props.rendered_frames->value());
    EXPECT_EQ(0, props.dropped_frames->value());
    EXPECT_EQ(0, props.delayed_rendered_frames->value());
    EXPECT_EQ(vsync_interval.to_nsecs(), props.render_time_ns->value());
    EXPECT_EQ(0U, props.minute_key->value());
    // |latch_point_time| is at 0ms, which gives us 1 frame in 0ms. Since fps calculation for these
    // values is undefined, but may happen due to the timing of the inspect call and the minute
    // buckets, we skip reporting.
    EXPECT_FALSE(props.average_frames_per_second.has_value());

    props = FrameHistoryEntryProperties::FromHierarchy(pointers.frame_history_total);
    EXPECT_FALSE(props.AllPointersPopulated());
    EXPECT_EQ(1, props.total_frames->value());
    EXPECT_EQ(1, props.rendered_frames->value());
    EXPECT_EQ(0, props.dropped_frames->value());
    EXPECT_EQ(0, props.delayed_rendered_frames->value());
    EXPECT_EQ(vsync_interval.to_nsecs(), props.render_time_ns->value());
    EXPECT_EQ(0U, props.minute_key->value());
    EXPECT_FALSE(props.average_frames_per_second.has_value());
  }

  add_time(zx::min(1));
  stats.RecordFrame(timestamps, vsync_interval);
  add_time(zx::sec(30));
  stats.RecordFrame(timestamps, vsync_interval);

  {
    auto root = ReadInspect().take_value();
    auto pointers = GetFrameStatsHierarchyPointers(&root);
    ASSERT_TRUE(pointers.AllPointersPopulated());

    FrameHistoryEntryProperties props = FrameHistoryEntryProperties::FromHierarchy(
        pointers.frame_history_minutes_ago->GetByPath({"0"}));
    ASSERT_TRUE(props.AllPointersPopulated());
    EXPECT_EQ(2, props.total_frames->value());
    EXPECT_EQ(2, props.rendered_frames->value());
    EXPECT_EQ(0, props.dropped_frames->value());
    EXPECT_EQ(0, props.delayed_rendered_frames->value());
    EXPECT_EQ(2 * vsync_interval.to_nsecs(), props.render_time_ns->value());
    EXPECT_EQ(1U, props.minute_key->value());
    EXPECT_EQ(2. / (zx::sec(30) / zx::sec(1)), (*props.average_frames_per_second)->value());

    props = FrameHistoryEntryProperties::FromHierarchy(
        pointers.frame_history_minutes_ago->GetByPath({"1"}));
    ASSERT_TRUE(props.AllPointersPopulated());
    EXPECT_EQ(1, props.total_frames->value());
    EXPECT_EQ(1, props.rendered_frames->value());
    EXPECT_EQ(0, props.dropped_frames->value());
    EXPECT_EQ(0, props.delayed_rendered_frames->value());
    EXPECT_EQ(vsync_interval.to_nsecs(), props.render_time_ns->value());
    EXPECT_EQ(0U, props.minute_key->value());
    EXPECT_EQ(1. / (zx::min(1) / zx::sec(1)), (*props.average_frames_per_second)->value());

    props = FrameHistoryEntryProperties::FromHierarchy(pointers.frame_history_total);
    ASSERT_TRUE(props.AllPointersPopulated());
    EXPECT_EQ(3, props.total_frames->value());
    EXPECT_EQ(3, props.rendered_frames->value());
    EXPECT_EQ(0, props.dropped_frames->value());
    EXPECT_EQ(0, props.delayed_rendered_frames->value());
    EXPECT_EQ(3 * vsync_interval.to_nsecs(), props.render_time_ns->value());
    EXPECT_EQ(1U, props.minute_key->value());
    EXPECT_EQ(3. / ((zx::min(1) + zx::sec(30)) / zx::sec(1)),
              (*props.average_frames_per_second)->value());
  }

  const size_t kMinutesToRecord = 100;
  const int64_t kMaximumMinutes = 10;

  // Fill the whole buffer, causing minutes to get rotated out.
  for (size_t i = 0; i < kMinutesToRecord; i++) {
    add_time(zx::min(1));
    stats.RecordFrame(timestamps, vsync_interval);
  }

  {
    auto root = ReadInspect().take_value();
    auto pointers = GetFrameStatsHierarchyPointers(&root);
    ASSERT_TRUE(pointers.AllPointersPopulated());

    FrameHistoryEntryProperties props = FrameHistoryEntryProperties::FromHierarchy(
        pointers.frame_history_minutes_ago->GetByPath({"0"}));
    ASSERT_TRUE(props.AllPointersPopulated());
    EXPECT_EQ(1, props.total_frames->value());
    EXPECT_EQ(1, props.rendered_frames->value());
    EXPECT_EQ(0, props.dropped_frames->value());
    EXPECT_EQ(0, props.delayed_rendered_frames->value());
    EXPECT_EQ(vsync_interval.to_nsecs(), props.render_time_ns->value());
    EXPECT_EQ(kMinutesToRecord + 1, props.minute_key->value());
    EXPECT_EQ(1. / (zx::sec(30) / zx::sec(1)), (*props.average_frames_per_second)->value());

    props = FrameHistoryEntryProperties::FromHierarchy(pointers.frame_history_total);
    ASSERT_TRUE(props.AllPointersPopulated());
    EXPECT_EQ(kMaximumMinutes, props.total_frames->value());
    EXPECT_EQ(kMaximumMinutes, props.rendered_frames->value());
    EXPECT_EQ(0, props.dropped_frames->value());
    EXPECT_EQ(0, props.delayed_rendered_frames->value());
    EXPECT_EQ(kMaximumMinutes * vsync_interval.to_nsecs(), props.render_time_ns->value());
    EXPECT_EQ(kMinutesToRecord + 1, props.minute_key->value());
    EXPECT_EQ(static_cast<double>(kMaximumMinutes) /
                  (((zx::min(kMaximumMinutes - 1) + zx::sec(30)) / zx::sec(1))),
              (*props.average_frames_per_second)->value());
  }
}

class FrameStatsMetricsTest : public gtest::TestLoopFixture {};

TEST_F(FrameStatsMetricsTest, LogFrameTimes) {
  MetricCounts metric_counts;
  MockMetrics metrics(&metric_counts);
  FrameStats stats(Node(), &metrics);

  const zx::duration vsync_interval = zx::msec(16);
  FrameStats::Timestamps ontime_frame_times = {
      .latch_point_time = zx::time(0) + zx::msec(4),
      .render_start_time = zx::time(0) + zx::msec(6),
      .render_done_time = zx::time(0) + zx::msec(12),
      .target_presentation_time = zx::time(0) + vsync_interval,
      .actual_presentation_time = zx::time(0) + vsync_interval,
  };
  FrameStats::Timestamps dropped_frame_times = {
      .latch_point_time = zx::time(10) + zx::msec(4),
      .render_start_time = zx::time(10) + zx::msec(6),
      .render_done_time = zx::time(10) + zx::msec(12),
      .target_presentation_time = zx::time(10) + vsync_interval,
      .actual_presentation_time = kTimeDropped,
  };
  FrameStats::Timestamps delayed_frame_times = {
      .latch_point_time = zx::time(20) + zx::msec(4),
      .render_start_time = zx::time(20) + zx::msec(6),
      .render_done_time = zx::time(20) + zx::msec(22),
      .target_presentation_time = zx::time(20) + vsync_interval,
      .actual_presentation_time = zx::time(20) + zx::msec(32),
  };

  // No frame recorded. No logging needed.
  EXPECT_TRUE(RunLoopFor(FrameStats::kCobaltDataCollectionInterval));
  EXPECT_EQ(metric_counts.log_latch_to_actual_presentation_count, (uint32_t)0);
  EXPECT_EQ(metric_counts.log_render_time_count, (uint32_t)0);

  stats.RecordFrame(ontime_frame_times, vsync_interval);
  // Histograms will be flushed into Cobalt. One for on time latch to actual presentation time,
  // one for rendering times
  EXPECT_TRUE(RunLoopFor(FrameStats::kCobaltDataCollectionInterval));
  EXPECT_EQ(metric_counts.log_latch_to_actual_presentation_count, (uint32_t)1);
  EXPECT_EQ(metric_counts.log_render_time_count, (uint32_t)1);

  // Since histograms were emptied, there should be no additional cobalt call count.
  EXPECT_TRUE(RunLoopFor(FrameStats::kCobaltDataCollectionInterval));
  EXPECT_EQ(metric_counts.log_latch_to_actual_presentation_count, (uint32_t)1);
  EXPECT_EQ(metric_counts.log_render_time_count, (uint32_t)1);

  stats.RecordFrame(ontime_frame_times, vsync_interval);
  stats.RecordFrame(ontime_frame_times, vsync_interval);
  stats.RecordFrame(dropped_frame_times, vsync_interval);
  stats.RecordFrame(delayed_frame_times, vsync_interval);
  stats.RecordFrame(ontime_frame_times, vsync_interval);
  // Expect 4 histograms to be flushed into cobalt. One for rendering times,
  // three for latch to actual presentation times (for ontime, dropped and delayed).
  EXPECT_TRUE(RunLoopFor(FrameStats::kCobaltDataCollectionInterval));
  EXPECT_EQ(metric_counts.log_latch_to_actual_presentation_count, (uint32_t)(1 + 3));
  EXPECT_EQ(metric_counts.log_render_time_count, (uint32_t)(1 + 1));
  EXPECT_EQ(metric_counts.on_time_bucket_count, 4U);
  EXPECT_EQ(metric_counts.dropped_bucket_count, 1U);
  EXPECT_EQ(metric_counts.delayed_bucket_count, 1U);
  EXPECT_EQ(metric_counts.render_time_bucket_count, 6U);

  using FrameStatus =
      cobalt_registry::ScenicLatchToActualPresentationMigratedMetricDimensionFrameStatus;
  EXPECT_EQ(metric_counts.last_latch_to_actual_presentation_buckets[FrameStatus::OnTime],
            (std::map<uint32_t, uint64_t>{{25, 3}}));
  EXPECT_EQ(metric_counts.last_latch_to_actual_presentation_buckets[FrameStatus::Dropped],
            (std::map<uint32_t, uint64_t>{{141, 1}}));
  EXPECT_EQ(metric_counts.last_latch_to_actual_presentation_buckets[FrameStatus::Delayed],
            (std::map<uint32_t, uint64_t>{{57, 1}}));
}

TEST_F(FrameStatsMetricsTest, LinearBucketBoundaries) {
  MetricCounts metric_counts;
  MockMetrics metrics(&metric_counts);
  FrameStats stats(Node(), &metrics);

  const zx::duration vsync_interval = zx::msec(16);
  const zx::time base = zx::time(0) + zx::sec(1);
  auto record_render = [&](zx::duration render_dur) {
    stats.RecordFrame(
        {
            .latch_point_time = base,
            .render_start_time = base,
            .render_done_time = base + render_dur,
            .target_presentation_time = base + vsync_interval,
            .actual_presentation_time = base + vsync_interval,
        },
        vsync_interval);
  };

  // Floor = 0, num_buckets = 140, step_size = 5 (500us per bucket, after to_usecs() / 100).
  record_render(zx::usec(-100));   // underflow -> 0
  record_render(zx::usec(0));      // [0, 5) -> 1
  record_render(zx::usec(499));    // [0, 5) -> 1
  record_render(zx::usec(500));    // [5, 10) -> 2
  record_render(zx::usec(69999));  // [695, 700) -> 140
  record_render(zx::usec(70000));  // overflow -> 141
  record_render(zx::sec(1));       // overflow -> 141

  EXPECT_TRUE(RunLoopFor(FrameStats::kCobaltDataCollectionInterval));
  const std::map<uint32_t, uint64_t> expected = {
      {0, 1}, {1, 2}, {2, 1}, {140, 1}, {141, 2},
  };
  EXPECT_EQ(metric_counts.last_render_time_buckets, expected);
}

}  // namespace test
}  // namespace scheduling
