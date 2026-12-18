// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/bin/multi_display_coordinator.h"

#include <map>
#include <memory>
#include <optional>
#include <set>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

namespace scenic_impl {
namespace {

using fuchsia_hardware_display_types::PowerMode;

class MultiDisplayCoordinatorTest : public ::testing::Test {
 protected:
  MultiDisplayCoordinator MakeCoordinator() {
    return MultiDisplayCoordinator(MultiDisplayCoordinator::Callbacks{
        .get_displays = [this]() -> const auto& { return displays_; },
        .is_multi_display_enabled = [this]() { return multi_display_enabled_; },
        .is_display_dark = [this](display::DisplayId id) { return dark_displays_.contains(id); },
        .set_compositor_power_mode = [this](display::DisplayId id, PowerMode mode) {
          if (next_power_status_ != ZX_OK) {
            return next_power_status_;
          }
          if (mode == PowerMode::kOff) {
            dark_displays_.insert(id);
          } else {
            dark_displays_.erase(id);
          }
          return ZX_OK;
        },
        .set_vsync_timing = [this](std::shared_ptr<const scheduling::VsyncTiming> timing,
                                   scheduling::SchedulingMode mode) {
          timing_updates_.emplace_back(std::move(timing), mode);
        },
        .on_hardware_vsync_edge = [this](zx::time_monotonic ts) { vsync_edges_.push_back(ts); },
        .has_renderables = [this](display::DisplayId id) {
          return displays_with_renderables_.contains(id);
        },
        .force_render_frame = [this]() { ++force_render_count_; },
        .notify_expected_present = [this](display::DisplayId id, zx::time present_time,
                                          zx::duration interval) {
          expected_presents_.push_back({id, present_time, interval});
        },
    });
  }

  std::shared_ptr<display::Display> MakeDisplay(uint64_t id, uint32_t width, uint32_t height,
                                                bool vrr = false) {
    const display::WireDisplayMode mode{
        .active_area = {.width = width, .height = height},
        .refresh_rate_millihertz = 60'000,
        .flags = vrr ? fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate
                     : fuchsia_hardware_display_types::wire::ModeFlags{},
    };
    return std::make_shared<display::Display>(
        display::WireDisplayId{.value = id}, mode, /*width_in_mm=*/0, /*height_in_mm=*/0,
        /*max_layer_count=*/2, std::vector<fuchsia_images2::PixelFormat>{},
        vrr ? std::optional<fuchsia_hardware_display_types::VrrConfig>(
                  fuchsia_hardware_display_types::VrrConfig{})
            : std::nullopt);
  }

  struct ExpectedPresentRecord {
    display::DisplayId display_id;
    zx::time present_time;
    zx::duration interval;
  };

  std::map<display::DisplayId, std::shared_ptr<display::Display>> displays_;
  bool multi_display_enabled_ = true;
  std::set<display::DisplayId> dark_displays_;
  std::set<display::DisplayId> displays_with_renderables_;
  zx_status_t next_power_status_ = ZX_OK;
  std::vector<std::pair<std::shared_ptr<const scheduling::VsyncTiming>, scheduling::SchedulingMode>>
      timing_updates_;
  std::vector<zx::time_monotonic> vsync_edges_;
  uint32_t force_render_count_ = 0;
  std::vector<ExpectedPresentRecord> expected_presents_;
};

TEST_F(MultiDisplayCoordinatorTest, DarkDisplaySkippingInTimingAndNotifyExpectedPresent) {
  auto d1 = MakeDisplay(1, 1080, 2342, /*vrr=*/true);
  auto d2 = MakeDisplay(2, 2152, 2076, /*vrr=*/false);
  displays_.emplace(display::DisplayId(1), d1);
  displays_.emplace(display::DisplayId(2), d2);

  auto coordinator = MakeCoordinator();
  coordinator.MarkFrameSchedulerInitialized();

  // Both active -> selects display 1 (VRR) for timing, notifies both on expected present.
  coordinator.UpdateActiveFrameSchedulerTiming();
  ASSERT_EQ(timing_updates_.size(), 1u);
  EXPECT_EQ(timing_updates_.back().first, d1->vsync_timing());
  EXPECT_EQ(timing_updates_.back().second, scheduling::SchedulingMode::kVrr);

  coordinator.NotifyExpectedPresent(zx::time(100), zx::msec(8));
  ASSERT_EQ(expected_presents_.size(), 2u);
  EXPECT_EQ(expected_presents_[0].display_id, display::DisplayId(1));
  EXPECT_EQ(expected_presents_[1].display_id, display::DisplayId(2));

  // Display 1 goes dark -> timing hands off to display 2 (FixedRate), expected present skips d1.
  dark_displays_.insert(display::DisplayId(1));
  coordinator.UpdateActiveFrameSchedulerTiming();
  ASSERT_EQ(timing_updates_.size(), 2u);
  EXPECT_EQ(timing_updates_.back().first, d2->vsync_timing());
  EXPECT_EQ(timing_updates_.back().second, scheduling::SchedulingMode::kFixedRate);

  expected_presents_.clear();
  coordinator.NotifyExpectedPresent(zx::time(200), zx::msec(16));
  ASSERT_EQ(expected_presents_.size(), 1u);
  EXPECT_EQ(expected_presents_[0].display_id, display::DisplayId(2));
}

TEST_F(MultiDisplayCoordinatorTest, DisplayAddAndRemoveVsyncHandoffAndPreInitGating) {
  auto d1 = MakeDisplay(1, 1080, 2342);
  auto d2 = MakeDisplay(2, 2152, 2076);
  auto d3 = MakeDisplay(3, 800, 600);
  displays_.emplace(display::DisplayId(1), d1);

  auto coordinator = MakeCoordinator();

  // Pre-init display add replay must not touch the uninitialized frame scheduler.
  coordinator.OnDisplayAdded();
  EXPECT_TRUE(timing_updates_.empty());

  coordinator.MarkFrameSchedulerInitialized();

  // All prior displays are dark; hotplugging d2 updates timing to d2 immediately.
  dark_displays_.insert(display::DisplayId(1));
  displays_.emplace(display::DisplayId(2), d2);
  coordinator.OnDisplayAdded();
  ASSERT_EQ(timing_updates_.size(), 1u);
  EXPECT_EQ(timing_updates_.back().first, d2->vsync_timing());

  // Removing d2 while d1 is dark leaves timing untouched; hotplugging d3 hands off to d3.
  displays_.erase(display::DisplayId(2));
  coordinator.OnDisplayRemoved();
  EXPECT_EQ(timing_updates_.size(), 1u);

  displays_.emplace(display::DisplayId(3), d3);
  coordinator.OnDisplayAdded();
  ASSERT_EQ(timing_updates_.size(), 2u);
  EXPECT_EQ(timing_updates_.back().first, d3->vsync_timing());

  // Removing all displays then hotplugging d1 hands off cleanly to d1.
  displays_.clear();
  dark_displays_.clear();
  coordinator.OnDisplayRemoved();
  EXPECT_EQ(timing_updates_.size(), 2u);

  displays_.emplace(display::DisplayId(1), d1);
  coordinator.OnDisplayAdded();
  ASSERT_EQ(timing_updates_.size(), 3u);
  EXPECT_EQ(timing_updates_.back().first, d1->vsync_timing());
}

TEST_F(MultiDisplayCoordinatorTest, SetDisplayPowerModeErrorEarlyReturnAndHasRenderablesWakeGate) {
  auto d1 = MakeDisplay(1, 1080, 2342);
  auto d2 = MakeDisplay(2, 2152, 2076);
  displays_.emplace(display::DisplayId(1), d1);
  displays_.emplace(display::DisplayId(2), d2);

  auto coordinator = MakeCoordinator();
  coordinator.MarkFrameSchedulerInitialized();

  // Non-ZX_OK returns early without updating timing or forcing a render.
  next_power_status_ = ZX_ERR_NOT_SUPPORTED;
  EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(1), PowerMode::kOff),
            ZX_ERR_NOT_SUPPORTED);
  EXPECT_TRUE(timing_updates_.empty());
  EXPECT_EQ(force_render_count_, 0u);
  next_power_status_ = ZX_OK;

  // Power off display 1 -> switches timing to display 2, no force render.
  EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(1), PowerMode::kOff), ZX_OK);
  ASSERT_EQ(timing_updates_.size(), 1u);
  EXPECT_EQ(timing_updates_.back().first, d2->vsync_timing());
  EXPECT_EQ(force_render_count_, 0u);

  // Wake display 1 WITHOUT renderables -> updates timing back to d1, does NOT force render.
  EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(1), PowerMode::kOn), ZX_OK);
  ASSERT_EQ(timing_updates_.size(), 2u);
  EXPECT_EQ(timing_updates_.back().first, d1->vsync_timing());
  EXPECT_EQ(force_render_count_, 0u);

  // Power off then wake display 1 WITH renderables -> forces a render frame.
  EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(1), PowerMode::kOff), ZX_OK);
  displays_with_renderables_.insert(display::DisplayId(1));
  EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(1), PowerMode::kOn), ZX_OK);
  EXPECT_EQ(force_render_count_, 1u);

  // Redundant kOn when already awake does not trigger another force render.
  EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(1), PowerMode::kOn), ZX_OK);
  EXPECT_EQ(force_render_count_, 1u);
}

TEST_F(MultiDisplayCoordinatorTest, HardwareVsyncEdgeCallbackFollowsActiveDisplay) {
  auto d1 = MakeDisplay(1, 1080, 2342);
  auto d2 = MakeDisplay(2, 2152, 2076);
  displays_.emplace(display::DisplayId(1), d1);
  displays_.emplace(display::DisplayId(2), d2);

  {
    auto coordinator = MakeCoordinator();
    coordinator.MarkFrameSchedulerInitialized(d1);

    // Initially attached to d1; d2 VSyncs are ignored.
    d1->OnVsync(zx::time_monotonic(10), display::WireConfigStamp{.value = 1});
    d2->OnVsync(zx::time_monotonic(20), display::WireConfigStamp{.value = 1});
    EXPECT_THAT(vsync_edges_, ::testing::ElementsAre(zx::time_monotonic(10)));

    // Redundant update on the same active display does not trigger re-registration DCHECK.
    coordinator.UpdateActiveFrameSchedulerTiming();
    d1->OnVsync(zx::time_monotonic(30), display::WireConfigStamp{.value = 2});
    EXPECT_THAT(vsync_edges_,
                ::testing::ElementsAre(zx::time_monotonic(10), zx::time_monotonic(30)));

    // Power off d1 (fold to d2): d1 is cleared (stale VSync ignored) and d2 receives the callback.
    vsync_edges_.clear();
    EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(1), PowerMode::kOff), ZX_OK);
    d1->OnVsync(zx::time_monotonic(40), display::WireConfigStamp{.value = 3});
    d2->OnVsync(zx::time_monotonic(50), display::WireConfigStamp{.value = 2});
    EXPECT_THAT(vsync_edges_, ::testing::ElementsAre(zx::time_monotonic(50)));

    // Wake d1 (unfold): callback returns cleanly to d1 without tripping DCHECK on d1 or d2.
    vsync_edges_.clear();
    EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(1), PowerMode::kOn), ZX_OK);
    d2->OnVsync(zx::time_monotonic(60), display::WireConfigStamp{.value = 3});
    d1->OnVsync(zx::time_monotonic(70), display::WireConfigStamp{.value = 4});
    EXPECT_THAT(vsync_edges_, ::testing::ElementsAre(zx::time_monotonic(70)));

    // Power off both displays: callback is cleared on both until one wakes.
    vsync_edges_.clear();
    EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(1), PowerMode::kOff), ZX_OK);
    EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(2), PowerMode::kOff), ZX_OK);
    d1->OnVsync(zx::time_monotonic(80), display::WireConfigStamp{.value = 5});
    d2->OnVsync(zx::time_monotonic(90), display::WireConfigStamp{.value = 4});
    EXPECT_TRUE(vsync_edges_.empty());

    // Wake d2, then remove d2 while a local shared_ptr keeps it alive: callback is cleared.
    EXPECT_EQ(coordinator.SetDisplayPowerMode(display::DisplayId(2), PowerMode::kOn), ZX_OK);
    displays_.erase(display::DisplayId(2));
    coordinator.OnDisplayRemoved();
    d2->OnVsync(zx::time_monotonic(100), display::WireConfigStamp{.value = 5});
    EXPECT_TRUE(vsync_edges_.empty());

    // Hotplug d3, destroy d3 (expiring weak_ptr), then remove d3 and re-add the same d2 instance.
    auto d3 = MakeDisplay(3, 800, 600);
    displays_.emplace(display::DisplayId(3), d3);
    coordinator.OnDisplayAdded();
    d3->OnVsync(zx::time_monotonic(110), display::WireConfigStamp{.value = 1});
    EXPECT_THAT(vsync_edges_, ::testing::ElementsAre(zx::time_monotonic(110)));

    displays_.erase(display::DisplayId(3));
    d3.reset();
    coordinator.OnDisplayRemoved();

    vsync_edges_.clear();
    displays_.emplace(display::DisplayId(2), d2);
    coordinator.OnDisplayAdded();
    d2->OnVsync(zx::time_monotonic(120), display::WireConfigStamp{.value = 6});
    EXPECT_THAT(vsync_edges_, ::testing::ElementsAre(zx::time_monotonic(120)));
  }

  // Destroying MultiDisplayCoordinator clears the callback on the remaining active display.
  vsync_edges_.clear();
  d2->OnVsync(zx::time_monotonic(130), display::WireConfigStamp{.value = 7});
  EXPECT_TRUE(vsync_edges_.empty());
}

}  // namespace
}  // namespace scenic_impl
