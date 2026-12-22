// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/display_manager.h"

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.ui.input.internal/cpp/fidl.h>
#include <lib/async/default.h>
#include <lib/fit/function.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/trace/event.h>

#include "src/ui/scenic/lib/utils/logging.h"

namespace display {

namespace {

using fuchsia_ui_input_internal::InputOwnershipSignal;

std::optional<size_t> PickFirstDisplayModeSatisfyingConstraints(
    std::span<const WireDisplayMode> modes, const DisplayModeConstraints& constraints) {
  for (size_t i = 0; i < modes.size(); ++i) {
    if (constraints.ModeSatisfiesConstraints(modes[i])) {
      return std::make_optional(i);
    }
  }
  return std::nullopt;
}

}  // namespace

bool DisplayModeConstraints::ModeSatisfiesConstraints(const WireDisplayMode& mode) const {
  if (!width_px_range.Contains(static_cast<int>(mode.active_area.width))) {
    return false;
  }
  if (!height_px_range.Contains(static_cast<int>(mode.active_area.height))) {
    return false;
  }
  if (!refresh_rate_millihertz_range.Contains(static_cast<int>(mode.refresh_rate_millihertz))) {
    return false;
  }
  return true;
}

DisplayManager::DisplayManager(fit::closure display_available_cb)
    : DisplayManager(std::nullopt, std::nullopt, /*display_mode_constraints=*/{}, inspect::Node(),
                     std::move(display_available_cb)) {}

DisplayManager::DisplayManager(std::optional<WireDisplayId> i_can_haz_display_id,
                               std::optional<size_t> display_mode_index_override,
                               DisplayModeConstraints display_mode_constraints,
                               inspect::Node inspect_node, fit::closure display_available_cb,
                               CoordinatorProxy::CheckConfigHeuristics check_config_heuristics,
                               bool enable_multi_display)
    : check_config_heuristics_(check_config_heuristics),
      enable_multi_display_(enable_multi_display),
      i_can_haz_display_id_(i_can_haz_display_id),
      display_mode_index_override_(display_mode_index_override),
      display_mode_constraints_(std::move(display_mode_constraints)),
      display_available_cb_(std::move(display_available_cb)),
      inspect_node_(std::move(inspect_node)) {}

void DisplayManager::BindDefaultDisplayCoordinator(
    async_dispatcher_t* dispatcher,
    fidl::ClientEnd<fuchsia_hardware_display::Coordinator> coordinator,
    fidl::ServerEnd<fuchsia_hardware_display::CoordinatorListener> coordinator_listener) {
  FX_DCHECK(!coordinator_proxy_);
  FX_DCHECK(coordinator.is_valid());

  coordinator_proxy_ = std::make_shared<CoordinatorProxy>(
      std::move(coordinator), dispatcher, check_config_heuristics_,
      inspect_node_.CreateChild("Display Coordinator Proxy"));

  display_coordinator_listener_ = std::make_shared<display::DisplayCoordinatorListener>(
      std::move(coordinator_listener), fit::bind_member<&DisplayManager::OnDisplaysChanged>(this),
      fit::bind_member<&DisplayManager::OnLegacyVsync>(this),
      fit::bind_member<&DisplayManager::OnClientOwnershipChange>(this),
      fit::bind_member<&DisplayManager::OnVsync2>(this),
      fit::bind_member<&DisplayManager::OnConfigLatched>(this));

  inspect_lazy_metrics_ = inspect_node_.CreateLazyValues("Vsync Metrics", [this, dispatcher]() {
    inspect::Inspector inspector;

    const zx::time_monotonic now(async_now(dispatcher));
    const zx::duration duration = now - last_vsync_timestamp_;
    inspector.GetRoot().RecordInt("time_since_last_vsync_ms", duration.to_msecs());
    const zx::duration latch_duration = now - last_config_latched_timestamp_;
    inspector.GetRoot().RecordInt("time_since_last_config_latched_ms", latch_duration.to_msecs());
    inspector.GetRoot().RecordBool("vsync_ticks_requested",
                                   default_display_ && default_display_->vsync_ticks_requested());

    return fpromise::make_ok_promise(std::move(inspector));
  });
}

void DisplayManager::OnDisplaysChanged(fidl::VectorView<WireDisplayInfo> added,
                                       fidl::VectorView<WireDisplayId> removed) {
  for (WireDisplayInfo& display_info : added) {
    // Ignore display if |i_can_haz_display_id| is set and it doesn't match ID.
    if (i_can_haz_display_id_.has_value() &&
        display_info.id.value != i_can_haz_display_id_->value) {
      FX_LOGS(INFO) << "Ignoring display with id=" << display_info.id.value
                    << " ... waiting for display with id=" << i_can_haz_display_id_->value;
      continue;
    }

    if (!enable_multi_display_ && default_display_) {
      FX_LOGS(INFO) << "Default display already exists with id="
                    << default_display_->display_id().value()
                    << " ... skipping newly added display id=" << display_info.id.value;
      continue;
    }

    const DisplayId display_id(display_info.id);
    if (displays_.contains(display_id)) {
      FX_LOGS(WARNING) << "Display already exists with id=" << display_id.value()
                       << " ... skipping duplicate add";
      continue;
    }

    size_t mode_index = 0;

    // Set display mode if requested.
    if (display_mode_index_override_.has_value()) {
      if (*display_mode_index_override_ < display_info.modes.size()) {
        mode_index = *display_mode_index_override_;
      } else {
        FX_LOGS(ERROR) << "Requested display mode=" << *display_mode_index_override_
                       << " doesn't exist for display with id=" << display_info.id.value;
      }
    } else {
      std::optional<size_t> mode_index_satisfying_constraints =
          PickFirstDisplayModeSatisfyingConstraints(display_info.modes, display_mode_constraints_);

      // TODO(https://fxbug.dev/42097581): handle this more robustly.
      FX_CHECK(mode_index_satisfying_constraints.has_value())
          << "Failed to find a display mode satisfying all display constraints for "
             "display with id="
          << display_info.id.value;

      mode_index = *mode_index_satisfying_constraints;
    }

    if (mode_index != 0) {
      // TODO(https://fxbug.dev/402804098): `flatland::DisplayCompositor` now handles this, so
      // this is redundant, right?  Verify and delete.
      [[maybe_unused]] fidl::OneWayStatus set_display_mode_result =
          coordinator_proxy_->raw()->SetDisplayMode(display_info.id,
                                                    display_info.modes[mode_index]);
    }

    const WireDisplayMode& mode = display_info.modes[mode_index];
    std::vector<fuchsia_images2::PixelFormat> pixel_formats(display_info.pixel_format.begin(),
                                                            display_info.pixel_format.end());
    std::optional<fuchsia_hardware_display_types::VrrConfig> vrr_config;
    if (mode_index < display_info.mode_vrr_configs.size()) {
      vrr_config = fidl::ToNatural(display_info.mode_vrr_configs[mode_index]);
    }

    auto display = std::make_shared<Display>(
        display_info.id, mode, display_info.horizontal_size_mm, display_info.vertical_size_mm,
        display_info.max_layer_count, std::move(pixel_formats), std::move(vrr_config));
    if (!default_display_) {
      default_display_ = display;
    }
    displays_.emplace(display_id, display);
    UpdateDisplayOwnershipEvent();

    // Opt into split-event mode before anything else can `CommitConfig()` on this channel.
    // Coordinator processes requests in FIFO order, so no Scenic config stamp can ever be
    // reported via legacy `OnVsync`.
    ConnectVsyncEnabledRequester(*display);

    if (display_available_cb_) {
      display_available_cb_();
      display_available_cb_ = nullptr;
    }
    if (display_added_cb_) {
      display_added_cb_(*display);
    }
  }

  for (const WireDisplayId& id : removed) {
    const DisplayId display_id(id);
    if (!enable_multi_display_) {
      if (default_display_ && default_display_->display_id() == display_id) {
        // TODO(https://fxbug.dev/42097581): handle this more robustly.
        FX_CHECK(false) << "Display disconnected";
        return;
      }
      continue;
    }

    auto it = displays_.find(display_id);
    if (it == displays_.end()) {
      continue;
    }
    const bool was_default = default_display_ && default_display_->display_id() == display_id;
    displays_.erase(it);
    if (was_default) {
      default_display_ = displays_.empty() ? nullptr : displays_.begin()->second;
    }
    FX_LOGS(INFO) << "Display disconnected: id=" << display_id.value();
    if (display_removed_cb_) {
      display_removed_cb_(display_id);
    }
  }
}

void DisplayManager::SetDisplayAddedCallback(
    fit::function<void(display::Display&)> display_added_cb) {
  display_added_cb_ = std::move(display_added_cb);
  if (display_added_cb_) {
    for (auto& [_, display] : displays_) {
      display_added_cb_(*display);
    }
  }
}

void DisplayManager::SetDisplayRemovedCallback(fit::function<void(DisplayId)> display_removed_cb) {
  display_removed_cb_ = std::move(display_removed_cb);
}

void DisplayManager::OnClientOwnershipChange(bool has_ownership) {
  owns_display_coordinator_ = has_ownership;
  UpdateDisplayOwnershipEvent();
}

void DisplayManager::UpdateDisplayOwnershipEvent() {
  for (auto& [_, display] : displays_) {
    if (owns_display_coordinator_) {
      display->ownership_event().signal(
          static_cast<uint32_t>(InputOwnershipSignal::kDisplayUnowned),
          static_cast<uint32_t>(InputOwnershipSignal::kDisplayPlatformOwned));
    } else {
      display->ownership_event().signal(
          static_cast<uint32_t>(InputOwnershipSignal::kDisplayPlatformOwned),
          static_cast<uint32_t>(InputOwnershipSignal::kDisplayUnowned));
    }
  }
}

void DisplayManager::ConnectVsyncEnabledRequester(Display& display) {
  FX_DCHECK(coordinator_proxy_);
  // `Display` is shared (`FrameScheduler`, `App`, ...) and may outlive `DisplayManager`, so do not
  // capture `this`.
  display.SetVsyncEnabledRequester(
      [weak_proxy = std::weak_ptr<CoordinatorProxy>(coordinator_proxy_),
       display_id = display.display_id()](bool enabled) {
        if (auto proxy = weak_proxy.lock()) {
          proxy->SetVsyncEnabled(display_id, enabled);
        }
      });
}

void DisplayManager::AcknowledgeVsyncIfNeeded(WireDisplayId display_id, WireVsyncAckCookie cookie) {
  if (cookie.value == fuchsia_hardware_display_types::kInvalidDispId) {
    return;
  }
  FLATLAND_VERBOSE_LOG << "DisplayManager::AcknowledgeVsyncIfNeeded(): display_id="
                       << display_id.value << "  cookie=" << cookie.value;
  [[maybe_unused]] fidl::OneWayStatus acknowledge_vsync_result =
      coordinator_proxy_->raw()->AcknowledgeVsync(cookie.value);
}

void DisplayManager::OnLegacyVsync(WireDisplayId display_id, zx::time_monotonic timestamp,
                                   WireConfigStamp displayed_config_stamp,
                                   WireVsyncAckCookie cookie) {
  // Legacy `OnVsync` can arrive only before the connection's first `SetVsyncEnabled` takes effect,
  // including when no display is ever attached (for example when `i_can_haz_display_id` filters
  // out every display). Neither can carry a Scenic stamp. Ignore it, but still ack so the
  // connection is never throttled.
  AcknowledgeVsyncIfNeeded(display_id, cookie);
  TRACE_INSTANT("gfx", "DisplayManager::OnVsync[legacy-ignored]", TRACE_SCOPE_PROCESS, "display_id",
                display_id.value, "stamp", displayed_config_stamp.value);
}

void DisplayManager::OnVsync2(WireDisplayId display_id, zx::time_monotonic timestamp,
                              WireVsyncAckCookie cookie) {
  AcknowledgeVsyncIfNeeded(display_id, cookie);
  auto it = displays_.find(DisplayId(display_id));
  if (it == displays_.end()) {
    FLATLAND_VERBOSE_LOG << "DisplayManager::OnVsync2(): ignoring vsync for unknown display_id="
                         << display_id.value;
    return;
  }
  last_vsync_timestamp_ = timestamp;
  it->second->OnVsync(timestamp);
}

void DisplayManager::OnConfigLatched(WireDisplayId display_id, zx::time_monotonic timestamp,
                                     WireConfigStamp latched_config_stamp) {
  auto it = displays_.find(DisplayId(display_id));
  if (it == displays_.end()) {
    FLATLAND_VERBOSE_LOG
        << "DisplayManager::OnConfigLatched(): ignoring latch for unknown display_id="
        << display_id.value;
    return;
  }
  last_config_latched_timestamp_ = timestamp;
  it->second->OnConfigLatched(timestamp, latched_config_stamp);
}

}  // namespace display
