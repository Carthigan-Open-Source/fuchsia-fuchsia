// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_FLATLAND_MANAGER_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_FLATLAND_MANAGER_H_

#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/executor.h>
#include <lib/async/default.h>
#include <lib/fidl/cpp/wire/channel.h>

#include <functional>
#include <map>
#include <optional>
#include <unordered_map>

#include "src/ui/scenic/lib/display/display.h"
#include "src/ui/scenic/lib/flatland/flatland.h"
#include "src/ui/scenic/lib/flatland/flatland_config.h"
#include "src/ui/scenic/lib/flatland/flatland_display.h"
#include "src/ui/scenic/lib/flatland/flatland_presenter.h"
#include "src/ui/scenic/lib/flatland/image_import/image_importer.h"
#include "src/ui/scenic/lib/flatland/link_system.h"
#include "src/ui/scenic/lib/flatland/uber_struct_system.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduler.h"
#include "src/ui/scenic/lib/scheduling/id.h"
#include "src/ui/scenic/lib/utils/dispatcher_holder.h"

namespace flatland {

class FlatlandManager {
 public:
  // `image_importer` must be non-null (`FX_CHECK`ed).
  FlatlandManager(async_dispatcher_t* dispatcher,
                  const std::shared_ptr<FlatlandPresenter>& flatland_presenter,
                  const std::shared_ptr<UberStructSystem>& uber_struct_system,
                  const std::shared_ptr<LinkSystem>& link_system,
                  std::shared_ptr<display::Display> display,
                  std::shared_ptr<ImageImporter> image_importer,
                  std::function<void(fidl::ServerEnd<fuchsia_ui_views::Focuser>, zx_koid_t)>
                      register_view_focuser,
                  std::function<void(fidl::ServerEnd<fuchsia_ui_views::ViewRefFocused>, zx_koid_t)>
                      register_view_ref_focused,
                  std::function<void(fidl::ServerEnd<fuchsia_ui_pointer::TouchSource>, zx_koid_t)>
                      register_touch_source,
                  std::function<void(fidl::ServerEnd<fuchsia_ui_pointer::MouseSource>, zx_koid_t)>
                      register_mouse_source,
                  std::function<void(fidl::ServerEnd<fuchsia_ui_pointer::TouchSourceV2>, zx_koid_t)>
                      register_touch_source_v2,
                  std::function<void(fidl::ServerEnd<fuchsia_ui_pointer::MouseSourceV2>, zx_koid_t)>
                      register_mouse_source_v2);
  ~FlatlandManager();

  std::optional<scheduling::SessionId> CreateFlatland(
      fidl::ServerEnd<fuchsia_ui_composition::Flatland> flatland,
      const FlatlandConfig& config = FlatlandConfig{});

  // Creates a FlatlandDisplay bound to the specified hardware display ID.
  // Returns ZX_ERR_NOT_FOUND if no display with `display_id` exists, or ZX_ERR_ALREADY_BOUND if
  // the display is already claimed by another FlatlandDisplay. Main thread only.
  zx_status_t CreateFlatlandDisplay(
      display::DisplayId display_id,
      fidl::ServerEnd<fuchsia_ui_composition::FlatlandDisplay> flatland);

  // Creates a FlatlandDisplay attached to the current default hardware display (resolved via
  // `default_display_lookup_` if registered, or `primary_display_` otherwise). Main thread only.
  void CreateFlatlandDisplay(fidl::ServerEnd<fuchsia_ui_composition::FlatlandDisplay> flatland);

  // Registers lookup callbacks for resolving hardware displays by ID and resolving the current
  // default display (e.g. after primary display disconnect/promotion). Main thread only.
  using DisplayLookupFunc = std::function<std::shared_ptr<display::Display>(display::DisplayId)>;
  using DefaultDisplayLookupFunc = std::function<std::shared_ptr<display::Display>()>;
  void SetDisplayLookup(DisplayLookupFunc display_lookup,
                        DefaultDisplayLookupFunc default_display_lookup = nullptr);

  // Tears down any FlatlandDisplay bound to a disconnected hardware display and clears
  // `primary_display_` if it matches `display_id`. Main thread only.
  void OnDisplayRemoved(display::DisplayId display_id);

  // Called at FrameScheduler UpdateSessions time.
  void UpdateInstances(
      const std::unordered_map<scheduling::SessionId, scheduling::PresentId>& instance_to_update);

  // Called at FrameScheduler OnCpuWorkDone time.
  void SendHintsToStartRendering();

  // Returns true if any updated session has pending hints or credits for
  // `SendHintsToStartRendering()`. Main thread only.
  bool HasPendingHintsToStartRendering() const { return !flatland_instances_updated_.empty(); }

  // Called at FrameScheduler OnFramePresented time.
  void OnFramePresented(
      const std::unordered_map<scheduling::SessionId,
                               std::map<scheduling::PresentId, /*latched_time*/ zx::time>>&
          latched_times,
      scheduling::PresentTimestamps present_times);

  // For validating test logic.
  // Sessions still "owned" by FlatlandManager.
  size_t GetSessionCount() const;
  // Sessions still alive (but which might have been remove from FlatlandManager).
  size_t GetAliveSessionCount() const { return alive_sessions_; }

  // Returns the FlatlandDisplay attached to the current default display, or the attached display
  // with the lowest DisplayId if the default display is unbound (or nullptr if none is bound).
  // Main thread only.
  std::shared_ptr<FlatlandDisplay> GetPrimaryFlatlandDisplayForRendering();

  // Returns all attached FlatlandDisplay instances, ordered deterministically by DisplayId.
  // Main thread only.
  std::vector<std::shared_ptr<FlatlandDisplay>> GetFlatlandDisplaysForRendering();

  // Returns the FlatlandDisplay attached to `display_id`, or nullptr if none is bound.
  // Main thread only.
  std::shared_ptr<FlatlandDisplay> GetFlatlandDisplayForRendering(display::DisplayId display_id);

  async_dispatcher_t* GetSessionDispatcherForTest(scheduling::SessionId session_id) const;
  std::vector<scheduling::SessionId> GetSessionIdsForTest() const;

 private:
  // Represents an individual Flatland session for a client.
  struct FlatlandInstance {
    // The looper for this Flatland instance, which will be run on a worker thread spawned by the
    // async::Loop itself. It must be the first member of this struct so that |impl| is
    // destroyed first in the default destruction order, else it will attempt to run on a shutdown
    // looper.
    std::shared_ptr<utils::DispatcherHolder> loop;

    // The implementation of Flatland, which includes the bindings for the instance. This must come
    // before |peer_closed_waiter| so that the Wait is destroyed, and therefore cancelled, before
    // the impl is destroyed in the default destruction order.
    std::shared_ptr<Flatland> impl;

    // Tracks the first time we return credits to the client.
    bool initial_credits_returned = false;
  };

  // TODO(https://fxbug.dev/42156567): there's quite some overlap with FlatlandInstance.  Can they
  // be unified? Perhaps name the unified struct "FlatlandApiInstance"?
  struct FlatlandDisplayInstance {
    // The looper for this Flatland display, which will be run on a worker thread spawned by the
    // async::Loop itself. It must be the first member of this struct so that |impl| is
    // destroyed first in the default destruction order, else it will attempt to run on a shutdown
    // looper.
    std::shared_ptr<utils::LoopDispatcherHolder> loop;

    std::shared_ptr<FlatlandDisplay> impl;
    std::shared_ptr<display::Display> display;
  };

  // Sends |additional_present_credits| to a particular Flatland |instance|.
  void SendPresentCredits(FlatlandInstance* instance, uint32_t additional_present_credits,
                          Flatland::FuturePresentationInfos presentation_infos);

  // Sends the OnFramePresented event to a particular Flatland |instance|.
  void SendFramePresented(
      FlatlandInstance* instance,
      const std::map<scheduling::PresentId, /*latched_time*/ zx::time>& latched_times,
      scheduling::PresentTimestamps present_times);

  // Removes the Flatland instance associated with |session_id|.
  void RemoveFlatlandInstance(scheduling::SessionId session_id);

  std::optional<scheduling::SessionId> CreateTrustedFlatland(
      fidl::ServerEnd<fuchsia_ui_composition::Flatland> request, const FlatlandConfig& config);

  std::optional<scheduling::SessionId> CreateUntrustedFlatland(
      fidl::ServerEnd<fuchsia_ui_composition::Flatland> request, const FlatlandConfig& config);

  // The function passed into a Flatland constructor that allows the Flatland instance to trigger
  // its own destruction when the client makes an unrecoverable error. This function will be called
  // on Flatland instance worker threads.
  void DestroyInstanceFunction(scheduling::SessionId session_id);

  std::shared_ptr<Flatland> NewFlatland(
      std::shared_ptr<utils::DispatcherHolder> dispatcher_holder,
      fidl::ServerEnd<fuchsia_ui_composition::Flatland> request, scheduling::SessionId session_id,
      std::function<void()> destroy_instance_function,
      std::shared_ptr<FlatlandPresenter> flatland_presenter,
      std::shared_ptr<LinkSystem> link_system,
      std::shared_ptr<UberStructSystem::UberStructQueue> uber_struct_queue,
      std::shared_ptr<ImageImporter> image_importer, const FlatlandConfig& config) const;

  std::shared_ptr<FlatlandPresenter> flatland_presenter_;
  std::shared_ptr<UberStructSystem> uber_struct_system_;
  std::shared_ptr<LinkSystem> link_system_;
  std::shared_ptr<ImageImporter> image_importer_;
  std::unordered_map<scheduling::SessionId, /*additional_present_credits*/ uint32_t>
      flatland_instances_updated_;

  // FlatlandInstances are not moveable (because fidl::Binding is not movable), therefore are reffed
  // by unique_ptr which can be moved if the map needs to do an internal reallocation.
  std::unordered_map<scheduling::SessionId, std::unique_ptr<FlatlandInstance>> flatland_instances_;

  // FlatlandDisplayInstances are not moveable (because fidl::Binding is not movable), therefore are
  // reffed by unique_ptr which can be moved if the map needs to do an internal reallocation.
  std::unordered_map<scheduling::SessionId, std::unique_ptr<FlatlandDisplayInstance>>
      flatland_display_instances_;

  std::shared_ptr<display::Display> ResolveDefaultDisplay() const;

  std::shared_ptr<display::Display> primary_display_;
  DisplayLookupFunc display_lookup_;
  DefaultDisplayLookupFunc default_display_lookup_;

  // The number of flatland instances currently alive. Used to ensure that the flatland manager gets
  // destroyed after all instances in |flatland_instances_| and |flatland_display_instances_| are
  // destroyed.
  std::atomic<uint32_t> alive_sessions_ = 0;

  // Callbacks for registering View-bound protocols.
  std::function<void(fidl::ServerEnd<fuchsia_ui_views::Focuser>, zx_koid_t)> register_view_focuser_;
  std::function<void(fidl::ServerEnd<fuchsia_ui_views::ViewRefFocused>, zx_koid_t)>
      register_view_ref_focused_;
  std::function<void(fidl::ServerEnd<fuchsia_ui_pointer::TouchSource>, zx_koid_t)>
      register_touch_source_;
  std::function<void(fidl::ServerEnd<fuchsia_ui_pointer::MouseSource>, zx_koid_t)>
      register_mouse_source_;
  std::function<void(fidl::ServerEnd<fuchsia_ui_pointer::TouchSourceV2>, zx_koid_t)>
      register_touch_source_v2_;
  std::function<void(fidl::ServerEnd<fuchsia_ui_pointer::MouseSourceV2>, zx_koid_t)>
      register_mouse_source_v2_;

  // This loop executes tasks related to shutting down Flatland sessions and FlatlandDisplays.
  // It avoids potential jank that might be caused by executing these on the main thread, and
  // also lets the ~FlatlandManager() destructor spin until all of these tasks are completed.
  async::Loop cleanup_loop_;

  // Stores and executes async tasks on the dispatcher provided in this object's constructor.
  // NOTE: This object MUST BE the final member of this class to ensure that async tasks are
  // cancelled and destroyed first during destruction, else they might access already-destroyed
  // members.
  async::Executor executor_;
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_FLATLAND_MANAGER_H_
