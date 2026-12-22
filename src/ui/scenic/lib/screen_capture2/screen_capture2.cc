// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "screen_capture2.h"

#include <lib/async/cpp/wait.h>
#include <lib/async/default.h>
#include <lib/fpromise/promise.h>
#include <lib/fpromise/sequencer.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/trace/event.h>

#include <optional>
#include <utility>

#include "src/lib/fsl/handles/object_info.h"
#include "src/ui/scenic/lib/flatland/global_resolved_layers.h"

using fuchsia_ui_composition_internal::wire::FrameInfo;
using fuchsia_ui_composition_internal::wire::ScreenCaptureConfig;
using fuchsia_ui_composition_internal::wire::ScreenCaptureError;
using std::vector;

namespace screen_capture2 {

ScreenCapture::ScreenCapture(std::shared_ptr<screen_capture::ScreenCaptureBufferCollectionImporter>
                                 screen_capture_buffer_collection_importer,
                             std::shared_ptr<flatland::Renderer> renderer,
                             GetRenderables get_renderables)
    : screen_capture_buffer_collection_importer_(screen_capture_buffer_collection_importer),
      renderer_(renderer),
      get_renderables_(std::move(get_renderables)),
      weak_factory_(this),
      executor_(async_get_default_dispatcher()) {}

ScreenCapture::~ScreenCapture() { ClearImages(); }

void ScreenCapture::Configure(ConfigureRequestView request, ConfigureCompleter::Sync& completer) {
  if (!request->has_image_size()) {
    FX_LOGS(WARNING) << "ScreenCapture::Configure: Missing image size";
    completer.ReplyError(ScreenCaptureError::kMissingArgs);
    return;
  }

  if (!request->has_import_token()) {
    FX_LOGS(WARNING) << "ScreenCapture::Configure: Missing import token";
    completer.ReplyError(ScreenCaptureError::kMissingArgs);
    return;
  }

  if (!request->image_size().width || !request->image_size().height) {
    FX_LOGS(WARNING) << "ScreenCapture::Configure: Invalid arguments.";
    completer.ReplyError(ScreenCaptureError::kInvalidArgs);
    return;
  }

  fuchsia_ui_composition::wire::BufferCollectionImportToken import_token =
      std::move(request->import_token());
  const zx_koid_t global_collection_id = fsl::GetRelatedKoid(import_token.value.get());

  if (global_collection_id == ZX_KOID_INVALID) {
    FX_LOGS(WARNING) << "ScreenCapture::Configure: Event pair ID must be valid.";
    completer.ReplyError(ScreenCaptureError::kInvalidArgs);
    return;
  }

  std::optional<BufferCount> buffer_count_opt =
      screen_capture_buffer_collection_importer_->GetBufferCollectionBufferCount(
          global_collection_id);
  if (!buffer_count_opt) {
    FX_LOGS(WARNING) << "ScreenCapture::Configure: Failed to get BufferCount.";
    completer.ReplyError(ScreenCaptureError::kInvalidArgs);
    return;
  }

  BufferCount buffer_count = buffer_count_opt.value();

  // Empty `available_buffers_` now rather than in the sequenced task below, so the buffers that are
  // available at this point cannot be rendered into before that task releases their images.
  // TODO(https://fxbug.dev/592727925): `HandleBufferRelease()` can still re-add a buffer of the
  // previous configuration while that task is pending.
  available_buffers_.clear();

  // Create the associated metadata. Note that clients are responsible for ensuring reasonable
  // parameters.
  allocation::ImageMetadata metadata;
  metadata.collection_id = global_collection_id;
  metadata.width = request->image_size().width;
  metadata.height = request->image_size().height;

  // Import buffers sequentially, stopping on the first failure, so buffer `i > 0` waits for
  // buffer 0's async `ResetRenderTargetsForReadback()` fallback rather than racing it (or
  // re-entering it after buffer 0 failed). Hold `import_token` in the task until all imports
  // finish so `Allocator` does not see `ZX_EVENTPAIR_PEER_CLOSED` and release the collection while
  // an async fallback import is still in flight.
  //
  // `configure_sequencer_` serializes pipelined `Configure()` calls, and `ClearImages()` runs
  // inside the sequenced task, so a later call cannot clear or overwrite (and leak) `image_ids_`
  // entries while an earlier call's imports are still writing them.
  auto import_promise =
      fpromise::make_promise([this, metadata, buffer_count, i = uint32_t{0}, cleared = false,
                              import = fpromise::future<>(), completer = completer.ToAsync(),
                              keepalive_import_token = std::move(import_token)](
                                 fpromise::context& context) mutable -> fpromise::result<> {
        if (!cleared) {
          // Release any existing buffers and reset `image_ids_` and `available_buffers_`.
          ClearImages();
          image_ids_.reserve(buffer_count);
          cleared = true;
        }
        while (i < buffer_count) {
          if (!import) {
            metadata.identifier = allocation::GenerateUniqueImageId();
            metadata.vmo_index = i;
            import = screen_capture_buffer_collection_importer_->ImportBufferImage(metadata);
          }
          if (!import(context)) {
            return fpromise::pending();
          }
          if (import.take_result().is_error()) {
            ClearImages();
            FX_LOGS(WARNING) << "ScreenCapture::Configure: Failed to import BufferImage.";
            completer.ReplyError(ScreenCaptureError::kInvalidArgs);
            return fpromise::error();
          }
          image_ids_[i] = metadata;
          ++i;
        }
        for (uint32_t j = 0; j < buffer_count; ++j) {
          available_buffers_.push_front(j);
        }
        client_received_last_frame_ = false;
        render_frame_in_progress_ = false;
        current_completer_ = std::nullopt;
        completer.ReplySuccess();
        return fpromise::ok();
      });
  executor_.schedule_task(import_promise.wrap_with(configure_sequencer_));
}

void ScreenCapture::GetNextFrame(GetNextFrameCompleter::Sync& completer) {
  TRACE_DURATION("gfx", "GetNextFrame");
  if (current_completer_.has_value()) {
    FX_LOGS(WARNING) << "ScreenCapture::GetNextFrame: GetNextFrame already in progress. Wait for "
                        "it to return before calling again.";
    completer.ReplyError(ScreenCaptureError::kBadHangingGet);
    return;
  }
  current_completer_ = completer.ToAsync();
  if (!client_received_last_frame_ && !available_buffers_.empty()) {
    MaybeRenderFrame();
  }
}

void ScreenCapture::MaybeRenderFrame() {
  TRACE_DURATION("gfx", "MaybeRenderFrame");
  if (render_frame_in_progress_) {
    return;
  }

  render_frame_in_progress_ = true;

  if (!current_completer_.has_value()) {
    client_received_last_frame_ = false;
    render_frame_in_progress_ = false;
    return;
  }

  if (available_buffers_.empty()) {
    FX_LOGS(WARNING) << "ScreenCapture::MaybeRenderFrame: Should ensure there are available "
                        "buffers before call.";
    client_received_last_frame_ = false;
    render_frame_in_progress_ = false;
    return;
  }

  const uint32_t buffer_index = available_buffers_.front();
  available_buffers_.pop_front();
  // Get renderables from the engine.
  auto renderables = get_renderables_();

  const auto& metadata = image_ids_[buffer_index];

  zx::event release_fence;
  zx_status_t status = zx::event::create(0, &release_fence);
  FX_DCHECK(status == ZX_OK);

  // Set up the |async::Wait| for call to Render() to signal release_fence. Note that we are
  // passing ownership of the callback here.
  auto wait = std::make_shared<async::WaitOnce>(release_fence.get(), ZX_EVENT_SIGNALED);
  status = wait->Begin(async_get_default_dispatcher(),
                       [copy_ref = wait, weak_ptr = weak_factory_.GetWeakPtr(), buffer_index](
                           async_dispatcher_t*, async::WaitOnce*, zx_status_t status,
                           const zx_packet_signal_t* signal) mutable {
                         FX_DCHECK(status == ZX_OK || status == ZX_ERR_CANCELED);
                         if (!weak_ptr) {
                           return;
                         }
                         weak_ptr->HandleRender(buffer_index, signal->timestamp);
                       });
  FX_DCHECK(status == ZX_OK);

  // TODO(https://fxbug.dev/42174813): Clean up current_release_fences_ once bug is fixed.
  FX_DCHECK(current_release_fences_.empty());
  current_release_fences_.push_back(std::move(release_fence));

  // Render content into user-provided buffer, which will signal the release_fence.
  renderer_->Render(metadata, renderables, {.release_fences = current_release_fences_});
}

void ScreenCapture::HandleRender(uint32_t buffer_index, uint64_t timestamp) {
  TRACE_DURATION("gfx", "HandleRender");
  zx::eventpair buffer_release_client_token;
  zx::eventpair buffer_release_server_token;
  zx::eventpair::create(0, &buffer_release_server_token, &buffer_release_client_token);

  // Set up |async::Wait| for when client releases buffer.
  auto wait = std::make_shared<async::WaitOnce>(buffer_release_server_token.get(),
                                                ZX_EVENTPAIR_PEER_CLOSED | ZX_EVENTPAIR_SIGNALED);
  auto status = wait->Begin(async_get_default_dispatcher(),
                            [copy_ref = wait, weak_ptr = weak_factory_.GetWeakPtr(), buffer_index](
                                async_dispatcher_t*, async::WaitOnce*, zx_status_t status,
                                const zx_packet_signal_t*) mutable {
                              FX_DCHECK(status == ZX_OK || status == ZX_ERR_CANCELED);
                              if (!weak_ptr) {
                                return;
                              }
                              weak_ptr->HandleBufferRelease(buffer_index);
                            });
  FX_DCHECK(status == ZX_OK);

  buffer_server_tokens_[buffer_index] = std::move(buffer_release_server_token);

  fidl::Arena arena;
  auto frame_info = fuchsia_ui_composition_internal::wire::FrameInfo::Builder(arena)
                        .buffer_index(buffer_index)
                        .buffer_release_token(std::move(buffer_release_client_token))
                        .capture_timestamp(static_cast<int64_t>(timestamp))
                        .Build();
  current_completer_->ReplySuccess(frame_info);

  current_release_fences_.clear();
  current_completer_ = std::nullopt;
  client_received_last_frame_ = true;
  render_frame_in_progress_ = false;
}

void ScreenCapture::HandleBufferRelease(uint32_t buffer_index) {
  TRACE_DURATION("gfx", "HandleBufferRelease", "buffer_index", buffer_index);
  buffer_server_tokens_.erase(buffer_index);
  if (available_buffers_.empty() && current_completer_.has_value()) {
    available_buffers_.push_front(buffer_index);
    MaybeRenderFrame();
    return;
  }
  available_buffers_.push_front(buffer_index);
}

void ScreenCapture::ClearImages() {
  for (auto& image_id : image_ids_) {
    auto identifier = image_id.second.identifier;
    screen_capture_buffer_collection_importer_->ReleaseBufferImage(identifier);
  }
  image_ids_.clear();
  available_buffers_.clear();
}

}  // namespace screen_capture2
