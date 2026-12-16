// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_ENGINE_DRIVER_CLIENT_H_
#define SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_ENGINE_DRIVER_CLIENT_H_

#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <lib/driver/incoming/cpp/namespace.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fit/function.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>

#include <cstdint>
#include <memory>

#include "src/graphics/display/drivers/coordinator/driver-display-config.h"
#include "src/graphics/display/lib/api-types/cpp/config-check-result.h"
#include "src/graphics/display/lib/api-types/cpp/display-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-buffer-collection-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-capture-image-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/driver-image-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-layer.h"
#include "src/graphics/display/lib/api-types/cpp/engine-info.h"
#include "src/graphics/display/lib/api-types/cpp/image-buffer-usage.h"
#include "src/graphics/display/lib/api-types/cpp/image-metadata.h"
#include "src/graphics/display/lib/api-types/cpp/power-mode.h"

namespace display_coordinator {

class Controller;

// C++ bridge to a display engine driver.
//
// This abstract base class represents interfaces to the
// [`fuchsia.hardware.display.engine/Engine`] FIDL interface.
class EngineDriverClient {
 public:
  // Receives the result of an asynchronous `ImportImage()` call.
  //
  // Called at most once, on the dispatcher that the `EngineDriverClient` is
  // used on. Provided that `ImportImage()` is called from a task running on
  // that dispatcher, as required, the callback is never called from inside the
  // `ImportImage()` call that it was passed to. The argument is the engine
  // driver's image ID on success, or the engine driver's error status,
  // unchanged.
  //
  // The callback may run on an engine driver thread, while the engine driver
  // waits for it to return. So, it must not block, must not call any method on
  // this `EngineDriverClient`, and must not destroy it. Any engine call must be
  // made from a task posted to the dispatcher.
  //
  // Not called if the `EngineDriverClient` is destroyed, or its dispatcher
  // shuts down, before the callback has run. In that case, the callback is
  // destroyed without being called, possibly after the `EngineDriverClient`
  // destructor has returned, on the dispatcher or while the dispatcher shuts
  // down. So, whatever the callback captures must be safe to destroy then, and
  // must not reach the `EngineDriverClient` or its owner from a destructor.
  //
  // The inline capacity keeps the callback free of heap allocations; a
  // callback with a larger capture fails to compile.
  using ImportImageCallback =
      fit::inline_callback<void(zx::result<display::DriverImageId>), /*inline_target_size=*/40>;

  // `incoming` must not be null.
  //
  // `dispatcher` must be running, and `Create()` must be called on it. Most
  // methods of the returned instance block on the engine driver's reply, so
  // `dispatcher` must allow synchronous calls.
  //
  // The returned instance must be used on `dispatcher`, and destroyed on
  // `dispatcher` or after `dispatcher` has shut down. No method may be called
  // once `dispatcher` has started shutting down; every call then fails a
  // `ZX_ASSERT`.
  static zx::result<std::unique_ptr<EngineDriverClient>> Create(
      std::shared_ptr<fdf::Namespace> incoming, fdf::UnownedSynchronizedDispatcher dispatcher);

  EngineDriverClient() = default;
  EngineDriverClient(const EngineDriverClient&) = delete;
  EngineDriverClient& operator=(const EngineDriverClient&) = delete;

  virtual ~EngineDriverClient() = default;

  virtual void ReleaseImage(display::DriverImageId driver_image_id) = 0;
  virtual zx::result<> ReleaseCapture(display::DriverCaptureImageId driver_capture_image_id) = 0;
  virtual display::ConfigCheckResult CheckConfiguration(
      const DriverDisplayConfig& driver_display_config,
      std::span<const display::DriverLayer> layers) = 0;
  virtual void SubmitConfiguration(const DriverDisplayConfig& driver_display_config,
                                   std::span<const display::DriverLayer> layers,
                                   display::DriverConfigStamp config_stamp) = 0;
  virtual display::EngineInfo CompleteCoordinatorConnection(
      fdf::ClientEnd<fuchsia_hardware_display_engine::EngineListener> fidl_listener_client) = 0;
  virtual void UnsetListener() = 0;
  virtual zx::result<display::DriverImageId> ImportImage(
      const display::ImageMetadata& image_metadata, display::DriverBufferCollectionId collection_id,
      uint32_t index) = 0;
  // Asynchronous version of `ImportImage()`. See `ImportImageCallback` for when
  // and how `callback` is called.
  //
  // Other calls may be made while the import is outstanding.
  virtual void ImportImage(const display::ImageMetadata& image_metadata,
                           display::DriverBufferCollectionId collection_id, uint32_t index,
                           ImportImageCallback callback) = 0;
  virtual zx::result<display::DriverCaptureImageId> ImportImageForCapture(
      display::DriverBufferCollectionId collection_id, uint32_t index) = 0;
  virtual zx::result<> ImportBufferCollection(
      display::DriverBufferCollectionId collection_id,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> collection_token) = 0;
  virtual zx::result<> ReleaseBufferCollection(display::DriverBufferCollectionId collection_id) = 0;
  virtual zx::result<> SetBufferCollectionConstraints(
      const display::ImageBufferUsage& usage, display::DriverBufferCollectionId collection_id) = 0;
  virtual zx::result<> StartCapture(display::DriverCaptureImageId driver_capture_image_id) = 0;
  virtual zx::result<> SetDisplayPowerMode(display::DisplayId display_id,
                                           display::PowerMode power_mode) = 0;
  virtual zx::result<> SetMinimumRgb(uint8_t minimum_rgb) = 0;
  virtual void NotifyExpectedPresent(display::DisplayId display_id,
                                     zx::time_monotonic expected_present_time,
                                     zx::duration frame_interval) = 0;
};

}  // namespace display_coordinator

#endif  // SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_ENGINE_DRIVER_CLIENT_H_
