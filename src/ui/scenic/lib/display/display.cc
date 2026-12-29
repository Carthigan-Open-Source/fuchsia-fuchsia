// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/display.h"

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.ui.input.internal/cpp/fidl.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/trace/event.h>
#include <lib/zx/clock.h>
#include <zircon/syscalls.h>

#include <algorithm>

#include "src/ui/scenic/lib/display/fixed_rate_vsync_estimator.h"
#include "src/ui/scenic/lib/display/vrr_vsync_estimator.h"
#include "src/ui/scenic/lib/display/vsync_interval_estimator.h"
#include "src/ui/scenic/lib/utils/logging.h"

namespace display {

namespace {

// These constants are defined as raw hex in the FIDL file, so we confirm here that they are the
// same values as the expected constants in the ZX headers.
static_assert(
    static_cast<uint32_t>(fuchsia_ui_input_internal::InputOwnershipSignal::kDisplayUnowned) ==
        ZX_USER_SIGNAL_0,
    "Bad constant");
static_assert(
    static_cast<uint32_t>(fuchsia_ui_input_internal::InputOwnershipSignal::kDisplayPlatformOwned) ==
        ZX_USER_SIGNAL_1,
    "Bad constant");
static_assert(
    static_cast<uint32_t>(fuchsia_ui_input_internal::InputOwnershipSignal::kInputClientOwned) ==
        ZX_USER_SIGNAL_3,
    "Bad constant");
static_assert(
    static_cast<uint32_t>(fuchsia_ui_input_internal::InputOwnershipSignal::kInputPlatformOwned) ==
        ZX_USER_SIGNAL_4,
    "Bad constant");
static_assert(fuchsia_ui_display_singleton::kMaxCountFrameIntervalPowerHints ==
                  fuchsia_hardware_display_types::kMaxCountFrameIntervalPowerHints,
              "Bad constant");

constexpr int64_t kMillihertzPerHertz = 1'000;

zx::duration NominalRefreshPeriod(const WireDisplayMode& mode) {
  if (mode.refresh_rate_millihertz == 0) {
    return zx::duration(0);
  }
  return zx::nsec((zx::sec(1).to_nsecs() * kMillihertzPerHertz) / mode.refresh_rate_millihertz);
}

zx::duration ComputeVsyncPeriod(
    const WireDisplayMode& mode,
    const std::optional<fuchsia_hardware_display_types::VrrConfig>& vrr_config) {
  if (vrr_config.has_value() && vrr_config->vsync_period().has_value() &&
      *vrr_config->vsync_period() > 0) {
    return zx::duration(*vrr_config->vsync_period());
  }
  return NominalRefreshPeriod(mode);
}

std::unique_ptr<VsyncIntervalEstimator> CreateVsyncIntervalEstimator(
    const std::optional<fuchsia_ui_display_singleton::VrrConfig>& vrr_config,
    zx::duration vsync_period) {
  if (vrr_config.has_value()) {
    return std::make_unique<VrrVsyncEstimator>(vsync_period);
  }
  return std::make_unique<FixedRateVsyncEstimator>();
}

std::optional<fuchsia_ui_display_singleton::VrrConfig> ComputeSingletonVrrConfig(
    const WireDisplayMode& mode,
    const std::optional<fuchsia_hardware_display_types::VrrConfig>& vrr_config) {
  if (!static_cast<bool>(mode.flags &
                         fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate)) {
    return std::nullopt;
  }

  fuchsia_ui_display_singleton::VrrConfig out;
  if (vrr_config.has_value() && vrr_config->min_frame_interval().has_value() &&
      *vrr_config->min_frame_interval() > 0) {
    out.min_frame_interval(*vrr_config->min_frame_interval());
  } else {
    out.min_frame_interval(NominalRefreshPeriod(mode).get());
  }

  if (vrr_config.has_value() && vrr_config->frame_interval_power_hints().has_value() &&
      !vrr_config->frame_interval_power_hints()->empty()) {
    const auto& src_hints = *vrr_config->frame_interval_power_hints();
    std::vector<fuchsia_ui_display_singleton::FrameIntervalPowerHint> hints;
    hints.reserve(src_hints.size());
    for (const auto& hint : src_hints) {
      hints.emplace_back(hint.frame_interval(), hint.average_refresh_period());
    }
    out.frame_interval_power_hints(std::move(hints));
  }

  if (vrr_config.has_value() && vrr_config->notify_expected_present_config().has_value()) {
    const auto& cfg = *vrr_config->notify_expected_present_config();
    out.notify_expected_present_config(
        fuchsia_ui_display_singleton::NotifyExpectedPresentConfig(cfg.heads_up(), cfg.timeout()));
  }

  return out;
}

}  // namespace

Display::Display(WireDisplayId id, const WireDisplayMode& mode, uint32_t width_in_mm,
                 uint32_t height_in_mm, uint32_t max_layer_count,
                 std::vector<fuchsia_images2::PixelFormat> pixel_formats,
                 std::optional<fuchsia_hardware_display_types::VrrConfig> vrr_config)
    : vsync_timing_(std::make_shared<scheduling::VsyncTiming>()),
      display_id_(id),
      mode_(mode),
      width_in_mm_(width_in_mm),
      height_in_mm_(height_in_mm),
      max_layer_count_(max_layer_count),
      vsync_period_(ComputeVsyncPeriod(mode, vrr_config)),
      vrr_config_(ComputeSingletonVrrConfig(mode, vrr_config)),
      vsync_tick_mode_(vrr_config_.has_value() ? VsyncTickMode::kOnDemand
                                               : VsyncTickMode::kContinuous),
      vsync_ticks_requested_(vsync_tick_mode_ == VsyncTickMode::kContinuous),
      vsync_ticks_requested_since_(vsync_tick_mode_ == VsyncTickMode::kContinuous
                                       ? zx::clock::get_monotonic()
                                       : zx::time_monotonic::infinite_past()),
      vsync_interval_estimator_(CreateVsyncIntervalEstimator(vrr_config_, vsync_period_)),
      pixel_formats_(std::move(pixel_formats)) {
  zx_status_t status = zx::event::create(0, &ownership_event_);
  FX_DCHECK(status == ZX_OK);
  // Seed the ownership event with initial default signals: the display starts unowned by Scenic
  // (`kDisplayUnowned`), and input ownership defaults to the platform (`kInputPlatformOwned`)
  // before DisplayManager and ViewTree updates run.
  ownership_event_.signal(
      0,
      static_cast<uint32_t>(fuchsia_ui_input_internal::InputOwnershipSignal::kDisplayUnowned |
                            fuchsia_ui_input_internal::InputOwnershipSignal::kInputPlatformOwned));
  device_pixel_ratio_.store({1.f, 1.f});

  if (vsync_period_ > zx::duration(0)) {
    vsync_timing_->set_vsync_interval(vsync_period_);
    if (vrr_config_.has_value() && vrr_config_->min_frame_interval().has_value() &&
        *vrr_config_->min_frame_interval() > vsync_period_.get()) {
      // Discrete TE-grid VRR panels express `min_frame_interval` as an integer multiple of
      // `vsync_period` (modulo 1ns millihertz rounding).
      const int64_t multiple = VrrVsyncEstimator::DivideRoundHalfUp(
          *vrr_config_->min_frame_interval(), vsync_period_.get());
      vsync_timing_->set_min_vsync_multiple(std::max<int64_t>(1, multiple));
    }
  }
}

Display::Display(WireDisplayId id, uint32_t width_in_px, uint32_t height_in_px,
                 uint32_t max_layer_count)
    : Display(id,
              WireDisplayMode{.active_area = {.width = width_in_px, .height = height_in_px},
                              .refresh_rate_millihertz = 60'000},
              0, 0, max_layer_count, {fuchsia_images2::PixelFormat::kB8G8R8A8}) {}

Display::~Display() = default;

void Display::Claim() {
  FX_DCHECK(!claimed_);
  claimed_ = true;
}

void Display::Unclaim() {
  FX_DCHECK(claimed_);
  claimed_ = false;
}

Display::CallbackId Display::AddVsyncCallback(VsyncCallback callback) {
  FX_CHECK(callback);
  const CallbackId id = ++next_callback_id_;
  FX_DCHECK(!vsync_callbacks_.contains(id));
  vsync_callbacks_[id] = std::move(callback);
  UpdateVsyncEnabledRequest();
  return id;
}

void Display::RemoveVsyncCallback(CallbackId id) {
  if (!vsync_callbacks_.erase(id)) {
    FX_LOGS(ERROR) << "Removing an unregistered vsync callback.";
    return;
  }
  UpdateVsyncEnabledRequest();
}

Display::CallbackId Display::AddConfigLatchedCallback(ConfigLatchedCallback callback) {
  FX_CHECK(callback);
  const CallbackId id = ++next_callback_id_;
  FX_DCHECK(!config_latched_callbacks_.contains(id));
  config_latched_callbacks_[id] = std::move(callback);
  return id;
}

void Display::RemoveConfigLatchedCallback(CallbackId id) {
  if (!config_latched_callbacks_.erase(id)) {
    FX_LOGS(ERROR) << "Removing an unregistered config latched callback.";
  }
}

void Display::SetHardwareVsyncEdgeCallback(HardwareVsyncEdgeCallback callback) {
  FX_DCHECK(!hardware_vsync_edge_callback_ || !callback)
      << "HardwareVsyncEdgeCallback is already registered; clear it before re-registering.";
  hardware_vsync_edge_callback_ = std::move(callback);
}

void Display::SetVsyncEnabledRequester(VsyncEnabledRequester requester) {
  vsync_enabled_requester_ = std::move(requester);
  last_requested_vsync_enabled_.reset();
  UpdateVsyncEnabledRequest();
}

void Display::UpdateVsyncEnabledRequest() {
  const bool requested =
      (vsync_tick_mode_ == VsyncTickMode::kContinuous) || !vsync_callbacks_.empty();
  if (requested != vsync_ticks_requested_) {
    vsync_ticks_requested_ = requested;
    if (requested) {
      vsync_ticks_requested_since_ = zx::clock::get_monotonic();
    }
  }
  if (!vsync_enabled_requester_ || last_requested_vsync_enabled_ == requested) {
    return;
  }
  last_requested_vsync_enabled_ = requested;
  TRACE_INSTANT("gfx", "Display::RequestVsyncEnabled", TRACE_SCOPE_PROCESS, "enabled", requested);
  vsync_enabled_requester_(requested);
}

void Display::UpdateVrrVsyncInterval(zx::time_monotonic timestamp,
                                     std::optional<zx::time_monotonic>& baseline) {
  FX_DCHECK(vrr_config_.has_value());
  if (timestamp <= zx::time_monotonic(0)) {
    return;
  }
  if (baseline.has_value() && timestamp > *baseline) {
    const zx::duration time_since_last = timestamp - *baseline;
    if (const std::optional<zx::duration> estimated_interval =
            vsync_interval_estimator_->EstimateInterval(time_since_last,
                                                        vsync_timing_->vsync_interval());
        estimated_interval.has_value()) {
      vsync_timing_->AddVsyncInterval(*estimated_interval);
    }
  }
  if (!baseline.has_value() || timestamp > *baseline) {
    baseline = timestamp;
  }
}

void Display::OnVsync(zx::time_monotonic timestamp) {
  if (vrr_config_.has_value()) {
    UpdateVrrVsyncInterval(timestamp, last_vrr_tick_time_);
  } else {
    if (vsync_interval_baseline_.has_value() && timestamp > *vsync_interval_baseline_) {
      const zx::duration time_since_last_vsync = timestamp - *vsync_interval_baseline_;
      if (const std::optional<zx::duration> estimated_interval =
              vsync_interval_estimator_->EstimateInterval(time_since_last_vsync,
                                                          vsync_timing_->vsync_interval());
          estimated_interval.has_value()) {
        vsync_timing_->AddVsyncInterval(*estimated_interval);
      }
    }
    if (!vsync_interval_baseline_.has_value() || timestamp > *vsync_interval_baseline_) {
      vsync_interval_baseline_ = timestamp;
    }
  }

  last_vsync_tick_time_ = std::max(last_vsync_tick_time_, timestamp);
  if (timestamp > vsync_timing_->last_vsync_time()) {
    vsync_timing_->set_last_vsync_time(timestamp);
  }

  TRACE_INSTANT("gfx", "Display::OnVsync", TRACE_SCOPE_PROCESS, "Timestamp", timestamp.get(),
                "Vsync interval", vsync_timing_->vsync_interval().get());

  for (const auto& [id, callback] : vsync_callbacks_) {
    FLATLAND_VERBOSE_LOG << "Display::OnVsync(): display_id=" << display_id_.value()
                         << "  callback_id=" << id << "  timestamp=" << timestamp.get()
                         << "  ... invoking vsync callback";
    callback(display_id_, timestamp);
  }
  // Notify `FrameScheduler::OnHardwareVsyncEdge()` on pure VSync ticks as well
  // as config latches (matching pre-split `OnVsync` behavior): future-target
  // barriers have no accompanying latch, and `DefaultFrameScheduler`
  // intentionally handles hardware edges arriving while a prior frame is still
  // in flight via `deferred_render_` (and Coordinator orders `OnConfigLatched`
  // strictly before `OnVsync2` when both occur on the same hardware edge).
  if (hardware_vsync_edge_callback_) {
    hardware_vsync_edge_callback_(timestamp);
  }
}

void Display::OnConfigLatched(zx::time_monotonic timestamp, WireConfigStamp latched_config_stamp) {
  // On VRR displays, `VrrVsyncEstimator` normalizes bounded TE-grid multiples (`k in [1, 16]`),
  // so hardware latch edges keep VRR drift tracking alive even when `OnVsync2` ticks are off.
  // On fixed-rate displays, latches update the phase anchor only so sub-refresh cadences never
  // corrupt `FixedRateVsyncEstimator`.
  if (vrr_config_.has_value()) {
    UpdateVrrVsyncInterval(timestamp, last_vrr_latch_time_);
  }
  if (timestamp > vsync_timing_->last_vsync_time()) {
    vsync_timing_->set_last_vsync_time(timestamp);
  }
  last_latched_config_stamp_ = latched_config_stamp;

  TRACE_INSTANT("gfx", "Display::OnConfigLatched", TRACE_SCOPE_PROCESS, "Timestamp",
                timestamp.get(), "config_stamp", latched_config_stamp.value);

  for (const auto& [id, callback] : config_latched_callbacks_) {
    FLATLAND_VERBOSE_LOG << "Display::OnConfigLatched(): display_id=" << display_id_.value()
                         << "  callback_id=" << id << "  timestamp=" << timestamp.get()
                         << "  latched_config_stamp=" << latched_config_stamp.value
                         << "  ... invoking config latched callback";
    callback(display_id_, timestamp, latched_config_stamp);
  }
  if (hardware_vsync_edge_callback_) {
    hardware_vsync_edge_callback_(timestamp);
  }
}

}  // namespace display
