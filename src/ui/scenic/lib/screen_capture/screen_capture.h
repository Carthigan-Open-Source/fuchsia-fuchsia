// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_SCREEN_CAPTURE_H_
#define SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_SCREEN_CAPTURE_H_

#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/wire.h>
#include <lib/async/cpp/executor.h>
#include <lib/async/cpp/wait.h>
#include <lib/fidl/cpp/wire/server.h>
#include <lib/zx/event.h>

#include <deque>
#include <list>
#include <unordered_map>
#include <utility>

#include "src/ui/scenic/lib/allocation/image_metadata.h"
#include "src/ui/scenic/lib/flatland/engine/engine.h"
#include "src/ui/scenic/lib/flatland/flatland_types.h"
#include "src/ui/scenic/lib/flatland/renderer/renderer.h"
#include "src/ui/scenic/lib/screen_capture/screen_capture_buffer_collection_importer.h"

using glm::vec2;
using GetRenderables = std::function<flatland::Renderables()>;

namespace screen_capture {

class ScreenCapture : public fidl::WireServer<fuchsia_ui_composition::ScreenCapture> {
 public:
  // Owns in-flight fence-forwarding waits so they can outlive individual `ScreenCapture` clients
  // (for example, in `ScreenCaptureManager`). Non-copyable and non-movable so armed
  // `async::WaitOnce` callbacks retain a stable address.
  class PendingFrameWaits {
   public:
    PendingFrameWaits() = default;
    ~PendingFrameWaits() = default;
    PendingFrameWaits(const PendingFrameWaits&) = delete;
    PendingFrameWaits& operator=(const PendingFrameWaits&) = delete;
    PendingFrameWaits(PendingFrameWaits&&) = delete;
    PendingFrameWaits& operator=(PendingFrameWaits&&) = delete;

    size_t size_for_testing() const { return waits_.size(); }

   private:
    friend class ScreenCapture;

    struct Entry {
      Entry(zx::event release_fence_in, zx::event client_event_in)
          : release_fence(std::move(release_fence_in)),
            client_event(std::move(client_event_in)),
            wait(release_fence.get(), ZX_EVENT_SIGNALED) {}

      zx::event release_fence;
      zx::event client_event;
      // Declared last so `wait` is canceled before `client_event` and `release_fence` are closed.
      async::WaitOnce wait;
    };

    // `std::list` preserves stable `async::WaitOnce` addresses and O(1) self-erasure.
    std::list<Entry> waits_;
  };

  static std::vector<flatland::ResolvedLayer> RotateRenderables(
      const std::vector<flatland::ResolvedLayer>& layers,
      fuchsia_ui_composition::wire::Rotation rotation, uint32_t image_width, uint32_t image_height);

  // When `shared_pending_frame_waits` is non-null, it must stay at a fixed address and outlive
  // every `GetNextFrame()` and `pending_frame_waits_for_testing()` call; all `ScreenCapture`
  // instances sharing it, their `GetNextFrame()` calls, and destruction of
  // `shared_pending_frame_waits` must run on the same `async_get_default_dispatcher()`. When
  // `shared_pending_frame_waits` is null, this instance owns its waits and cancels them on
  // destruction; when non-null, armed waits survive `~ScreenCapture()` and are canceled only when
  // `shared_pending_frame_waits` is destroyed.
  ScreenCapture(std::shared_ptr<ScreenCaptureBufferCollectionImporter>
                    screen_capture_buffer_collection_importer,
                std::shared_ptr<flatland::Renderer> renderer, GetRenderables get_renderables,
                PendingFrameWaits* shared_pending_frame_waits = nullptr);

  ~ScreenCapture() override;

  // |fidl::WireServer<fuchsia_ui_composition::ScreenCapture>|
  void Configure(ConfigureRequestView request, ConfigureCompleter::Sync& completer) override;
  void Configure(
      fuchsia_ui_composition::wire::ScreenCaptureConfig args,
      fit::function<void(fit::result<fuchsia_ui_composition::wire::ScreenCaptureError>)> callback);
  void Configure(
      fuchsia_ui_composition::ScreenCaptureConfig args,
      fit::function<void(fit::result<fuchsia_ui_composition::ScreenCaptureError>)> callback);

  // |fidl::WireServer<fuchsia_ui_composition::ScreenCapture>|
  void GetNextFrame(GetNextFrameRequestView request,
                    GetNextFrameCompleter::Sync& completer) override;
  void GetNextFrame(fuchsia_ui_composition::wire::GetNextFrameArgs args,
                    fit::function<void(fit::result<fuchsia_ui_composition::wire::ScreenCaptureError,
                                                   fuchsia_ui_composition::wire::FrameInfo>)>
                        callback);
  void GetNextFrame(fuchsia_ui_composition::GetNextFrameArgs args,
                    fit::function<void(fit::result<fuchsia_ui_composition::ScreenCaptureError,
                                                   fuchsia_ui_composition::FrameInfo>)>
                        callback);

  // |fidl::WireServer<fuchsia_ui_composition::ScreenCapture>|
  void ReleaseFrame(ReleaseFrameRequestView request,
                    ReleaseFrameCompleter::Sync& completer) override;
  void ReleaseFrame(
      uint32_t buffer_id,
      fit::function<void(fit::result<fuchsia_ui_composition::ScreenCaptureError>)> callback);

  // Returns the number of armed pending frame waits. When constructed with a non-null
  // `shared_pending_frame_waits`, reports the shared total across all sharing instances.
  size_t pending_frame_waits_for_testing() const {
    return pending_frame_waits_->size_for_testing();
  }

 private:
  enum class ConfigureState : uint8_t {
    kUnconfigured,
    kConfiguring,
    kConfigured,
  };

  void ClearImages(ConfigureState state = ConfigureState::kUnconfigured);

  // Clients cannot use zero as an Image ID.
  static constexpr int64_t kInvalidId = 0;

  std::shared_ptr<ScreenCaptureBufferCollectionImporter> screen_capture_buffer_collection_importer_;

  // Holds all registered images.
  std::unordered_map<int64_t, allocation::ImageMetadata> image_ids_;

  // Indices of available buffers.
  std::deque<uint32_t> available_buffers_;

  fuchsia_ui_composition::wire::Rotation stream_rotation_;

  std::shared_ptr<flatland::Renderer> renderer_;
  GetRenderables get_renderables_;

  ConfigureState configure_state_ = ConfigureState::kUnconfigured;

  async::Executor executor_;

  // Used when no external `PendingFrameWaits` is provided; `ScreenCaptureManager` passes a
  // manager-owned container so waits survive client disconnect.
  PendingFrameWaits owned_pending_frame_waits_;
  PendingFrameWaits* pending_frame_waits_;
};

}  // namespace screen_capture

#endif  // SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_SCREEN_CAPTURE_H_
