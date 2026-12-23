// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/coordinator/controller.h"

#include <lib/async/cpp/task.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fit/function.h>
#include <lib/stdcompat/inplace_vector.h>
#include <lib/trace/event.h>
#include <lib/zbi-format/graphics.h>
#include <lib/zx/channel.h>
#include <lib/zx/clock.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <threads.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/syscalls.h>
#include <zircon/threads.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <algorithm>
#include <cinttypes>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <optional>
#include <span>
#include <utility>
#include <vector>

#include <fbl/alloc_checker.h>
#include <fbl/array.h>
#include <fbl/ref_ptr.h>
#include <fbl/vector.h>

#include "src/graphics/display/drivers/coordinator/added-display-info.h"
#include "src/graphics/display/drivers/coordinator/client-id.h"
#include "src/graphics/display/drivers/coordinator/client-set.h"
#include "src/graphics/display/drivers/coordinator/client.h"
#include "src/graphics/display/drivers/coordinator/display-config.h"
#include "src/graphics/display/drivers/coordinator/display-info.h"
#include "src/graphics/display/drivers/coordinator/image.h"
#include "src/graphics/display/drivers/coordinator/layer.h"
#include "src/graphics/display/drivers/coordinator/post-display-task.h"
#include "src/graphics/display/drivers/coordinator/vsync-monitor.h"
#include "src/graphics/display/lib/api-types/cpp/client-priority.h"
#include "src/graphics/display/lib/api-types/cpp/config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/display-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-buffer-collection-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-capture-image-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/mode-and-id.h"
#include "src/graphics/display/lib/api-types/cpp/mode-id.h"
#include "src/graphics/display/lib/api-types/cpp/pixel-format.h"

namespace fidl_display = fuchsia_hardware_display;

namespace display_coordinator {

namespace {

void EmitLegacyVsyncTraceEvents(display::DisplayId display_id) {
  // TODO(https://fxbug.dev/402445178): This trace event is load bearing for
  // fps trace processor. Remove it after changing the dependency.
  // TODO(https://fxbug.dev/589034720): Update VSYNC trace events once trace
  // processors support split OnConfigLatched / OnVsync2 events.
  TRACE_INSTANT("gfx", "VSYNC", TRACE_SCOPE_THREAD, "display_id", display_id.value());
  // Emit a counter called "VSYNC" for visualization in the Trace Viewer.
  // `vsync_edge_flag` switching between 0 and 1 counts represents one vsync
  // period.
  static bool vsync_edge_flag = false;
  TRACE_COUNTER("gfx", "VSYNC", display_id.value(), "",
                TA_UINT32(vsync_edge_flag = !vsync_edge_flag));
}

void RetireConfigsBefore(DisplayInfo& display_info,
                         display::DriverConfigStamp latched_driver_config_stamp) {
  // See Controller::SubmitConfig for more explanation of how vsync image
  // tracking works.
  //
  // If there's a pending layer change, don't process any present/retire actions
  // until the change is complete.
  if (display_info.pending_layer_change) {
    bool done =
        latched_driver_config_stamp >= display_info.pending_layer_change_driver_config_stamp;
    if (done) {
      display_info.pending_layer_change = false;
      display_info.pending_layer_change_driver_config_stamp = display::kInvalidDriverConfigStamp;
      display_info.switching_client = false;
    }
  }

  if (!display_info.pending_layer_change) {
    // Each image in the `display_info.images` set can fall into one of the
    // following cases:
    // - being displayed (its `latest_driver_config_stamp` matches the
    //   incoming `latched_driver_config_stamp` from display driver);
    // - older than the current displayed image (its
    //   `latest_driver_config_stamp` is less than the incoming
    //   `latched_driver_config_stamp`) and should be removed from
    //   DisplayInfo::images;
    // - newer than the current displayed image (its
    //   `latest_driver_config_stamp` is greater than the incoming
    //   `latched_driver_config_stamp`) and yet to be presented.
    for (auto it = display_info.images.begin(); it != display_info.images.end();) {
      bool image_should_be_removed = it->latest_driver_config_stamp < latched_driver_config_stamp;

      // Retire any images which are older than whatever is currently in their
      // layer.
      if (image_should_be_removed) {
        fbl::RefPtr<Image> removed_image = std::move(it->image);
        it = display_info.images.erase(it);
        // Older images may not be presented. Ending their flows here
        // ensures the correctness of traces.
        //
        // NOTE: If changing this flow name or ID, please also do so in the
        // corresponding FLOW_BEGIN.
        TRACE_FLOW_END("gfx", "present_image", removed_image->id().value());
      } else {
        ++it;
      }
    }
  }

  // Evict retired configurations from the queue.
  auto& config_image_queue = display_info.config_image_queue;
  while (!config_image_queue.empty() &&
         config_image_queue.front().config_stamp < latched_driver_config_stamp) {
    config_image_queue.pop();
  }

  // Since the stamps sent from Controller to drivers are in chronological
  // order, the Vsync signals Controller receives should also be in
  // chronological order as well.
  //
  // Applying empty configs won't create entries in |config_image_queue|.
  // Otherwise, we'll get the list of images used at SubmitConfig() with
  // the given `latched_driver_config_stamp`.
  // TODO(https://fxbug.dev/589034720): Review present_image trace flow
  // placement once split engine events land.
  if (!config_image_queue.empty() &&
      config_image_queue.front().config_stamp == latched_driver_config_stamp) {
    for (const auto& image : config_image_queue.front().images) {
      // End of the flow for the image going to be presented.
      //
      // NOTE: If changing this flow name or ID, please also do so in the
      // corresponding FLOW_BEGIN.
      TRACE_FLOW_END("gfx", "present_image", image.image_id.value());
    }
  }
}

}  // namespace

void Controller::AddDisplay(std::unique_ptr<AddedDisplayInfo> added_display_info) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  zx::result<std::unique_ptr<DisplayInfo>> display_info_result =
      DisplayInfo::Create(std::move(*added_display_info));
  if (display_info_result.is_error()) {
    // DisplayInfo::Create() has already logged the error.
    return;
  }
  std::unique_ptr<DisplayInfo> display_info = std::move(display_info_result).value();

  display::DisplayId display_id = display_info->id();
  const std::array<display::DisplayId, 1> added_id_candidates = {display_id};
  std::span<const display::DisplayId> added_ids(added_id_candidates);

  // TODO(https://fxbug.dev/339311596): Do not trigger the client's
  // `OnDisplaysChanged` if an added display is ignored.
  //
  // Dropping some add events can result in spurious removes, but
  // those are filtered out in the clients.
  if (!display_info->preferred_modes.is_empty()) {
    display_info->InitializeInspect(&root_);
  } else {
    fdf::warn("Ignoring display with no usable display preferred modes");
    added_ids = {};
  }

  auto display_it = displays_.find(display_id);
  if (display_it != displays_.end()) {
    fdf::warn("Display {} is already created; add display request ignored", display_id.value());
    return;
  }
  DisplayInfo& inserted_display = *display_info;
  displays_.insert(std::move(display_info));

  UpdateEngineVsyncEnabled(inserted_display);
  UpdateVsyncMonitorExpectation();

  // TODO(https://fxbug.dev/317914671): Pass parsed display metadata to driver.

  clients_.DispatchOnDisplaysChanged(added_ids, /*removed_display_ids=*/{});
}

void Controller::RemoveDisplay(display::DisplayId removed_display_id) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  std::unique_ptr<DisplayInfo> removed_display = displays_.erase(removed_display_id);
  if (!removed_display) {
    fdf::warn("Display removal references unknown display ID: {}", removed_display_id.value());
    return;
  }

  vsync_monitor_.OnDisplayRemoved(removed_display_id);
  UpdateVsyncMonitorExpectation();

  // Release references to all images on the display.
  removed_display->images.clear();

  const std::array<display::DisplayId, 1> removed_display_ids = {
      removed_display_id,
  };
  clients_.DispatchOnDisplaysChanged(/*added_display_ids=*/{}, removed_display_ids);
}

void Controller::OnDisplayAdded(std::unique_ptr<AddedDisplayInfo> added_display_info) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  // TODO(https://fxbug.dev/438325925): Remove the PostTask after this call
  // is guaranteed not to block an engine driver thread.
  zx::result<> post_task_result = display::PostTask<kDisplayTaskTargetSize>(
      *driver_dispatcher()->async_dispatcher(),
      [this, added_display_info = std::move(added_display_info)]() mutable {
        AddDisplay(std::move(added_display_info));
      });
  if (post_task_result.is_error()) {
    fdf::error("Failed to dispatch AddDisplay task: {}", post_task_result);
  }
}

void Controller::OnDisplayRemoved(display::DisplayId removed_display_id) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  // TODO(https://fxbug.dev/438325925): Remove the PostTask after this call
  // is guaranteed not to block an engine driver thread.
  zx::result<> post_task_result = display::PostTask<kDisplayTaskTargetSize>(
      *driver_dispatcher()->async_dispatcher(),
      [this, removed_display_id]() { RemoveDisplay(removed_display_id); });
  if (post_task_result.is_error()) {
    fdf::error("Failed to dispatch RemoveDisplay task: {}", post_task_result);
  }
}

void Controller::OnCaptureComplete() {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  ZX_DEBUG_ASSERT_MSG(engine_info_.has_value(),
                      "OnCaptureComplete() called before engine connection completed");

  if (!engine_info_->is_capture_supported()) {
    fdf::error("OnCaptureComplete() called by a display engine without display capture support");
    return;
  }

  // TODO(https://fxbug.dev/438325925): Remove the PostTask after this call
  // is guaranteed not to block an engine driver thread.
  zx::result<> post_task_result =
      display::PostTask<kDisplayTaskTargetSize>(*driver_dispatcher()->async_dispatcher(), [this]() {
        // Free an image that was previously used by the hardware.
        if (pending_release_capture_image_id_ != display::kInvalidDriverCaptureImageId) {
          ReleaseCaptureImage(pending_release_capture_image_id_);
          pending_release_capture_image_id_ = display::kInvalidDriverCaptureImageId;
        }

        clients_.DispatchOnCaptureComplete();
      });
  if (post_task_result.is_error()) {
    fdf::error("Failed to dispatch capture complete task: {}", post_task_result);
  }
}

void Controller::OnDisplayVsync(display::DisplayId display_id, zx::time_monotonic timestamp,
                                display::DriverConfigStamp driver_config_stamp) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  // TODO(https://fxbug.dev/438325925): Remove the PostTask after this call
  // is guaranteed not to block an engine driver thread.
  zx::result<> post_task_result = display::PostTask<kDisplayTaskTargetSize>(
      *driver_dispatcher()->async_dispatcher(),
      [this, display_id, timestamp, driver_config_stamp]() {
        ProcessDisplayVsync(display_id, timestamp, driver_config_stamp);
      });
  if (post_task_result.is_error()) {
    fdf::error("Failed to dispatch ProcessVsync task: {}", post_task_result);
  }
}

void Controller::OnDisplayVsync2(display::DisplayId display_id, zx::time_monotonic timestamp) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  // TODO(https://fxbug.dev/438325925): Remove the PostTask after this call
  // is guaranteed not to block an engine driver thread.
  zx::result<> post_task_result = display::PostTask<kDisplayTaskTargetSize>(
      *driver_dispatcher()->async_dispatcher(),
      [this, display_id, timestamp]() { ProcessDisplayVsync2(display_id, timestamp); });
  if (post_task_result.is_error()) {
    fdf::error("Failed to dispatch ProcessDisplayVsync2 task: {}", post_task_result);
  }
}

void Controller::OnDisplayConfigLatched(display::DisplayId display_id, zx::time_monotonic timestamp,
                                        display::DriverConfigStamp driver_config_stamp) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  // TODO(https://fxbug.dev/438325925): Remove the PostTask after this call
  // is guaranteed not to block an engine driver thread.
  zx::result<> post_task_result = display::PostTask<kDisplayTaskTargetSize>(
      *driver_dispatcher()->async_dispatcher(),
      [this, display_id, timestamp, driver_config_stamp]() {
        ProcessDisplayConfigLatched(display_id, timestamp, driver_config_stamp);
      });
  if (post_task_result.is_error()) {
    fdf::error("Failed to dispatch ProcessDisplayConfigLatched task: {}", post_task_result);
  }
}

bool Controller::ComputeDesiredEngineVsyncEnabled(display::DisplayId display_id) const {
  const Client* owner = clients_.GetClientOwningDisplays();
  return owner != nullptr && owner->IsVsync2Enabled(display_id);
}

void Controller::UpdateEngineVsyncEnabled(DisplayInfo& display_info) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());
  if (unbinding_ || !engine_info_.has_value() || !engine_info_->is_split_vsync_supported()) {
    return;
  }

  const bool desired = ComputeDesiredEngineVsyncEnabled(display_info.id());
  if (desired != display_info.engine_vsync_enabled()) {
    engine_driver_client_->SetVsyncEnabled(display_info.id(), desired);
    display_info.SetEngineVsyncEnabled(desired);
  }
}

void Controller::UpdateEngineVsyncEnabledForAllDisplays() {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());
  if (unbinding_ || !engine_info_.has_value() || !engine_info_->is_split_vsync_supported()) {
    return;
  }

  for (DisplayInfo& display_info : displays_) {
    UpdateEngineVsyncEnabled(display_info);
  }
  UpdateVsyncMonitorExpectation();
}

void Controller::UpdateVsyncMonitorExpectation() {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());
  if (displays_.is_empty() || !engine_info_.has_value()) {
    vsync_monitor_.SetVsyncExpected(false);
    return;
  }

  const bool expected = std::ranges::any_of(displays_, [this](const DisplayInfo& d) {
    return !engine_info_->is_split_vsync_supported() || d.engine_vsync_enabled();
  });
  vsync_monitor_.SetVsyncExpected(expected);
}

void Controller::OnClientVsyncPreferencesChanged(const Client& client) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());
  if (&client == clients_.GetClientOwningDisplays()) {
    UpdateEngineVsyncEnabledForAllDisplays();
  }
}

void Controller::OnDisplayPowerModeChanged(display::DisplayId display_id,
                                           display::PowerMode power_mode) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());
  if (engine_info_.has_value() && engine_info_->is_split_vsync_supported()) {
    vsync_monitor_.OnDisplayPowerModeChanged(display_id, power_mode);
  }
}

void Controller::ProcessDisplayVsync(display::DisplayId display_id,
                                     zx::time_monotonic timestamp_mono,
                                     display::DriverConfigStamp driver_config_stamp) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  if (engine_info_->is_split_vsync_supported()) {
    if (!warned_legacy_vsync_on_migrated_engine_) {
      warned_legacy_vsync_on_migrated_engine_ = true;
      fdf::warn(
          "Ignoring legacy OnDisplayVsync from engine driver that reported "
          "is_split_vsync_supported=true (display ID: {})",
          display_id.value());
    }
    return;
  }

  // TODO(b/475953032): Provide actual timestamp matching `timestamp` above.
  zx::time_boot timestamp_approximate_boot = zx::clock::get_boot();

  EmitLegacyVsyncTraceEvents(display_id);
  TRACE_DURATION("gfx", "Display::Controller::OnDisplayVsync", "display_id", display_id.value());

  auto displays_it = displays_.find(display_id);
  const std::optional<zx::duration> expected_vsync_interval =
      displays_it.IsValid() ? displays_it->GetCommittedModeVsyncInterval() : std::nullopt;

  vsync_monitor_.OnVsync(display_id, timestamp_mono, timestamp_approximate_boot,
                         driver_config_stamp, expected_vsync_interval);

  if (!displays_it.IsValid()) {
    fdf::error("Dropping VSync for unknown display ID: {}", display_id.value());
    return;
  }
  DisplayInfo& display_info = *displays_it;

  const bool newly_latched =
      driver_config_stamp > display_info.latest_latched_driver_config_stamp();
  // Per the `CoordinatorListener` FIDL contract, `OnConfigLatched` must be
  // delivered before `OnVsync2` when both occur on the same hardware edge.
  if (newly_latched) {
    display_info.SetLatestLatchedDriverConfigStamp(driver_config_stamp);
    RetireConfigsBefore(display_info, driver_config_stamp);
    clients_.DispatchOnDisplayConfigLatched(display_id, timestamp_mono, driver_config_stamp);
  }

  clients_.DispatchOnDisplayVsync2(display_id, timestamp_mono);
}

void Controller::ProcessDisplayConfigLatched(display::DisplayId display_id,
                                             zx::time_monotonic timestamp_mono,
                                             display::DriverConfigStamp driver_config_stamp) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  if (!engine_info_->is_split_vsync_supported()) {
    if (!warned_config_latched_on_legacy_engine_) {
      warned_config_latched_on_legacy_engine_ = true;
      fdf::warn(
          "Ignoring OnDisplayConfigLatched from engine driver that reported "
          "is_split_vsync_supported=false (display ID: {})",
          display_id.value());
    }
    return;
  }

  TRACE_DURATION("gfx", "Display::Controller::OnDisplayConfigLatched", "display_id",
                 display_id.value(), "config_stamp", driver_config_stamp.value());

  auto displays_it = displays_.find(display_id);
  if (!displays_it.IsValid()) {
    fdf::error("Dropping OnDisplayConfigLatched for unknown display ID: {}", display_id.value());
    return;
  }
  DisplayInfo& display_info = *displays_it;

  if (driver_config_stamp <= display_info.latest_latched_driver_config_stamp()) {
    fdf::warn(
        "Ignoring non-advancing OnDisplayConfigLatched (display ID: {}, stamp: {}, latest: {})",
        display_id.value(), driver_config_stamp.value(),
        display_info.latest_latched_driver_config_stamp().value());
    return;
  }

  display_info.SetLatestLatchedDriverConfigStamp(driver_config_stamp);
  vsync_monitor_.OnConfigLatched(display_id, driver_config_stamp);
  RetireConfigsBefore(display_info, driver_config_stamp);

  if (!display_info.engine_vsync_enabled()) {
    // When `engine_vsync_enabled()` is true, `ProcessDisplayVsync2()` emits the
    // legacy VSYNC trace event instead so each hardware edge is traced once.
    // TODO(https://fxbug.dev/589034720): Update VSYNC trace events once trace
    // processors support split OnConfigLatched / OnVsync2 events.
    EmitLegacyVsyncTraceEvents(display_id);
  }

  clients_.DispatchOnDisplayConfigLatched(display_id, timestamp_mono, driver_config_stamp);
}

void Controller::ProcessDisplayVsync2(display::DisplayId display_id,
                                      zx::time_monotonic timestamp_mono) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  if (!engine_info_->is_split_vsync_supported()) {
    if (!warned_vsync2_on_legacy_engine_) {
      warned_vsync2_on_legacy_engine_ = true;
      fdf::warn(
          "Ignoring OnDisplayVsync2 from engine driver that reported "
          "is_split_vsync_supported=false (display ID: {})",
          display_id.value());
    }
    return;
  }

  // TODO(b/475953032): Provide actual timestamp matching `timestamp_mono` above.
  zx::time_boot timestamp_approximate_boot = zx::clock::get_boot();

  TRACE_DURATION("gfx", "Display::Controller::OnDisplayVsync2", "display_id", display_id.value());

  auto displays_it = displays_.find(display_id);
  const display::DriverConfigStamp latest_latched =
      displays_it.IsValid() ? displays_it->latest_latched_driver_config_stamp()
                            : display::kInvalidDriverConfigStamp;
  const std::optional<zx::duration> expected_vsync_interval =
      displays_it.IsValid() ? displays_it->GetCommittedModeVsyncInterval() : std::nullopt;

  vsync_monitor_.OnVsync(display_id, timestamp_mono, timestamp_approximate_boot, latest_latched,
                         expected_vsync_interval);

  if (!displays_it.IsValid()) {
    fdf::error("Dropping OnDisplayVsync2 for unknown display ID: {}", display_id.value());
    return;
  }

  // TODO(https://fxbug.dev/589034720): Update VSYNC trace events once trace
  // processors support split OnConfigLatched / OnVsync2 events.
  EmitLegacyVsyncTraceEvents(display_id);

  clients_.DispatchOnDisplayVsync2(display_id, timestamp_mono);
}

void Controller::SubmitConfig(DisplayConfig& display_config,
                              display::ConfigStamp client_config_stamp, ClientId client_id) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  zx::time_monotonic timestamp_mono = zx::clock::get_monotonic();
  zx::time_boot timestamp_boot = zx::clock::get_boot();

  last_valid_apply_config_timestamp_ns_property_.Set(timestamp_mono.get());
  last_valid_apply_config_timestamp_mono_ns_property_.Set(timestamp_mono.get());
  last_valid_apply_config_timestamp_boot_ns_property_.Set(timestamp_boot.get());

  const zx::duration interval_mono = timestamp_mono - last_valid_apply_config_timestamp_mono_;
  last_valid_apply_config_interval_ns_property_.Set(interval_mono.get());
  last_valid_apply_config_duration_mono_ns_property_.Set(interval_mono.get());

  const zx::duration interval_boot = timestamp_boot - last_valid_apply_config_timestamp_boot_;
  last_valid_apply_config_duration_boot_ns_property_.Set(interval_boot.get());

  last_valid_apply_config_timestamp_mono_ = timestamp_mono;
  last_valid_apply_config_timestamp_boot_ = timestamp_boot;

  last_valid_apply_config_config_stamp_property_.Set(client_config_stamp.value());

  // The submitted configuration's stamp.
  display::DriverConfigStamp driver_config_stamp = {};
  cpp26::inplace_vector<display::DriverLayer, display::EngineInfo::kMaxAllowedMaxLayerCount>
      driver_layers;

  {
    bool switching_client = client_id != applied_client_id_;

    ++last_issued_driver_config_stamp_;
    driver_config_stamp = last_issued_driver_config_stamp_;

    auto displays_it = displays_.find(display_config.id());
    if (!displays_it.IsValid()) {
      fdf::warn("SubmitConfig(): Cannot find display with id {}", display_config.id());
      return;
    }
    DisplayInfo& display_info = *displays_it;

    display_info.config_image_queue.push({.config_stamp = driver_config_stamp, .images = {}});

    display_info.switching_client = switching_client;
    display_info.pending_layer_change = display_config.commit_layer_change();
    if (display_info.pending_layer_change) {
      display_info.pending_layer_change_driver_config_stamp = driver_config_stamp;
    }
    display_info.layer_count = display_config.committed_config().layer_count;
    display_info.committed_mode_id = display_config.committed_config().mode_id;

    if (display_info.layer_count == 0) {
      // TODO(https://fxbug.dev/336394440): Make this a fatal error.
      fdf::warn("SubmitConfig(): config doesn't have any valid layer; skipped");
      return;
    }

    ZX_DEBUG_ASSERT(driver_layers.empty());
    for (const LayerNode& committed_layer_node : display_config.get_committed_layers()) {
      const Layer* committed_layer = committed_layer_node.layer;
      driver_layers.push_back(committed_layer->committed_driver_layer_config());
      fbl::RefPtr<Image> applied_image = committed_layer->committed_image();

      if (committed_layer->is_skipped() || applied_image == nullptr) {
        continue;
      }

      // NOTE: If changing this flow name or ID, please also do so in the
      // corresponding FLOW_END.
      TRACE_FLOW_BEGIN("gfx", "present_image", applied_image->id().value());

      // Keep the entry at the back of this display's list with the new stamp
      // without removing `applied_image` from any other display's list.
      auto existing_it = std::ranges::find_if(
          display_info.images,
          [&](const DisplayInfo::PresentedImage& entry) { return entry.image == applied_image; });
      if (existing_it != display_info.images.end()) {
        display_info.images.erase(existing_it);
      }
      display_info.images.push_back(DisplayInfo::PresentedImage{
          .image = applied_image,
          .latest_driver_config_stamp = driver_config_stamp,
      });
      display_info.config_image_queue.back().images.push_back(
          {.image_id = applied_image->id(), .client_id = applied_image->client_id()});
    }

    applied_client_id_ = client_id;

    Client* client_owning_displays = clients_.GetClientOwningDisplays();
    if (client_owning_displays != nullptr) {
      if (switching_client) {
        client_owning_displays->SubmitSpecialConfigs();
      }

      client_owning_displays->UpdateConfigStampMapping({
          .display_id = display_config.id(),
          .driver_stamp = driver_config_stamp,
          .client_stamp = client_config_stamp,
      });
    }
  }

  DriverDisplayConfig driver_display_config = display_config.committed_config();
  // Populated by Client::SubmitConfig().
  ZX_DEBUG_ASSERT(static_cast<size_t>(driver_display_config.layer_count) == driver_layers.size());

  engine_driver_client_->SubmitConfiguration(driver_display_config, driver_layers,
                                             driver_config_stamp);
  if (engine_info_->is_split_vsync_supported()) {
    vsync_monitor_.OnConfigSubmitted(display_config.id(), driver_config_stamp);
  }
}

void Controller::ImageWillBeDestroyed(display::DriverImageId driver_image_id) {
  engine_driver_client_->ReleaseImage(driver_image_id);
}

void Controller::ReleaseCaptureImage(display::DriverCaptureImageId driver_capture_image_id) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());
  ZX_DEBUG_ASSERT_MSG(engine_info_.has_value(),
                      "CaptureImage created before engine connection completed");
  ZX_DEBUG_ASSERT_MSG(engine_info_->is_capture_supported(),
                      "CaptureImage created by engine without capture support");

  if (driver_capture_image_id == display::kInvalidDriverCaptureImageId) {
    return;
  }

  const zx::result<> result = engine_driver_client_->ReleaseCapture(driver_capture_image_id);
  if (result.is_error() && result.error_value() == ZX_ERR_SHOULD_WAIT) {
    ZX_DEBUG_ASSERT_MSG(pending_release_capture_image_id_ == display::kInvalidDriverCaptureImageId,
                        "multiple pending releases for capture images");
    // Delay the image release until the hardware is done.
    pending_release_capture_image_id_ = driver_capture_image_id;
  }
}

void Controller::OnClientDisconnected(Client* client) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());
  ZX_DEBUG_ASSERT(client != nullptr);

  if (unbinding_) {
    return;
  }

  // `ClientSet::OnClientDisconnected()` logs the client disconnection.
  clients_.OnClientDisconnected(client);
  UpdateEngineVsyncEnabledForAllDisplays();
}

zx::result<std::span<const display::ModeAndId>> Controller::GetDisplayPreferredModes(
    display::DisplayId display_id) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  if (unbinding_) {
    return zx::error(ZX_ERR_BAD_STATE);
  }

  auto displays_it = displays_.find(display_id);
  if (!displays_it.IsValid()) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  const DisplayInfo& display_info = *displays_it;
  return zx::ok(std::span(display_info.preferred_modes));
}

zx::result<fbl::Vector<display::PixelFormat>> Controller::GetSupportedPixelFormats(
    display::DisplayId display_id) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  auto displays_it = displays_.find(display_id);
  if (!displays_it.IsValid()) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  const DisplayInfo& display_info = *displays_it;

  fbl::AllocChecker alloc_checker;
  fbl::Vector<display::PixelFormat> pixel_formats;
  pixel_formats.reserve(display_info.pixel_formats.size(), &alloc_checker);
  if (!alloc_checker.check()) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  std::ranges::copy(display_info.pixel_formats, std::back_inserter(pixel_formats));
  ZX_DEBUG_ASSERT(pixel_formats.size() == display_info.pixel_formats.size());

  return zx::ok(std::move(pixel_formats));
}

zx::result<> Controller::CreateClient(
    display::ClientPriority client_priority,
    fidl::ServerEnd<fidl_display::Coordinator> coordinator_server_end,
    fidl::ClientEnd<fuchsia_hardware_display::CoordinatorListener>
        coordinator_listener_client_end) {
  ZX_DEBUG_ASSERT(client_priority != display::ClientPriority::kInvalid);
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  if (unbinding_) {
    fdf::debug("Client connected during unbind");
    return zx::error(ZX_ERR_UNAVAILABLE);
  }

  cpp26::inplace_vector<display::DisplayId,
                        display::EngineInfo::kMaxAllowedMaxConnectedDisplayCount>
      current_display_ids;
  for (const DisplayInfo& display : displays_) {
    current_display_ids.push_back(display.id());
  }
  ZX_DEBUG_ASSERT(current_display_ids.size() == displays_.size());

  zx::result<> connect_result = clients_.ConnectClient(this, client_priority, current_display_ids,
                                                       std::move(coordinator_server_end),
                                                       std::move(coordinator_listener_client_end));
  if (connect_result.is_error()) {
    fdf::debug("Failed to connect client: {}", connect_result.status_string());
    return connect_result.take_error();
  }
  UpdateEngineVsyncEnabledForAllDisplays();
  return zx::ok();
}

display::DriverBufferCollectionId Controller::GetNextDriverBufferCollectionId() {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  return next_driver_buffer_collection_id_++;
}

zx::result<> Controller::ImportImage(ClientId client_id, display::ImageId image_id,
                                     const display::ImageMetadata& image_metadata,
                                     display::DriverBufferCollectionId driver_buffer_collection_id,
                                     uint32_t buffer_index) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());
  ZX_DEBUG_ASSERT(!unbinding_);

  // Allocated before the engine call, so posting the completion task cannot
  // fail for lack of memory while a client waits for the reply. The callback
  // below fits in `ImportImageCallback`'s inline storage.
  fbl::AllocChecker alloc_checker;
  auto completion_task_state = fbl::make_unique_checked<DisplayTaskState>(&alloc_checker);
  if (!alloc_checker.check()) {
    fdf::error("Failed to allocate memory for ImportImage completion task");
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  ++outstanding_imports_by_collection_[driver_buffer_collection_id].count;

  // Capturing `this` is safe, because `engine_driver_client_` drops outstanding
  // callbacks when it is destroyed, and the Controller outlives the driver
  // dispatcher, which drops pending tasks when it shuts down.
  engine_driver_client_->ImportImage(
      image_metadata, driver_buffer_collection_id, buffer_index,
      [this, client_id, image_id, driver_buffer_collection_id,
       completion_task_state =
           std::move(completion_task_state)](zx::result<display::DriverImageId> result) mutable {
        // The callback may run on an engine driver thread, while the engine
        // driver waits for it to return.
        //
        // TODO(https://fxbug.dev/438325925): Remove the PostTask after this call
        // is guaranteed not to block an engine driver thread.
        zx::result<> post_task_result = display::PostTask<kDisplayTaskTargetSize>(
            std::move(completion_task_state), *driver_dispatcher()->async_dispatcher(),
            [this, client_id, image_id, driver_buffer_collection_id, result]() {
              OnImportImageComplete(client_id, image_id, driver_buffer_collection_id, result);
            });
        if (post_task_result.is_error()) {
          // The driver dispatcher is shutting down, so `PrepareStop()` has
          // already closed all client connections.
          fdf::error("Failed to dispatch ImportImage completion task: {}", post_task_result);
        }
      });
  return zx::ok();
}

void Controller::OnImportImageComplete(
    ClientId client_id, display::ImageId image_id,
    display::DriverBufferCollectionId driver_buffer_collection_id,
    zx::result<display::DriverImageId> result) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  if (unbinding_) {
    // `PrepareStop()` has run, after which the coordinator stops tracking
    // engine driver resources, as it does for displayed images. The engine
    // driver keeps the image and the buffer collection; this assumes that the
    // engine driver is torn down with the coordinator. Driver stop does not
    // wait for outstanding imports, so a stalled import cannot block it.
    return;
  }

  Client* client = clients_.FindClientById(client_id);
  if (client != nullptr) {
    client->OnImportImageComplete(image_id, result);
  } else if (result.is_ok()) {
    // The client disconnected while the import was outstanding.
    engine_driver_client_->ReleaseImage(result.value());
  }

  auto collection_imports_it = outstanding_imports_by_collection_.find(driver_buffer_collection_id);
  ZX_ASSERT(collection_imports_it != outstanding_imports_by_collection_.end());
  ZX_DEBUG_ASSERT(collection_imports_it->second.count > 0);
  --collection_imports_it->second.count;
  if (collection_imports_it->second.count == 0) {
    const bool release_deferred = collection_imports_it->second.release_deferred;
    outstanding_imports_by_collection_.erase(collection_imports_it);
    if (release_deferred) {
      ReleaseDriverBufferCollection(driver_buffer_collection_id);
    }
  }
}

void Controller::ReleaseDriverBufferCollection(
    display::DriverBufferCollectionId driver_buffer_collection_id) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  auto collection_imports_it = outstanding_imports_by_collection_.find(driver_buffer_collection_id);
  if (collection_imports_it != outstanding_imports_by_collection_.end()) {
    ZX_DEBUG_ASSERT(!collection_imports_it->second.release_deferred);
    collection_imports_it->second.release_deferred = true;
    return;
  }

  zx::result<> result = engine_driver_client_->ReleaseBufferCollection(driver_buffer_collection_id);
  if (result.is_error()) {
    // TODO(https://fxbug.dev/42180237): Consider handling the error instead of ignoring it.
    fdf::warn("Failed to release buffer collection {} on driver: {}",
              driver_buffer_collection_id.value(), result.status_string());
  }
}

void Controller::OpenCoordinator(OpenCoordinatorRequestView request,
                                 OpenCoordinatorCompleter::Sync& completer) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  if (!request->has_coordinator()) {
    fdf::error("OpenCoordinator() missing required table entry: coordinator");
    completer.Close(ZX_ERR_INVALID_ARGS);
    return;
  }
  if (!request->has_coordinator_listener()) {
    fdf::error("OpenCoordinator() missing required table entry: coordinator_listener");
    completer.Close(ZX_ERR_INVALID_ARGS);
    return;
  }

  if (!request->has_priority()) {
    fdf::error("OpenCoordinator() missing required table entry: priority");
    completer.Close(ZX_ERR_INVALID_ARGS);
    return;
  }

  zx::result<> create_client_result =
      CreateClient(display::ClientPriority(request->priority().value),
                   std::move(request->coordinator()), std::move(request->coordinator_listener()));
  if (create_client_result.is_error()) {
    completer.ReplyError(create_client_result.error_value());
    return;
  }

  completer.ReplySuccess();
}

// static
zx::result<std::unique_ptr<Controller>> Controller::Create(
    std::unique_ptr<EngineDriverClient> engine_driver_client,
    fdf::UnownedSynchronizedDispatcher driver_dispatcher, inspect::Inspector inspector,
    uint32_t fallback_horizontal_size_mm, uint32_t fallback_vertical_size_mm) {
  fbl::AllocChecker alloc_checker;

  auto controller = fbl::make_unique_checked<Controller>(
      &alloc_checker, std::move(engine_driver_client), std::move(driver_dispatcher),
      std::move(inspector), fallback_horizontal_size_mm, fallback_vertical_size_mm);
  if (!alloc_checker.check()) {
    fdf::error("Failed to allocate memory for Controller");
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  zx::result<> initialize_result = controller->Initialize();
  if (initialize_result.is_error()) {
    fdf::error("Failed to initialize the Controller device: {}", initialize_result);
    return initialize_result.take_error();
  }

  return zx::ok(std::move(controller));
}

zx::result<> Controller::Initialize() {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());

  // No displays are attached yet, so start `VsyncMonitor` paused before
  // `Initialize()` (and before `engine_info_` is populated below).
  vsync_monitor_.SetVsyncExpected(false);
  zx::result<> vsync_monitor_init_result = vsync_monitor_.Initialize();
  if (vsync_monitor_init_result.is_error()) {
    // VsyncMonitor::Init() logged the error.
    return vsync_monitor_init_result.take_error();
  }

  auto [fidl_listener_client, fidl_listener_server] =
      fdf::Endpoints<fuchsia_hardware_display_engine::EngineListener>::Create();
  engine_listener_fidl_adapter_.CreateHandler()(std::move(fidl_listener_server));

  engine_info_ =
      engine_driver_client_->CompleteCoordinatorConnection(std::move(fidl_listener_client));
  fdf::info(
      "Engine capabilities - max layers: {}, max displays: {}, display capture: {}, split vsync: "
      "{}",
      engine_info_->max_layer_count(), engine_info_->max_connected_display_count(),
      engine_info_->is_capture_supported() ? "yes" : "no",
      engine_info_->is_split_vsync_supported() ? "yes" : "no");
  root_.RecordBool("is_split_vsync_supported", engine_info_->is_split_vsync_supported());

  return zx::ok();
}

void Controller::PrepareStop() {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());
  fdf::info("Controller::PrepareStop started");

  {
    unbinding_ = true;
    clients_.Clear();

    vsync_monitor_.Deinitialize();

    // Once this call completes, the engine driver will no longer send events.
    // This means it's safe to stop keeping track of imported resources.
    engine_driver_client_->UnsetListener();

    // Dispose of all images without calling ReleaseImage().
    for (DisplayInfo& display : displays_) {
      while (!display.images.empty()) {
        fbl::RefPtr<Image> displayed_image = std::move(display.images.front().image);
        display.images.pop_front();
        displayed_image->MarkDisposed();
      }
    }
  }

  fdf::info("Controller::PrepareStop finished");
}

Controller::Controller(std::unique_ptr<EngineDriverClient> engine_driver_client,
                       fdf::UnownedSynchronizedDispatcher driver_dispatcher,
                       inspect::Inspector inspector, uint32_t fallback_horizontal_size_mm,
                       uint32_t fallback_vertical_size_mm)
    : inspector_(std::move(inspector)),
      root_(inspector_.GetRoot().CreateChild("display")),
      driver_dispatcher_(std::move(driver_dispatcher)),
      engine_listener_fidl_adapter_(this, driver_dispatcher_->borrow()),
      vsync_monitor_(root_.CreateChild("vsync_monitor"), driver_dispatcher_->async_dispatcher()),
      engine_driver_client_(std::move(engine_driver_client)),
      clients_(root_.CreateChild("clients")),
      fallback_horizontal_size_mm_(fallback_horizontal_size_mm),
      fallback_vertical_size_mm_(fallback_vertical_size_mm) {
  ZX_DEBUG_ASSERT(IsRunningOnDriverDispatcher());
  ZX_DEBUG_ASSERT(engine_driver_client_ != nullptr);

  // TODO(b/475953032): Remove this metric once the "mono_ns" flavor is used.
  // Here and below, too.
  last_valid_apply_config_timestamp_ns_property_ =
      root_.CreateUint("last_valid_apply_config_timestamp_ns", 0);
  last_valid_apply_config_timestamp_mono_ns_property_ =
      root_.CreateUint("last_valid_apply_config_timestamp_mono_ns", 0);
  last_valid_apply_config_timestamp_boot_ns_property_ =
      root_.CreateUint("last_valid_apply_config_timestamp_boot_ns", 0);

  last_valid_apply_config_interval_ns_property_ =
      root_.CreateUint("last_valid_apply_config_interval_ns", 0);
  last_valid_apply_config_duration_mono_ns_property_ =
      root_.CreateUint("last_valid_apply_config_duration_mono_ns", 0);
  last_valid_apply_config_duration_boot_ns_property_ =
      root_.CreateUint("last_valid_apply_config_duration_boot_ns", 0);

  last_valid_apply_config_config_stamp_property_ =
      root_.CreateUint("last_valid_apply_config_stamp", display::kInvalidConfigStamp.value());
}

Controller::~Controller() { fdf::info("Controller::~Controller"); }

}  // namespace display_coordinator
