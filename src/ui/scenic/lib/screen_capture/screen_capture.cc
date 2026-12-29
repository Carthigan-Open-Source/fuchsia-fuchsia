// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/screen_capture/screen_capture.h"

#include <fidl/fuchsia.ui.composition/cpp/type_conversions.h>
#include <lib/async/default.h>
#include <lib/fit/result.h>
#include <lib/fpromise/sequencer.h>
#include <lib/syslog/cpp/macros.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>

#include <algorithm>
#include <utility>

#include "src/lib/fsl/handles/object_info.h"
#include "src/ui/scenic/lib/flatland/renderer/renderer.h"

using flatland::SrcToDest;
using fuchsia_ui_composition::wire::FrameInfo;
using fuchsia_ui_composition::wire::Orientation;
using fuchsia_ui_composition::wire::Rotation;
using fuchsia_ui_composition::wire::ScreenCaptureConfig;
using fuchsia_ui_composition::wire::ScreenCaptureError;

namespace screen_capture {

ScreenCapture::ScreenCapture(std::shared_ptr<ScreenCaptureBufferCollectionImporter>
                                 screen_capture_buffer_collection_importer,
                             std::shared_ptr<flatland::Renderer> renderer,
                             GetRenderables get_renderables,
                             PendingFrameWaits* shared_pending_frame_waits)
    : screen_capture_buffer_collection_importer_(
          std::move(screen_capture_buffer_collection_importer)),
      renderer_(std::move(renderer)),
      get_renderables_(std::move(get_renderables)),
      executor_(async_get_default_dispatcher()),
      pending_frame_waits_(shared_pending_frame_waits ? shared_pending_frame_waits
                                                      : &owned_pending_frame_waits_) {
  FX_DCHECK(screen_capture_buffer_collection_importer_);
}

ScreenCapture::~ScreenCapture() {
  // Only cancel waits owned by this instance; manager-owned waits survive client disconnect so
  // one-shot callers that close their channel still have their event signaled. Do not dereference
  // `pending_frame_waits_` or invoke `get_renderables_` here because a shared owner (such as
  // `ScreenCaptureManager`) may have already destroyed them before this instance's asynchronous
  // FIDL teardown runs.
  owned_pending_frame_waits_.waits_.clear();
  ClearImages();
}

void ScreenCapture::Configure(ConfigureRequestView request, ConfigureCompleter::Sync& completer) {
  Configure(std::move(*request), [completer = completer.ToAsync()](auto result) mutable {
    if (result.is_error()) {
      completer.ReplyError(result.error_value());
    } else {
      completer.ReplySuccess();
    }
  });
}

void ScreenCapture::Configure(
    fuchsia_ui_composition::wire::ScreenCaptureConfig args,
    fit::function<void(fit::result<fuchsia_ui_composition::wire::ScreenCaptureError>)> callback) {
  // Check for missing args.
  if (!args.has_import_token() || !args.has_size() || !args.size().width || !args.size().height ||
      !args.has_buffer_count()) {
    FX_LOGS(WARNING) << "ScreenCapture::Configure: Missing arguments.";
    callback(fit::error(ScreenCaptureError::kMissingArgs));
    return;
  }

  // Check for invalid args.
  if (args.buffer_count() < 1) {
    FX_LOGS(WARNING) << "ScreenCapture::Configure: There must be at least one buffer.";
    callback(fit::error(ScreenCaptureError::kInvalidArgs));
    return;
  }

  fuchsia_ui_composition::wire::BufferCollectionImportToken import_token =
      std::move(args.import_token());
  const zx_koid_t global_collection_id = fsl::GetRelatedKoid(import_token.value.get());

  // Event pair ID must be valid.
  if (global_collection_id == ZX_KOID_INVALID) {
    FX_LOGS(WARNING) << "ScreenCapture::Configure: Event pair ID must be valid.";
    callback(fit::error(ScreenCaptureError::kInvalidArgs));
    return;
  }

  // Release any existing buffers and reset image_ids_ and available_buffers_
  // TODO(https://fxbug.dev/592727814): Calling `Configure()` again while a previous `Configure()`'s
  // import continuations are pending leaks imported images, and overlapping `Configure()` calls let
  // stale continuations corrupt `image_ids_`, `available_buffers_`, and `configure_state_`.
  ClearImages(ConfigureState::kConfiguring);

  // Create the associated metadata. Note that clients are responsible for ensuring reasonable
  // parameters.
  allocation::ImageMetadata metadata;
  metadata.collection_id = global_collection_id;
  metadata.width = args.size().width;
  metadata.height = args.size().height;

  stream_rotation_ =
      args.has_rotation() ? args.rotation() : fuchsia_ui_composition::wire::Rotation::kCw0Degrees;

  fpromise::sequencer seq;
  std::vector<fpromise::promise<>> promises;
  promises.reserve(args.buffer_count());
  // `ImportBufferImage()` defers its renderer import until its promise is first polled, so `seq`
  // runs each buffer's whole import (the initial render-target import, the per-collection readback
  // reset and the fallback imports) in buffer order, and later buffers observe the first buffer's
  // reset.
  for (uint32_t i = 0; i < args.buffer_count(); i++) {
    metadata.identifier = allocation::GenerateUniqueImageId();
    metadata.vmo_index = i;
    auto import_promise =
        screen_capture_buffer_collection_importer_->ImportBufferImage(metadata).and_then(
            [this, i, metadata]() {
              image_ids_[i] = metadata;
              available_buffers_.push_back(i);
              return fpromise::ok();
            });
    promises.push_back(import_promise.wrap_with(seq));
  }
  auto join_promise =
      fpromise::join_promise_vector(std::move(promises))
          .and_then([this, callback = std::move(callback),
                     keepalive_import_token =
                         std::move(import_token)](std::vector<fpromise::result<>>& results) {
            bool ok = std::ranges::all_of(results, [](auto& result) { return result.is_ok(); });
            if (!ok) {
              ClearImages();
              FX_LOGS(WARNING) << "ScreenCapture::Configure: Failed to import BufferImage.";
              callback(fit::error(ScreenCaptureError::kBadOperation));
              return;
            }
            configure_state_ = ConfigureState::kConfigured;
            callback(fit::ok());
          });
  executor_.schedule_task(std::move(join_promise));
}

void ScreenCapture::Configure(
    fuchsia_ui_composition::ScreenCaptureConfig args,
    fit::function<void(fit::result<fuchsia_ui_composition::ScreenCaptureError>)> callback) {
  fidl::Arena arena;
  Configure(fidl::ToWire(arena, std::move(args)), [callback = std::move(callback)](auto result) {
    if (result.is_error()) {
      callback(fit::error(
          static_cast<fuchsia_ui_composition::ScreenCaptureError>(result.error_value())));
    } else {
      callback(fit::ok());
    }
  });
}

void ScreenCapture::GetNextFrame(GetNextFrameRequestView request,
                                 GetNextFrameCompleter::Sync& completer) {
  GetNextFrame(std::move(*request), [completer = completer.ToAsync()](auto result) mutable {
    if (result.is_error()) {
      completer.ReplyError(result.error_value());
    } else {
      completer.ReplySuccess(result.value());
    }
  });
}

void ScreenCapture::GetNextFrame(
    fuchsia_ui_composition::wire::GetNextFrameArgs args,
    fit::function<void(fit::result<fuchsia_ui_composition::wire::ScreenCaptureError,
                                   fuchsia_ui_composition::wire::FrameInfo>)>
        callback) {
  // Check that we have been configured.
  if (configure_state_ != ConfigureState::kConfigured) {
    FX_LOGS(ERROR) << "ScreenCapture::GetNextFrame: Not configured.";
    callback(fit::error(ScreenCaptureError::kBadOperation));
    return;
  }
  // Check that we have an available buffer that we can render.
  if (available_buffers_.empty()) {
    FX_LOGS(WARNING) << "ScreenCapture::GetNextFrame: No buffers available.";
    callback(fit::error(ScreenCaptureError::kBufferFull));
    return;
  }

  if (!args.has_event()) {
    FX_LOGS(WARNING) << "ScreenCapture::GetNextFrame: Missing arguments.";
    callback(fit::error(ScreenCaptureError::kMissingArgs));
    return;
  }

  zx::event client_event = std::move(args.event());
  if (const zx_status_t status = client_event.signal(ZX_EVENT_SIGNALED, 0); status != ZX_OK) {
    FX_LOGS(WARNING) << "ScreenCapture::GetNextFrame: Event is invalid or lacks signal rights: "
                     << zx_status_get_string(status);
    callback(fit::error(ScreenCaptureError::kInvalidArgs));
    return;
  }

  zx::event release_fence;
  const zx_status_t create_status = zx::event::create(0, &release_fence);
  if (create_status != ZX_OK) {
    FX_LOGS(ERROR) << "ScreenCapture::GetNextFrame: Failed to create release fence: "
                   << zx_status_get_string(create_status);
    callback(fit::error(ScreenCaptureError::kBadOperation));
    return;
  }

  // Get renderables from the engine.
  // TODO(https://fxbug.dev/42179243): Ensure this does not happen more than once in the same vsync.
  auto renderables = get_renderables_();

  uint32_t buffer_id = available_buffers_.front();
  const auto& metadata = image_ids_[buffer_id];

  auto image_width = metadata.width;
  auto image_height = metadata.height;

  const auto rotated_layers =
      RotateRenderables(renderables, stream_rotation_, image_width, image_height);

  // Pass an internal release fence to the renderer and forward the completion signal to
  // `client_event` once rendering finishes, so the client cannot manipulate or pre-signal the
  // semaphore event used by the renderer.
  std::span<zx::event> release_fences(&release_fence, 1);

  renderer_->Render(metadata, rotated_layers, {.release_fences = release_fences});

  // Synchronous renderers such as `NullRenderer` signal `release_fence` inside `Render()`, so
  // forward immediately to signal `client_event` before `callback` runs and avoid registering an
  // async wait.
  if (release_fence.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr) == ZX_OK) {
    client_event.signal(0, ZX_EVENT_SIGNALED);
  } else {
    PendingFrameWaits* pending_waits = pending_frame_waits_;
    auto wait_it = pending_waits->waits_.emplace(pending_waits->waits_.end(),
                                                 std::move(release_fence), std::move(client_event));
    const zx_status_t wait_status = wait_it->wait.Begin(
        executor_.dispatcher(),
        [pending_waits, wait_it](async_dispatcher_t*, async::WaitOnce*, zx_status_t status,
                                 const zx_packet_signal_t*) {
          if (status == ZX_OK) {
            wait_it->client_event.signal(0, ZX_EVENT_SIGNALED);
          }
          pending_waits->waits_.erase(wait_it);
        });
    if (wait_status != ZX_OK) {
      FX_LOGS(ERROR) << "ScreenCapture::GetNextFrame: Failed to begin wait on release fence: "
                     << zx_status_get_string(wait_status);
      pending_waits->waits_.erase(wait_it);
      callback(fit::error(ScreenCaptureError::kBadOperation));
      return;
    }
  }

  fidl::Arena arena;
  auto frame_info =
      fuchsia_ui_composition::wire::FrameInfo::Builder(arena).buffer_id(buffer_id).Build();

  available_buffers_.pop_front();
  callback(fit::ok(frame_info));
}

void ScreenCapture::GetNextFrame(
    fuchsia_ui_composition::GetNextFrameArgs args,
    fit::function<void(
        fit::result<fuchsia_ui_composition::ScreenCaptureError, fuchsia_ui_composition::FrameInfo>)>
        callback) {
  fidl::Arena arena;
  GetNextFrame(fidl::ToWire(arena, std::move(args)), [callback = std::move(callback)](auto result) {
    if (result.is_error()) {
      callback(fit::error(
          static_cast<fuchsia_ui_composition::ScreenCaptureError>(result.error_value())));
    } else {
      callback(fit::ok(fidl::ToNatural(result.value())));
    }
  });
}

void ScreenCapture::ReleaseFrame(ReleaseFrameRequestView request,
                                 ReleaseFrameCompleter::Sync& completer) {
  ReleaseFrame(request->buffer_id, [completer = completer.ToAsync()](auto result) mutable {
    if (result.is_error()) {
      completer.ReplyError(result.error_value());
    } else {
      completer.ReplySuccess();
    }
  });
}

void ScreenCapture::ReleaseFrame(
    uint32_t buffer_id,
    fit::function<void(fit::result<fuchsia_ui_composition::ScreenCaptureError>)> callback) {
  // Check that the buffer index is in range.
  if (image_ids_.find(buffer_id) == image_ids_.end()) {
    FX_LOGS(WARNING) << "ScreenCapture::ReleaseFrame: Buffer ID does not exist.";
    callback(fit::error(ScreenCaptureError::kInvalidArgs));
    return;
  }

  // Check that the buffer index is not already available.
  if (std::find(available_buffers_.begin(), available_buffers_.end(), buffer_id) !=
      available_buffers_.end()) {
    FX_LOGS(WARNING) << "ScreenCapture::ReleaseFrame: Buffer ID already available.";
    callback(fit::error(ScreenCaptureError::kInvalidArgs));
    return;
  }

  available_buffers_.push_back(buffer_id);
  callback(fit::ok());
}

void ScreenCapture::ClearImages(ConfigureState state) {
  for (auto& image_id : image_ids_) {
    screen_capture_buffer_collection_importer_->ReleaseBufferImage(image_id.second.identifier);
  }
  image_ids_.clear();
  available_buffers_.clear();
  configure_state_ = state;
}

std::vector<flatland::ResolvedLayer> ScreenCapture::RotateRenderables(
    const std::vector<flatland::ResolvedLayer>& layers,
    fuchsia_ui_composition::wire::Rotation rotation, uint32_t image_width, uint32_t image_height) {
  if (rotation == fuchsia_ui_composition::wire::Rotation::kCw0Degrees)
    return layers;

  std::vector<flatland::ResolvedLayer> final_layers;
  final_layers.reserve(layers.size());

  for (auto layer : layers) {
    const auto& geometry = layer.geometry;

    // (x,y) is the origin pre-rotation. (0,0) is the top-left of the image.
    auto x = geometry.dest.x();
    auto y = geometry.dest.y();

    // (w, h) is the width and height of the rectangle pre-rotation.
    auto w = geometry.dest.width();
    auto h = geometry.dest.height();

    // Account for translation of the rectangle in the bounds of the canvas.
    float new_x = 0;
    float new_y = 0;
    // Account for the new extent.
    float new_w = 0;
    float new_h = 0;
    // Account for the new orientation.
    types::RotateFlip::Enum ccw_rotation = types::RotateFlip::Enum::kIdentity;

    switch (rotation) {
      case fuchsia_ui_composition::wire::Rotation::kCw90Degrees:
        new_x = static_cast<float>(image_width) - y - h;
        new_y = x;
        new_w = h;
        new_h = w;
        // The renderer requires counter-clockwise rotation instead of clockwise as used by screen
        // capture. 90 clockwise is equivalent to 270 counter-clockwise.
        ccw_rotation = types::RotateFlip::Enum::kRotateCcw270;
        break;
      case fuchsia_ui_composition::wire::Rotation::kCw180Degrees:
        new_x = static_cast<float>(image_width) - x - w;
        new_y = static_cast<float>(image_height) - y - h;
        new_w = w;
        new_h = h;
        ccw_rotation = types::RotateFlip::Enum::kRotateCcw180;
        break;
      case fuchsia_ui_composition::wire::Rotation::kCw270Degrees:
        new_x = y;
        new_y = static_cast<float>(image_height) - x - w;
        new_w = h;
        new_h = w;
        // The renderer requires counter-clockwise rotation instead of clockwise as used by screen
        // capture. 270 clockwise is equivalent to 90 counter-clockwise.
        ccw_rotation = types::RotateFlip::Enum::kRotateCcw90;
        break;
      default:
        FX_DCHECK(false);
        break;
    }

    const auto new_transform = geometry.transform.RotatedBy(ccw_rotation);
    layer.geometry = flatland::SrcToDest(
        geometry.src, types::RectangleF({.x = new_x, .y = new_y, .width = new_w, .height = new_h}),
        new_transform);
    final_layers.push_back(layer);
  }

  return final_layers;
}

}  // namespace screen_capture
