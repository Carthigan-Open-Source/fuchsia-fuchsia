// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_ENGINE_DRIVER_CLIENT_FIDL_H_
#define SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_ENGINE_DRIVER_CLIENT_FIDL_H_

#include <fidl/fuchsia.hardware.display.engine/cpp/driver/wire.h>
#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/zx/result.h>

#include <cstdint>

#include "src/graphics/display/drivers/coordinator/engine-driver-client.h"
#include "src/graphics/display/lib/api-types/cpp/config-check-result.h"
#include "src/graphics/display/lib/api-types/cpp/display-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-buffer-collection-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-capture-image-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/driver-image-id.h"
#include "src/graphics/display/lib/api-types/cpp/engine-info.h"
#include "src/graphics/display/lib/api-types/cpp/image-buffer-usage.h"
#include "src/graphics/display/lib/api-types/cpp/image-metadata.h"

namespace display_coordinator {

// C++ <-> FIDL bridge for a connection to a display engine driver.
//
// Instances are not thread-safe. An instance must be created and used on the
// dispatcher passed to its constructor, and must be destroyed on that
// dispatcher or after the dispatcher has shut down. Destruction after shutdown
// is safe because dispatcher shutdown tears down the FIDL client's binding, so
// the destructor has nothing left to unbind. `fdf::WireClient` checks these
// threading rules in debug builds only.
//
// No method may be called once the dispatcher has started shutting down. The
// FIDL client's binding is torn down then, so every call fails a `ZX_ASSERT`.
class EngineDriverClientFidl : public EngineDriverClient {
 public:
  // `fidl_engine` must be valid.
  //
  // `dispatcher` must be running, and the constructor must be called on it. The
  // FIDL client is bound to it. Most methods block on the engine driver's
  // reply, so `dispatcher` must allow synchronous calls.
  explicit EngineDriverClientFidl(
      fdf::ClientEnd<fuchsia_hardware_display_engine::Engine> fidl_engine,
      fdf::UnownedSynchronizedDispatcher dispatcher);

  EngineDriverClientFidl(const EngineDriverClientFidl&) = delete;
  EngineDriverClientFidl& operator=(const EngineDriverClientFidl&) = delete;

  ~EngineDriverClientFidl() override;

  // `EngineDriverClient`:
  void ReleaseImage(display::DriverImageId driver_image_id) override;
  zx::result<> ReleaseCapture(display::DriverCaptureImageId driver_capture_image_id) override;
  display::ConfigCheckResult CheckConfiguration(
      const DriverDisplayConfig& driver_display_config,
      std::span<const display::DriverLayer> layers) override;
  void SubmitConfiguration(const DriverDisplayConfig& driver_display_config,
                           std::span<const display::DriverLayer> layers,
                           display::DriverConfigStamp config_stamp) override;
  display::EngineInfo CompleteCoordinatorConnection(
      fdf::ClientEnd<fuchsia_hardware_display_engine::EngineListener> fidl_listener_client)
      override;
  void UnsetListener() override;
  zx::result<display::DriverImageId> ImportImage(const display::ImageMetadata& image_metadata,
                                                 display::DriverBufferCollectionId collection_id,
                                                 uint32_t index) override;
  // Aborts on any FIDL transport error, like every other method, except for
  // the dispatcher shutting down, which drops `callback` without calling it.
  //
  // The blocking methods assert, in debug builds, that they are not called
  // from `callback`.
  void ImportImage(const display::ImageMetadata& image_metadata,
                   display::DriverBufferCollectionId collection_id, uint32_t index,
                   ImportImageCallback callback) override;
  zx::result<display::DriverCaptureImageId> ImportImageForCapture(
      display::DriverBufferCollectionId collection_id, uint32_t index) override;
  zx::result<> ImportBufferCollection(
      display::DriverBufferCollectionId collection_id,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> collection_token) override;
  zx::result<> ReleaseBufferCollection(display::DriverBufferCollectionId collection_id) override;
  zx::result<> SetBufferCollectionConstraints(
      const display::ImageBufferUsage& usage,
      display::DriverBufferCollectionId collection_id) override;
  zx::result<> StartCapture(display::DriverCaptureImageId driver_capture_image_id) override;
  zx::result<> SetDisplayPowerMode(display::DisplayId display_id,
                                   display::PowerMode power_mode) override;
  zx::result<> SetMinimumRgb(uint8_t minimum_rgb) override;
  void NotifyExpectedPresent(display::DisplayId display_id,
                             zx::time_monotonic expected_present_time,
                             zx::duration frame_interval) override;

 private:
  // Bound to a dispatcher so that asynchronous engine calls and blocking calls
  // can share one channel. The two kinds of call draw transaction IDs from
  // disjoint ranges.
  fdf::WireClient<fuchsia_hardware_display_engine::Engine> fidl_engine_;

  // True while an `ImportImageCallback` runs.
  bool in_import_image_callback_ = false;
};

}  // namespace display_coordinator

#endif  // SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_ENGINE_DRIVER_CLIENT_FIDL_H_
