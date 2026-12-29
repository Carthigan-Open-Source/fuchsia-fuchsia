// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/screen_capture/screen_capture_manager.h"

#include <lib/syslog/cpp/macros.h>

#include "screen_capture.h"
#include "src/ui/scenic/lib/flatland/engine/engine.h"
#include "src/ui/scenic/lib/flatland/renderer/renderer.h"

namespace screen_capture {
ScreenCaptureManager::ScreenCaptureManager(
    std::shared_ptr<flatland::Engine> engine, std::shared_ptr<flatland::Renderer> renderer,
    std::shared_ptr<flatland::FlatlandManager> flatland_manager,
    std::shared_ptr<ScreenCaptureBufferCollectionImporter>
        screen_capture_buffer_collection_importer)
    : ScreenCaptureManager(
          std::move(renderer), std::move(screen_capture_buffer_collection_importer),
          [engine = std::move(engine), flatland_manager = std::move(flatland_manager)]() {
            FX_DCHECK(flatland_manager);
            FX_DCHECK(engine);

            auto display = flatland_manager->GetPrimaryFlatlandDisplayForRendering();
            if (!display) {
              FX_LOGS(WARNING)
                  << "No FlatlandDisplay attached at root. Returning an empty screenshot.";
              return flatland::Renderables();
            }

            return engine->PrepareRenderablesForGpuComposition(*display);
          }) {}

ScreenCaptureManager::ScreenCaptureManager(std::shared_ptr<flatland::Renderer> renderer,
                                           std::shared_ptr<ScreenCaptureBufferCollectionImporter>
                                               screen_capture_buffer_collection_importer,
                                           GetRenderables get_renderables)
    : renderer_(std::move(renderer)),
      screen_capture_buffer_collection_importer_(
          std::move(screen_capture_buffer_collection_importer)),
      get_renderables_(std::move(get_renderables)) {
  FX_DCHECK(renderer_);
  FX_DCHECK(screen_capture_buffer_collection_importer_);
  FX_DCHECK(get_renderables_);
}

void ScreenCaptureManager::CreateClient(
    fidl::ServerEnd<fuchsia_ui_composition::ScreenCapture> request) {
  auto impl = std::make_unique<screen_capture::ScreenCapture>(
      screen_capture_buffer_collection_importer_, renderer_,
      [this]() { return get_renderables_(); }, &pending_frame_waits_);
  screen_capture::ScreenCapture* impl_ptr = impl.get();
  auto close_handler = [impl = std::move(impl)](fidl::UnbindInfo info) {
    // Let |impl| fall out of scope.
  };
  bindings_.AddBinding(async_get_default_dispatcher(), std::move(request), impl_ptr,
                       std::move(close_handler));
}

}  // namespace screen_capture
