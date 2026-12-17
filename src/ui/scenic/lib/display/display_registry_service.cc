// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/display_registry_service.h"

#include <fidl/fuchsia.math/cpp/fidl.h>
#include <lib/syslog/cpp/macros.h>

#include <optional>
#include <vector>

namespace display {

namespace {

std::optional<fuchsia_hardware_display_types::PowerMode> ToHardwarePowerMode(
    fuchsia_ui_display_singleton::PowerMode mode) {
  switch (mode) {
    case fuchsia_ui_display_singleton::PowerMode::kOff:
      return fuchsia_hardware_display_types::PowerMode::kOff;
    case fuchsia_ui_display_singleton::PowerMode::kOn:
      return fuchsia_hardware_display_types::PowerMode::kOn;
    case fuchsia_ui_display_singleton::PowerMode::kDoze:
      return fuchsia_hardware_display_types::PowerMode::kDoze;
    case fuchsia_ui_display_singleton::PowerMode::kDozeSuspend:
      return fuchsia_hardware_display_types::PowerMode::kDozeSuspend;
    default:
      return std::nullopt;
  }
}

fuchsia_ui_display_singleton::PowerMode FromHardwarePowerMode(
    fuchsia_hardware_display_types::PowerMode mode) {
  switch (mode) {
    case fuchsia_hardware_display_types::PowerMode::kOff:
      return fuchsia_ui_display_singleton::PowerMode::kOff;
    case fuchsia_hardware_display_types::PowerMode::kDoze:
      return fuchsia_ui_display_singleton::PowerMode::kDoze;
    case fuchsia_hardware_display_types::PowerMode::kDozeSuspend:
      return fuchsia_ui_display_singleton::PowerMode::kDozeSuspend;
    case fuchsia_hardware_display_types::PowerMode::kOn:
    default:
      return fuchsia_ui_display_singleton::PowerMode::kOn;
  }
}

}  // namespace

DisplayRegistryService::DisplayRegistryService(async_dispatcher_t* dispatcher,
                                               DisplayManager& display_manager,
                                               SetPowerModeFunc set_power_mode,
                                               CreateVsyncSourceFunc create_vsync_source,
                                               CreateFlatlandDisplayFunc create_flatland_display)
    : dispatcher_(dispatcher),
      display_manager_(display_manager),
      set_power_mode_(std::move(set_power_mode)),
      create_vsync_source_(std::move(create_vsync_source)),
      create_flatland_display_(std::move(create_flatland_display)) {}

void DisplayRegistryService::CreateBinding(
    fidl::ServerEnd<fuchsia_ui_composition_internal::DisplayRegistry> server_end) {
  const uint64_t id = next_connection_id_++;
  connections_.emplace(id,
                       std::make_unique<Connection>(dispatcher_, *this, id, std::move(server_end)));
}

void DisplayRegistryService::NotifyDisplaysChanged() {
  ++generation_;
  for (auto& [_, conn] : connections_) {
    conn->MaybeRespondToWatcher();
  }
}

void DisplayRegistryService::OnDisplayPowerModeChanged(
    DisplayId display_id, fuchsia_hardware_display_types::PowerMode mode) {
  const auto singleton_mode = FromHardwarePowerMode(mode);
  auto it = power_modes_.find(display_id);
  const auto current_mode =
      it != power_modes_.end() ? it->second : fuchsia_ui_display_singleton::PowerMode::kOn;
  if (current_mode == singleton_mode) {
    return;
  }
  power_modes_[display_id] = singleton_mode;
  NotifyDisplaysChanged();
}

void DisplayRegistryService::OnDisplayRemoved(DisplayId display_id) {
  power_modes_.erase(display_id);
  NotifyDisplaysChanged();
}

fuchsia_ui_composition_internal::DisplayRegistryWatchDisplaysResponse
DisplayRegistryService::BuildDisplaysResponse() const {
  std::vector<fuchsia_ui_composition_internal::DisplayDescriptor> descriptors;
  const auto& displays = display_manager_.displays();
  descriptors.reserve(displays.size());
  const Display* default_display = display_manager_.default_display();

  for (const auto& [display_id, display] : displays) {
    if (!display) {
      continue;
    }
    const glm::vec2 dpr = display->device_pixel_ratio();
    fuchsia_ui_display_singleton::Metrics metrics;
    metrics.extent_in_px(fuchsia_math::SizeU{display->width_in_px(), display->height_in_px()});
    metrics.extent_in_mm(fuchsia_math::SizeU{display->width_in_mm(), display->height_in_mm()});
    metrics.recommended_device_pixel_ratio(fuchsia_math::VecF{dpr.x, dpr.y});
    metrics.maximum_refresh_rate_in_millihertz(display->maximum_refresh_rate_in_millihertz());
    metrics.vsync_period(display->vsync_period().get());
    if (display->vrr_config().has_value()) {
      metrics.vrr_config(*display->vrr_config());
    }

    auto power_it = power_modes_.find(display_id);
    const auto power_mode = power_it != power_modes_.end()
                                ? power_it->second
                                : fuchsia_ui_display_singleton::PowerMode::kOn;

    fuchsia_ui_composition_internal::DisplayDescriptor desc;
    desc.display_id(fuchsia_hardware_display_types::DisplayId(display_id.value()));
    desc.metrics(std::move(metrics));
    desc.is_primary(default_display != nullptr && default_display->display_id() == display_id);
    desc.power_mode(power_mode);
    descriptors.push_back(std::move(desc));
  }

  fuchsia_ui_composition_internal::DisplayRegistryWatchDisplaysResponse response;
  response.displays(std::move(descriptors));
  return response;
}

DisplayRegistryService::Connection::Connection(
    async_dispatcher_t* dispatcher, DisplayRegistryService& owner, uint64_t id,
    fidl::ServerEnd<fuchsia_ui_composition_internal::DisplayRegistry> server_end)
    : owner_(owner),
      id_(id),
      binding_(dispatcher, std::move(server_end), this,
               [this](fidl::UnbindInfo) { owner_.connections_.erase(id_); }) {}

void DisplayRegistryService::Connection::MaybeRespondToWatcher() {
  if (!pending_watch_.has_value() || last_sent_generation_ == owner_.generation_) {
    return;
  }
  auto completer = std::move(*pending_watch_);
  pending_watch_.reset();
  last_sent_generation_ = owner_.generation_;
  completer.Reply(owner_.BuildDisplaysResponse());
}

void DisplayRegistryService::Connection::WatchDisplays(WatchDisplaysCompleter::Sync& completer) {
  if (pending_watch_.has_value()) {
    FX_LOGS(WARNING) << "DisplayRegistry: concurrent WatchDisplays() call; closing channel.";
    pending_watch_->Close(ZX_ERR_BAD_STATE);
    pending_watch_.reset();
    completer.Close(ZX_ERR_BAD_STATE);
    return;
  }
  if (last_sent_generation_ != owner_.generation_) {
    last_sent_generation_ = owner_.generation_;
    completer.Reply(owner_.BuildDisplaysResponse());
    return;
  }
  pending_watch_.emplace(completer.ToAsync());
}

void DisplayRegistryService::Connection::SetPowerMode(SetPowerModeRequest& request,
                                                      SetPowerModeCompleter::Sync& completer) {
  const auto hw_mode = ToHardwarePowerMode(request.power_mode());
  if (!hw_mode.has_value()) {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
    return;
  }
  const DisplayId display_id(request.display_id().value());
  const zx_status_t status = owner_.set_power_mode_(display_id, *hw_mode);
  if (status != ZX_OK) {
    completer.Reply(fit::error(status));
    return;
  }
  completer.Reply(fit::ok());
}

void DisplayRegistryService::Connection::CreateVsyncSource(
    CreateVsyncSourceRequest& request, CreateVsyncSourceCompleter::Sync& completer) {
  const DisplayId display_id(request.display_id().value());
  const zx_status_t status =
      owner_.create_vsync_source_(display_id, std::move(request.server_end()));
  if (status != ZX_OK) {
    completer.Reply(fit::error(status));
    return;
  }
  completer.Reply(fit::ok());
}

void DisplayRegistryService::Connection::CreateFlatlandDisplay(
    CreateFlatlandDisplayRequest& request, CreateFlatlandDisplayCompleter::Sync& completer) {
  const DisplayId display_id(request.display_id().value());
  const zx_status_t status =
      owner_.create_flatland_display_(display_id, std::move(request.server_end()));
  if (status != ZX_OK) {
    completer.Reply(fit::error(status));
    return;
  }
  completer.Reply(fit::ok());
}

void DisplayRegistryService::Connection::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_ui_composition_internal::DisplayRegistry> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {
  FX_LOGS(WARNING) << "DisplayRegistry: unknown method ordinal " << metadata.method_ordinal;
}

}  // namespace display
