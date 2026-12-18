// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/vsync_source.h"

#include <lib/component/incoming/cpp/protocol.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/trace/event.h>
#include <lib/zx/channel.h>
#include <zircon/types.h>

namespace display {

VsyncSource::VsyncSource(async_dispatcher_t* dispatcher, DisplayManager& display_manager,
                         fidl::ServerEnd<fuchsia_ui_display_singleton::VsyncSource> server_end,
                         std::function<void(fidl::UnbindInfo unbind_info)> close_handler,
                         std::optional<DisplayId> target_display_id)
    : binding_(dispatcher, std::move(server_end), this, std::move(close_handler)),
      display_manager_(display_manager),
      target_display_id_(target_display_id) {}

VsyncSource::~VsyncSource() { UpdateVsyncCallbackRegistration(false); }

std::shared_ptr<Display> VsyncSource::ResolveDisplay() const {
  if (target_display_id_.has_value()) {
    return display_manager_.GetDisplay(*target_display_id_);
  }
  return display_manager_.default_display_shared();
}

void VsyncSource::SetVsyncEnabled(SetVsyncEnabledRequest& request,
                                  SetVsyncEnabledCompleter::Sync& completer) {
  UpdateVsyncCallbackRegistration(request.enabled());
}

void VsyncSource::GetLastVsync(GetLastVsyncCompleter::Sync& completer) {
  auto display = ResolveDisplay();
  if (!display) {
    completer.Reply(fit::error(ZX_ERR_UNAVAILABLE));
    return;
  }

  const auto vsync_timing = display->vsync_timing();
  const zx::time timestamp = vsync_timing->last_vsync_time();
  const zx::duration vsync_period = vsync_timing->vsync_interval();
  if (timestamp <= zx::time(0) || vsync_period <= zx::duration(0)) {
    completer.Reply(fit::error(ZX_ERR_UNAVAILABLE));
    return;
  }

  completer.Reply(fit::ok(fuchsia_ui_display_singleton::VsyncSourceGetLastVsyncResponse(
      zx::time_monotonic(timestamp.get()), vsync_period.get())));
}

void VsyncSource::OnVsync(display::DisplayId display_id, zx::time_monotonic timestamp,
                          display::WireConfigStamp displayed_config_stamp) {
  TRACE_DURATION("gfx", "VsyncSource::OnVsync");
  if (!vsync_enabled())
    return;

  fuchsia_ui_display_singleton::VsyncSourceOnVsyncRequest values;
  values.timestamp(timestamp.get());
  auto result = fidl::SendEvent(binding_)->OnVsync(values);
  if (result.is_error()) {
    auto& error = result.error_value().error();
    FX_LOGS(WARNING) << "OnVsync(): error while sending FIDL event: " << error.status() << " "
                     << error.status_string();
  }
}

void VsyncSource::UpdateVsyncCallbackRegistration(bool enabled) {
  // No state change.
  if (vsync_enabled() == enabled) {
    return;
  }

  if (enabled) {
    auto display = ResolveDisplay();
    if (!display) {
      FX_LOGS(ERROR) << "No target display found. No vsyncs will be received.";
      return;
    }
    callback_id_ = display->AddVsyncCallback(fit::bind_member<&VsyncSource::OnVsync>(this));
    registered_display_ = std::move(display);
  } else {
    if (auto display = registered_display_.lock()) {
      display->RemoveVsyncCallback(callback_id_.value());
    }
    registered_display_.reset();
    callback_id_.reset();
  }
}

bool VsyncSource::vsync_enabled() const { return callback_id_.has_value(); }

}  // namespace display