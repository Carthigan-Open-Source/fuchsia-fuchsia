// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_SCREEN_CAPTURE_MANAGER_H_
#define SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_SCREEN_CAPTURE_MANAGER_H_

#include <fidl/fuchsia.ui.composition/cpp/fidl.h>

#include "src/ui/scenic/lib/flatland/engine/engine.h"
#include "src/ui/scenic/lib/flatland/flatland_manager.h"
#include "src/ui/scenic/lib/flatland/renderer/renderer.h"
#include "src/ui/scenic/lib/screen_capture/screen_capture.h"
#include "src/ui/scenic/lib/screen_capture/screen_capture_buffer_collection_importer.h"

namespace screen_capture {

using ClientId = uint64_t;

class ScreenCaptureManager {
 public:
  ScreenCaptureManager(std::shared_ptr<flatland::Engine> engine,
                       std::shared_ptr<flatland::Renderer> renderer,
                       std::shared_ptr<flatland::FlatlandManager> flatland_manager,
                       std::shared_ptr<ScreenCaptureBufferCollectionImporter>
                           screen_capture_buffer_collection_importer);
  ScreenCaptureManager(std::shared_ptr<flatland::Renderer> renderer,
                       std::shared_ptr<ScreenCaptureBufferCollectionImporter>
                           screen_capture_buffer_collection_importer,
                       GetRenderables get_renderables);

  void CreateClient(fidl::ServerEnd<fuchsia_ui_composition::ScreenCapture> screen_capture);

  size_t pending_frame_waits_for_testing() const { return pending_frame_waits_.size_for_testing(); }

 private:
  // We need these for rendering the scene into the client supplied buffer.
  std::shared_ptr<flatland::Renderer> renderer_;
  std::shared_ptr<ScreenCaptureBufferCollectionImporter> screen_capture_buffer_collection_importer_;
  GetRenderables get_renderables_;

  // Pending fence-forwarding waits outlive individual `ScreenCapture` clients so one-shot callers
  // closing their channel still get their event signaled. Both `get_renderables_` (captured via
  // `[this]` in `CreateClient()` so `engine` and `flatland_manager` are released synchronously
  // during `~ScreenCaptureManager()`) and `pending_frame_waits_` are declared before `bindings_`
  // so `~bindings_()` cancels incoming FIDL waits synchronously before either is destroyed;
  // `ScreenCapture` instances outlive both until the posted FIDL teardown task runs, so
  // `~ScreenCapture()` must not invoke `get_renderables_` or dereference `pending_frame_waits_`.
  ScreenCapture::PendingFrameWaits pending_frame_waits_;

  fidl::ServerBindingGroup<fuchsia_ui_composition::ScreenCapture> bindings_;
};

}  // namespace screen_capture
#endif  // SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_SCREEN_CAPTURE_MANAGER_H_
