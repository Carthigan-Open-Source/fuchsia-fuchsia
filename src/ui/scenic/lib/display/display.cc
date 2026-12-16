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
#include <zircon/syscalls.h>

#include <algorithm>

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

// Maximum VSync multiple `k = round(delta / reference_period)` used to calibrate VRR intervals
// (covers 240Hz TE down to 15Hz and 120Hz TE down to 7.5Hz while ignoring long idle gaps).
constexpr int64_t kMaxVrrHarmonicMultiple = 16;

// Computes positive half-up integer division `round(dividend / divisor)` without overflow.
int64_t DivideRoundHalfUp(int64_t dividend, int64_t divisor) {
  FX_DCHECK(dividend > 0);
  FX_DCHECK(divisor > 0);
  const int64_t quotient = dividend / divisor;
  const int64_t remainder = dividend % divisor;
  return quotient + (remainder >= (divisor - remainder) ? 1 : 0);
}

// Estimates a single-period VSync interval from an inter-VSync `delta` on a discrete TE-grid VRR
// display. Continuous-blanking VRR displays permitted by `fuchsia.hardware.display.types/VrrConfig`
// are not exposed by any driver today and would require a `VrrConfig` capability distinction.
//
// Normalizes bounded multiples (`1 <= k <= 16`) against `reference_period`, rejecting ambiguous
// near-half-period jitter (`residual > 3/8 * reference_period`) and candidates outside +/-20% of
// `nominal_period` (preventing `T/2` and `2*T` lock-in and allowing downward drift on >=240Hz TE
// panels). Assumes hardware-stamped VSync timestamps and gradual oscillator drift (`< 1 / (2 * k)`
// per step); drivers with large software/IPC delivery jitter could otherwise shift the median into
// an adjacent `k +/- 1` harmonic within +/-20% (tracked under https://fxbug.dev/586679499).
std::optional<zx::duration> EstimateVrrVsyncInterval(zx::duration delta,
                                                     zx::duration reference_period,
                                                     zx::duration nominal_period) {
  if (delta <= zx::duration(0) || reference_period <= zx::duration(0) ||
      nominal_period <= zx::duration(0)) {
    return std::nullopt;
  }

  const int64_t k = DivideRoundHalfUp(delta.get(), reference_period.get());
  if (k < 1 || k > kMaxVrrHarmonicMultiple) {
    return std::nullopt;
  }

  const int64_t remainder = delta.get() % reference_period.get();
  const int64_t residual = std::min(remainder, reference_period.get() - remainder);
  const int64_t max_residual = reference_period.get() / 4 + reference_period.get() / 8;
  if (residual > max_residual) {
    return std::nullopt;
  }

  const zx::duration candidate_interval(DivideRoundHalfUp(delta.get(), k));
  const zx::duration min_allowed_interval =
      std::max(zx::duration(1), nominal_period - nominal_period / 5);
  const zx::duration max_allowed_interval = nominal_period + nominal_period / 5;
  if (candidate_interval < min_allowed_interval || candidate_interval > max_allowed_interval) {
    return std::nullopt;
  }

  return candidate_interval;
}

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
      const int64_t multiple =
          DivideRoundHalfUp(*vrr_config_->min_frame_interval(), vsync_period_.get());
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

void Display::Claim() {
  FX_DCHECK(!claimed_);
  claimed_ = true;
}

void Display::Unclaim() {
  FX_DCHECK(claimed_);
  claimed_ = false;
}

Display::VsyncCallbackId Display::AddVsyncCallback(VsyncCallback callback) {
  const VsyncCallbackId id = ++next_vsync_callback_id_;
  FX_DCHECK(!vsync_callbacks_.contains(id));
  vsync_callbacks_[id] = std::move(callback);
  return id;
}

void Display::RemoveVsyncCallback(VsyncCallbackId id) {
  if (!vsync_callbacks_.erase(id)) {
    FX_LOGS(ERROR) << "Removing an unregistered vsync callback.";
  }
}

void Display::UpdateVsyncInterval(zx::time_monotonic timestamp) {
  if (vsync_timing_->last_vsync_time() <= zx::time(0)) {
    return;
  }

  const zx::duration time_since_last_vsync = timestamp - vsync_timing_->last_vsync_time();
  if (!vrr_config_.has_value()) {
    // Fixed-rate and emulator displays may report an uncalibrated or placeholder refresh rate, or
    // experience single-IRQ delivery jitter, so smooth empirical inter-VSync deltas via
    // `MedianDurationPredictor`.
    if (time_since_last_vsync >= zx::duration(0) && time_since_last_vsync < kMaximumVsyncInterval) {
      vsync_timing_->AddVsyncInterval(std::max(kMinimumVsyncInterval, time_since_last_vsync));
    }
    return;
  }

  if (const std::optional<zx::duration> estimated_interval = EstimateVrrVsyncInterval(
          time_since_last_vsync, vsync_timing_->vsync_interval(), vsync_period_);
      estimated_interval.has_value()) {
    vsync_timing_->AddVsyncInterval(*estimated_interval);
  }
}

void Display::OnVsync(zx::time_monotonic timestamp, WireConfigStamp displayed_config_stamp) {
  UpdateVsyncInterval(timestamp);
  vsync_timing_->set_last_vsync_time(timestamp);

  TRACE_INSTANT("gfx", "Display::OnVsync", TRACE_SCOPE_PROCESS, "Timestamp", timestamp.get(),
                "Vsync interval", vsync_timing_->vsync_interval().get());

  for (const auto& [id, callback] : vsync_callbacks_) {
    FLATLAND_VERBOSE_LOG << "Display::OnVsync(): display_id=" << display_id_.value()
                         << "  callback_id=" << id << "  timestamp=" << timestamp.get()
                         << "  displayed_config_stamp=" << displayed_config_stamp.value
                         << "  ... invoking vsync callback";
    callback(display_id_, timestamp, displayed_config_stamp);
  }
}

}  // namespace display
