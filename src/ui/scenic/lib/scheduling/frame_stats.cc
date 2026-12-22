// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/frame_stats.h"

#include <lib/async/cpp/task.h>
#include <lib/async/default.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/trace/event.h>
#include <lib/zx/resource.h>
#include <lib/zx/time.h>
#include <math.h>

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <list>
#include <string>
#include <vector>

#include "src/ui/scenic/lib/scheduling/frame_metrics_registry.cb.h"

using CobaltFrameStatus =
    cobalt_registry::ScenicLatchToActualPresentationMigratedMetricDimensionFrameStatus;
using cobalt_registry::kScenicLatchToActualPresentationMigratedIntBucketsFloor;
using cobalt_registry::kScenicLatchToActualPresentationMigratedIntBucketsNumBuckets;
using cobalt_registry::kScenicLatchToActualPresentationMigratedIntBucketsStepSize;
using cobalt_registry::kScenicRenderTimeMigratedIntBucketsFloor;
using cobalt_registry::kScenicRenderTimeMigratedIntBucketsNumBuckets;
using cobalt_registry::kScenicRenderTimeMigratedIntBucketsStepSize;

namespace scheduling {

namespace {
uint64_t TimestampsToMinuteKey(const FrameStats::Timestamps& timestamps) {
  return timestamps.latch_point_time.get() / zx::min(1).get();
}

zx::duration TimestampToTimeElapsedInCurrentMin(const zx::time& timestamp) {
  return zx::nsec(timestamp.get() % zx::min(1).get());
}
}  // anonymous namespace

FrameStats::FrameStats(inspect::Node inspect_node, metrics::Metrics* metrics_logger)
    : inspect_node_(std::move(inspect_node)), metrics_logger_(metrics_logger) {
  inspect_frame_stats_dump_ = inspect_node_.CreateLazyValues("Aggregate Stats", [this] {
    inspect::Inspector insp;
    ReportStats(&insp);
    return fpromise::make_ok_promise(std::move(insp));
  });
  cobalt_logging_task_.PostDelayed(async_get_default_dispatcher(), kCobaltDataCollectionInterval);
}

void FrameStats::RecordFrame(Timestamps timestamps, zx::duration display_vsync_interval) {
  ++frame_count_;
  uint32_t latch_to_actual_presentation_bucket_index =
      GetCobaltBucketIndex(timestamps.actual_presentation_time - timestamps.latch_point_time);
  if (timestamps.actual_presentation_time == kTimeDropped) {
    RecordDroppedFrame(timestamps);
    cobalt_dropped_frame_times_histogram_[latch_to_actual_presentation_bucket_index]++;
  } else if (timestamps.actual_presentation_time - (display_vsync_interval / 2) >=
             timestamps.target_presentation_time) {
    RecordDelayedFrame(timestamps);
    cobalt_delayed_frame_times_histogram_[latch_to_actual_presentation_bucket_index]++;
  } else {
    RecordOnTimeFrame(timestamps);
    cobalt_on_time_frame_times_histogram_[latch_to_actual_presentation_bucket_index]++;
  }
  frame_times_.push_front(timestamps);
  if (frame_times_.size() > kNumFramesToReport) {
    frame_times_.pop_back();
  }
  cobalt_render_times_histogram_[GetCobaltBucketIndex(timestamps.render_done_time -
                                                      timestamps.render_start_time)]++;
}

/* static */
uint32_t FrameStats::GetCobaltBucketIndex(zx::duration duration) {
  static_assert(kScenicRenderTimeMigratedIntBucketsStepSize > 0);
  static_assert(kScenicRenderTimeMigratedIntBucketsNumBuckets > 0);
  static_assert(kScenicLatchToActualPresentationMigratedIntBucketsFloor ==
                kScenicRenderTimeMigratedIntBucketsFloor);
  static_assert(kScenicLatchToActualPresentationMigratedIntBucketsNumBuckets ==
                kScenicRenderTimeMigratedIntBucketsNumBuckets);
  static_assert(kScenicLatchToActualPresentationMigratedIntBucketsStepSize ==
                kScenicRenderTimeMigratedIntBucketsStepSize);
  static_assert(kNumHistogramBuckets == kScenicRenderTimeMigratedIntBucketsNumBuckets + 2);

  const int64_t tenths_of_ms = duration.to_usecs() / 100;
  if (tenths_of_ms < kScenicRenderTimeMigratedIntBucketsFloor) {
    return 0;
  }
  const uint64_t offset = static_cast<uint64_t>(tenths_of_ms) -
                          static_cast<uint64_t>(kScenicRenderTimeMigratedIntBucketsFloor);
  const uint64_t bucket = (offset / kScenicRenderTimeMigratedIntBucketsStepSize) + 1;
  return static_cast<uint32_t>(std::min<uint64_t>(bucket, kNumHistogramBuckets - 1));
}

void FrameStats::RecordDroppedFrame(const Timestamps& timestamps) {
  ++dropped_frame_count_;
  dropped_frames_.push_front(timestamps);
  if (dropped_frames_.size() > kNumDroppedFramesToReport) {
    dropped_frames_.pop_back();
  }
  AddHistory(HistoryStats{
      .key = TimestampsToMinuteKey(timestamps),
      .total_frames = 1,
      .dropped_frames = 1,
      .timestamp = timestamps.latch_point_time,
  });
}

void FrameStats::RecordDelayedFrame(const Timestamps& timestamps) {
  ++delayed_frame_count_;
  delayed_frames_.push_front(timestamps);
  if (delayed_frames_.size() > kNumDelayedFramesToReport) {
    delayed_frames_.pop_back();
  }
  AddHistory(HistoryStats{
      .key = TimestampsToMinuteKey(timestamps),
      .total_frames = 1,
      .rendered_frames = 1,
      .delayed_rendered_frames = 1,
      .render_time = timestamps.actual_presentation_time - timestamps.latch_point_time,
      .delayed_frame_render_time =
          timestamps.actual_presentation_time - timestamps.latch_point_time,
      .timestamp = timestamps.latch_point_time,
  });
}

void FrameStats::RecordOnTimeFrame(const Timestamps& timestamps) {
  AddHistory(HistoryStats{
      .key = TimestampsToMinuteKey(timestamps),
      .total_frames = 1,
      .rendered_frames = 1,
      .render_time = timestamps.actual_presentation_time - timestamps.latch_point_time,
      .timestamp = timestamps.latch_point_time,
  });
}

void FrameStats::AddHistory(const HistoryStats& stats) {
  // Ensure we truncated the timestamp to minutes instead of nanoseconds.
  FX_DCHECK(stats.key < 1000000000LU);

  HistoryStats* target = nullptr;
  if (!history_stats_.empty() && history_stats_.back().key == stats.key) {
    target = &history_stats_.back();
  } else {
    target = &history_stats_.emplace_back(HistoryStats{.key = stats.key});
  }

  (*target) += stats;

  while (history_stats_.size() > kNumMinutesHistory) {
    history_stats_.pop_front();
  }
}

void FrameStats::LogFrameTimes() {
  TRACE_DURATION("gfx", "FrameStats::LogFrameTimes");
  if (unlikely(metrics_logger_ == nullptr)) {
    FX_LOGS(ERROR) << "Metrics logger in Scenic is not initialized!";
    // Stop logging frame times into Cobalt;
    return;
  }
  auto flush_histogram = [](CobaltFrameHistogram& histogram, auto log_fn) {
    std::vector<fuchsia_metrics::HistogramBucket> buckets =
        CreateMetricsBucketsFromHistogram(histogram);
    if (!buckets.empty()) {
      log_fn(std::move(buckets));
      histogram.fill(0);
    }
  };
  flush_histogram(cobalt_on_time_frame_times_histogram_,
                  [this](std::vector<fuchsia_metrics::HistogramBucket> buckets) {
                    metrics_logger_->LogLatchToActualPresentation(CobaltFrameStatus::OnTime,
                                                                  std::move(buckets));
                  });
  flush_histogram(cobalt_dropped_frame_times_histogram_,
                  [this](std::vector<fuchsia_metrics::HistogramBucket> buckets) {
                    metrics_logger_->LogLatchToActualPresentation(CobaltFrameStatus::Dropped,
                                                                  std::move(buckets));
                  });
  flush_histogram(cobalt_delayed_frame_times_histogram_,
                  [this](std::vector<fuchsia_metrics::HistogramBucket> buckets) {
                    metrics_logger_->LogLatchToActualPresentation(CobaltFrameStatus::Delayed,
                                                                  std::move(buckets));
                  });
  flush_histogram(cobalt_render_times_histogram_,
                  [this](std::vector<fuchsia_metrics::HistogramBucket> buckets) {
                    metrics_logger_->LogRenderTime(std::move(buckets));
                  });
  cobalt_logging_task_.PostDelayed(async_get_default_dispatcher(), kCobaltDataCollectionInterval);
}

/* static */
std::vector<fuchsia_metrics::HistogramBucket> FrameStats::CreateMetricsBucketsFromHistogram(
    const CobaltFrameHistogram& histogram) {
  TRACE_DURATION("gfx", "FrameStats::CreateCobaltBucketsFromHistogram");
  std::vector<fuchsia_metrics::HistogramBucket> buckets;
  for (uint32_t i = 0; i < histogram.size(); ++i) {
    if (histogram[i] > 0) {
      buckets.push_back(fuchsia_metrics::HistogramBucket({.index = i, .count = histogram[i]}));
    }
  }
  return buckets;
}

/* static */
zx::duration FrameStats::CalculateMeanDuration(
    const std::deque<Timestamps>& timestamps,
    std::function<zx::duration(const Timestamps&)> duration_func, uint32_t percentile) {
  FX_DCHECK(percentile <= 100);

  const size_t num_frames = timestamps.size();
  std::list<zx::duration> durations;
  for (auto& times : timestamps) {
    durations.emplace_back(duration_func(times));
  }
  durations.sort(std::greater<zx::duration>());

  // Time the sorted durations to only calculate the desired percentile.
  double trim_index =
      static_cast<double>(num_frames) * static_cast<double>((100 - percentile)) / 100.;
  const size_t trim = static_cast<size_t>(ceil(trim_index));
  FX_DCHECK(trim <= num_frames);
  for (size_t i = 0; i < trim; i++) {
    durations.pop_back();
  }

  if (durations.size() == 0u) {
    return zx::duration(0);
  }

  auto total_duration = zx::duration(0);
  for (auto& duration : durations) {
    total_duration += duration;
  }

  uint64_t num_durations = durations.size();
  return total_duration / num_durations;
}

void FrameStats::ReportStats(inspect::Inspector* insp) const {
  FX_DCHECK(insp);

  FX_DCHECK(dropped_frame_count_ <= frame_count_);
  FX_DCHECK(delayed_frame_count_ <= frame_count_);
  const double dropped_percentage =
      frame_count_ > 0
          ? 100.0 * static_cast<double>(dropped_frame_count_) / static_cast<double>(frame_count_)
          : 0.0;
  FX_DCHECK(delayed_frame_count_ <= frame_count_);
  const double delayed_percentage =
      frame_count_ > 0
          ? 100.0 * static_cast<double>(delayed_frame_count_) / static_cast<double>(frame_count_)
          : 0.0;

  // Stats for the entire history.
  {
    inspect::Node node = insp->GetRoot().CreateChild("0 - Entire History");
    node.CreateUint("Total Frame Count", frame_count_, insp);
    node.CreateUint("Dropped Frame Count", dropped_frame_count_, insp);
    node.CreateDouble("Dropped Frame Percentage", dropped_percentage, insp);
    node.CreateUint("Delayed Frame Count (missed VSYNC)", delayed_frame_count_, insp);
    node.CreateDouble("Delayed Frame Percentage", delayed_percentage, insp);
    insp->emplace(std::move(node));
  }

  auto prediction_accuracy = [](const Timestamps& times) -> zx::duration {
    return times.actual_presentation_time - times.target_presentation_time;
  };
  auto total_frame_time = [](const Timestamps& times) -> zx::duration {
    return times.actual_presentation_time - times.latch_point_time;
  };
  auto latency = [](const Timestamps& times) -> zx::duration {
    return times.actual_presentation_time - times.render_done_time;
  };

  // Stats for the last kNumFramesToReport frames.
  {
    inspect::Node node = insp->GetRoot().CreateChild("1 - Recent Frame Stats (times in ms)");

    node.CreateUint("Count", frame_times_.size(), insp);

    node.CreateUint("Mean Prediction Accuracy (95 percentile)",
                    CalculateMeanDuration(frame_times_, prediction_accuracy, 95).to_msecs(), insp);

    node.CreateUint("Mean Total Frame Time (95 percentile)",
                    CalculateMeanDuration(frame_times_, total_frame_time, 95).to_msecs(), insp);

    node.CreateUint("Mean Total Frame Latency (95 percentile)",
                    CalculateMeanDuration(frame_times_, latency, 95).to_msecs(), insp);

    insp->emplace(std::move(node));
  }

  // Stats for the last kNumFramesToReport frames.
  {
    inspect::Node node =
        insp->GetRoot().CreateChild("2 - Recent Delayed Frame Stats (times in ms)");

    node.CreateUint("Count", delayed_frames_.size(), insp);

    node.CreateUint("Mean Prediction Accuracy (95 percentile)",
                    CalculateMeanDuration(delayed_frames_, prediction_accuracy, 95).to_msecs(),
                    insp);

    node.CreateUint("Mean Total Frame Time (95 percentile)",
                    CalculateMeanDuration(delayed_frames_, total_frame_time, 95).to_msecs(), insp);

    node.CreateUint("Mean Total Frame Latency (95 percentile)",
                    CalculateMeanDuration(delayed_frames_, latency, 95).to_msecs(), insp);

    insp->emplace(std::move(node));
  }

  {
    inspect::Node node = insp->GetRoot().CreateChild("frame_history");

    inspect::Node minutes_ago_node = node.CreateChild("minutes_ago");
    size_t minutes_ago = 0;
    HistoryStats total = {};
    zx::duration total_duration = zx::duration(0);
    for (auto it = history_stats_.rbegin(); it != history_stats_.rend(); ++it, ++minutes_ago) {
      total += *it;
      // 0 minutes ago is the only period where 1 minute may not completed. Therefore, we take
      // |time_elapsed_in_current_minute| for it and 1 minute for every other period.
      const auto duration =
          minutes_ago > 0 ? zx::min(1) : TimestampToTimeElapsedInCurrentMin(it->timestamp);
      total_duration += duration;
      inspect::Node cur = minutes_ago_node.CreateChild(std::to_string(minutes_ago));
      it->RecordToNode(&cur, insp, duration);
      insp->emplace(std::move(cur));
    }

    auto total_node = node.CreateChild("total");
    total.RecordToNode(&total_node, insp, total_duration);

    insp->emplace(std::move(total_node));

    insp->emplace(std::move(minutes_ago_node));
    insp->emplace(std::move(node));
  }
}

}  // namespace scheduling
