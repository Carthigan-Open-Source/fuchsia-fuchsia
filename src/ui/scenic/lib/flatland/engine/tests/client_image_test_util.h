// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_TESTS_CLIENT_IMAGE_TEST_UTIL_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_TESTS_CLIENT_IMAGE_TEST_UTIL_H_

#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/zx/event.h>

#include <memory>
#include <span>

#include <gtest/gtest.h>

#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/allocation/image_metadata.h"
#include "src/ui/scenic/lib/flatland/engine/display_compositor.h"  // nogncheck
#include "src/ui/scenic/lib/flatland/image_import/image_importer.h"
#include "src/ui/scenic/lib/flatland/image_import/image_importer_impl.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_collection.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_image.h"
#include "src/ui/scenic/lib/utils/dispatcher_holder.h"
#include "src/ui/scenic/lib/utils/helpers.h"

namespace flatland::test {

struct CompositorBundle {
  std::shared_ptr<ImageImporterImpl> image_importer;
  std::shared_ptr<DisplayCompositor> display_compositor;

  CompositorBundle() = default;
  CompositorBundle(std::shared_ptr<ImageImporterImpl> importer,
                   std::shared_ptr<DisplayCompositor> compositor)
      : image_importer(std::move(importer)), display_compositor(std::move(compositor)) {}
  CompositorBundle(const CompositorBundle&) = delete;
  CompositorBundle& operator=(const CompositorBundle&) = delete;
  CompositorBundle(CompositorBundle&&) noexcept = default;
  CompositorBundle& operator=(CompositorBundle&&) noexcept = default;

  ~CompositorBundle() {
    display_compositor.reset();
    if (image_importer) {
      image_importer->StopOnMain();
      image_importer.reset();
    }
  }
};

inline CompositorBundle CreateCompositorBundle(
    async_dispatcher_t* main_dispatcher,
    std::shared_ptr<display::CoordinatorProxy> coordinator_proxy, async::Loop& reply_loop,
    const std::shared_ptr<Renderer>& renderer, const char* sysmem_debug_name,
    ImageImporterImpl::Config importer_config = {},
    DisplayCompositorConfig compositor_config = {}) {
  auto image_importer = ImageImporterImpl::New(
      importer_config, main_dispatcher, coordinator_proxy, reply_loop, renderer,
      []() -> std::optional<zx::time> { return std::nullopt; }, inspect::Node(), "");
  auto display_compositor = std::make_shared<DisplayCompositor>(
      main_dispatcher, coordinator_proxy, renderer,
      utils::CreateSysmemAllocatorClient(main_dispatcher, sysmem_debug_name), image_importer,
      compositor_config);
  return CompositorBundle(std::move(image_importer), std::move(display_compositor));
}

// Imports a `kWaitForImports` client image through `image_importer`, populates
// `metadata.identifier` with the assigned ID, and runs `pump_until` until its readiness fence
// signals.
inline std::shared_ptr<ImportedImage> ImportClientImage(
    const std::shared_ptr<ImageImporterImpl>& image_importer, allocation::ImageMetadata& metadata,
    async_dispatcher_t* main_dispatcher,
    const fit::function<void(fit::function<bool()>)>& pump_until) {
  metadata.identifier = allocation::kInvalidImageId;
  auto imported_image =
      image_importer->ImportImage(metadata, ImageReadinessPolicy::kWaitForImports,
                                  std::make_shared<utils::UnownedDispatcherHolder>(main_dispatcher),
                                  [](allocation::GlobalImageId, ImportImageError) {});
  EXPECT_NE(imported_image, nullptr);
  if (!imported_image) {
    return nullptr;
  }
  metadata.identifier = imported_image->id();
  ImportedImage* image_ptr = imported_image.get();
  zx::event ready_fence =
      image_importer->SignalWhenReady(std::span<ImportedImage* const>(&image_ptr, 1));
  if (ready_fence.is_valid()) {
    pump_until(fit::function<bool()>(
        [&ready_fence] { return utils::IsEventSignalled(ready_fence, ZX_EVENT_SIGNALED); }));
  }
  // A `kWaitForImports` fence signals only once display and GPU imports are terminal, which
  // `ImageImporterImpl` enters only after transitioning the collection out of `kRegistered`.
  EXPECT_NE(imported_image->collection()->state(), ImportedCollection::State::kRegistered);
  return imported_image;
}

}  // namespace flatland::test

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_TESTS_CLIENT_IMAGE_TEST_UTIL_H_
