// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_DISPLAY_DISPLAY_REGISTRY_SERVICE_H_
#define SRC_UI_SCENIC_LIB_DISPLAY_DISPLAY_REGISTRY_SERVICE_H_

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition.internal/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <fidl/fuchsia.ui.display.singleton/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>

#include <cstdint>
#include <map>
#include <memory>
#include <optional>
#include <unordered_map>

#include "src/ui/scenic/lib/display/display_manager.h"

namespace display {

// Serves `fuchsia.ui.composition.internal.DisplayRegistry` for multi-display discovery,
// per-display power control, per-display VSync binding, and per-display FlatlandDisplay creation.
//
// All calls happen on the main dispatcher thread where this class is constructed.
class DisplayRegistryService {
 public:
  using SetPowerModeFunc =
      fit::function<zx_status_t(DisplayId, fuchsia_hardware_display_types::PowerMode)>;
  using CreateVsyncSourceFunc = fit::function<zx_status_t(
      DisplayId, fidl::ServerEnd<fuchsia_ui_display_singleton::VsyncSource>)>;
  using CreateFlatlandDisplayFunc = fit::function<zx_status_t(
      DisplayId, fidl::ServerEnd<fuchsia_ui_composition::FlatlandDisplay>)>;

  DisplayRegistryService(async_dispatcher_t* dispatcher, DisplayManager& display_manager,
                         SetPowerModeFunc set_power_mode, CreateVsyncSourceFunc create_vsync_source,
                         CreateFlatlandDisplayFunc create_flatland_display);
  ~DisplayRegistryService() = default;

  void CreateBinding(fidl::ServerEnd<fuchsia_ui_composition_internal::DisplayRegistry> server_end);

  // Notifies all connected `WatchDisplays()` hanging-get clients that the set of displays or
  // their power mode has changed.
  void NotifyDisplaysChanged();

  // Records a display's power mode (e.g. when updated via singleton DisplayPower) and notifies
  // watchers if it changed.
  void OnDisplayPowerModeChanged(DisplayId display_id,
                                 fuchsia_hardware_display_types::PowerMode mode);

  // Clears tracked state for a disconnected display and notifies watchers.
  void OnDisplayRemoved(DisplayId display_id);

 private:
  class Connection : public fidl::Server<fuchsia_ui_composition_internal::DisplayRegistry> {
   public:
    Connection(async_dispatcher_t* dispatcher, DisplayRegistryService& owner, uint64_t id,
               fidl::ServerEnd<fuchsia_ui_composition_internal::DisplayRegistry> server_end);

    void MaybeRespondToWatcher();

   private:
    void WatchDisplays(WatchDisplaysCompleter::Sync& completer) override;
    void SetPowerMode(SetPowerModeRequest& request,
                      SetPowerModeCompleter::Sync& completer) override;
    void CreateVsyncSource(CreateVsyncSourceRequest& request,
                           CreateVsyncSourceCompleter::Sync& completer) override;
    void CreateFlatlandDisplay(CreateFlatlandDisplayRequest& request,
                               CreateFlatlandDisplayCompleter::Sync& completer) override;
    void handle_unknown_method(
        fidl::UnknownMethodMetadata<fuchsia_ui_composition_internal::DisplayRegistry> metadata,
        fidl::UnknownMethodCompleter::Sync& completer) override;

    DisplayRegistryService& owner_;
    const uint64_t id_;
    uint64_t last_sent_generation_ = 0;
    std::optional<WatchDisplaysCompleter::Async> pending_watch_;
    fidl::ServerBinding<fuchsia_ui_composition_internal::DisplayRegistry> binding_;
  };

  fuchsia_ui_composition_internal::DisplayRegistryWatchDisplaysResponse BuildDisplaysResponse()
      const;

  async_dispatcher_t* const dispatcher_;
  DisplayManager& display_manager_;
  SetPowerModeFunc set_power_mode_;
  CreateVsyncSourceFunc create_vsync_source_;
  CreateFlatlandDisplayFunc create_flatland_display_;

  uint64_t generation_ = 1;
  uint64_t next_connection_id_ = 1;
  std::map<DisplayId, fuchsia_ui_display_singleton::PowerMode> power_modes_;
  std::unordered_map<uint64_t, std::unique_ptr<Connection>> connections_;
};

}  // namespace display

#endif  // SRC_UI_SCENIC_LIB_DISPLAY_DISPLAY_REGISTRY_SERVICE_H_
