// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_RENDERER_TESTS_COMMON_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_RENDERER_TESTS_COMMON_H_

#include <lib/fdio/directory.h>

#include "src/ui/lib/escher/test/common/gtest_escher.h"
#include "src/ui/scenic/lib/flatland/renderer/vk_renderer.h"

namespace flatland {

// Creates an `escher::Escher` and `VkRenderer` without prewarming Vulkan pipelines.
// Use this for tests that do not need prewarmed-pipeline verification (such as buffer
// collection or image import/release tests, or rendering tests that only check fences
// or layout transitions) to avoid the high cost of `VkRenderer::WarmPipelineCache()`
// on slower hardware debug builds. Lazy pipeline creation remains enabled and is not
// treated as fatal. Returns `{nullptr, nullptr}` if `use_protected_memory` is true and
// protected memory is unavailable.
std::pair<std::unique_ptr<escher::Escher>, std::unique_ptr<VkRenderer>> CreateEscherAndRenderer(
    bool use_protected_memory = false);

// Creates an `escher::Escher` and `VkRenderer` with pipelines prewarmed via
// `VkRenderer::WarmPipelineCache()` and lazy pipeline creation disabled (and checked as
// fatal via `escher::PipelineBuilder`). Use this for tests that call
// `VkRenderer::Render()` and should verify that prewarmed pipelines cover rendering
// without lazy compilation. Returns `{nullptr, nullptr}` if `use_protected_memory` is
// true and protected memory is unavailable.
std::pair<std::unique_ptr<escher::Escher>, std::unique_ptr<VkRenderer>>
CreateEscherAndPrewarmedRenderer(bool use_protected_memory = false);

// Common testing base class to be used across different unittests that
// require Vulkan and a SysmemAllocator.
class RendererTest : public escher::test::TestWithVkValidationLayer {
 protected:
  void SetUp() override;
  void TearDown() override;

  fidl::WireClient<fuchsia_sysmem2::Allocator> CreateSysmemAllocatorClient(
      async_dispatcher_t* dispatcher);
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_RENDERER_TESTS_COMMON_H_
